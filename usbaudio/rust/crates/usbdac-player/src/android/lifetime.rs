//! Per-player callback storage. Terminal and cleanup slots never consume event capacity.
use crate::{CloseOutcome, CloseReceipt, PlaybackError, Result};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::task::Waker;
use std::time::{Duration, Instant};

const MAX_EVENTS: usize = 256;
const MAX_BYTES: usize = 1024 * 1024;
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Terminal {
    pub sequence: i64,
    pub outcome: CloseOutcome,
    pub receipt: Vec<u8>,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Cleanup {
    pub sequence: i64,
    pub proof: Vec<u8>,
}
#[derive(Default)]
struct State {
    events: VecDeque<Vec<u8>>,
    bytes: usize,
    terminal: Option<Terminal>,
    cleanup: Option<Cleanup>,
    failed: bool,
    closing: bool,
    close_requested: bool,
    event_waker: Option<Waker>,
    terminal_waker: Option<Waker>,
    deadline: Option<Instant>,
    caller_receipt: Option<CloseReceipt>,
}
#[derive(Default)]
pub(crate) struct Mailbox {
    state: Mutex<State>,
    wake: Condvar,
    in_flight: AtomicUsize,
}
pub(crate) struct CallbackGuard<'a>(&'a Mailbox);
pub(crate) struct OwnedCallbackGuard(Arc<Mailbox>);
impl Drop for OwnedCallbackGuard {
    fn drop(&mut self) {
        self.0.in_flight.fetch_sub(1, Ordering::AcqRel);
        self.0.wake.notify_all();
    }
}
impl Drop for CallbackGuard<'_> {
    fn drop(&mut self) {
        self.0.in_flight.fetch_sub(1, Ordering::AcqRel);
        self.0.wake.notify_all();
    }
}
impl Mailbox {
    pub fn fail(&self) {
        if let Ok(mut s) = self.state.lock() {
            s.failed = true;
            self.wake.notify_all();
        }
    }
    pub fn callback_guard(&self) -> CallbackGuard<'_> {
        self.in_flight.fetch_add(1, Ordering::AcqRel);
        CallbackGuard(self)
    }
    pub fn owned_callback_guard(self: &Arc<Self>) -> OwnedCallbackGuard {
        self.in_flight.fetch_add(1, Ordering::AcqRel);
        OwnedCallbackGuard(self.clone())
    }
    pub fn callbacks_quiescent(&self) -> bool {
        self.in_flight.load(Ordering::Acquire) == 0
    }
    pub fn event(&self, bytes: Vec<u8>) -> Result<()> {
        self.event_inner(bytes, false)
    }
    /// A validated same-binding terminal diagnostic may arrive after the close receipt.
    pub fn late_configured_signal(&self, bytes: Vec<u8>) -> Result<()> {
        self.event_inner(bytes, true)
    }
    fn event_inner(&self, bytes: Vec<u8>, allow_terminal: bool) -> Result<()> {
        let mut s = self.state.lock().map_err(|_| PlaybackError::BridgeFailed)?;
        if (s.closing || s.terminal.is_some()) && !allow_terminal {
            return Err(PlaybackError::NotBuilt);
        }
        let total = s
            .bytes
            .checked_add(bytes.len())
            .ok_or(PlaybackError::QueueOverflow)?;
        if s.events.len() == MAX_EVENTS || total > MAX_BYTES {
            s.failed = true;
            self.wake.notify_all();
            return Err(PlaybackError::QueueOverflow);
        }
        s.bytes = total;
        s.events.push_back(bytes);
        self.wake.notify_all();
        Ok(())
    }
    pub fn terminal(&self, item: Terminal) -> Result<bool> {
        let mut s = self.state.lock().map_err(|_| PlaybackError::BridgeFailed)?;
        if let Some(old) = &s.terminal {
            return if old == &item {
                Ok(false)
            } else {
                Err(PlaybackError::BridgeFailed)
            };
        }
        s.closing = true;
        if s.deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
            && s.caller_receipt.is_none()
        {
            s.caller_receipt = Some(CloseReceipt::CallerDeadlineUnresolved);
        }
        if s.caller_receipt.is_none() {
            s.caller_receipt = Some(CloseReceipt::Terminal(item.outcome));
        }
        s.deadline = None;
        s.terminal = Some(item);
        self.wake.notify_all();
        Ok(true)
    }
    pub fn cleanup(&self, item: Cleanup) -> Result<bool> {
        let mut s = self.state.lock().map_err(|_| PlaybackError::BridgeFailed)?;
        if let Some(old) = &s.cleanup {
            return if old == &item {
                Ok(false)
            } else {
                Err(PlaybackError::BridgeFailed)
            };
        }
        s.cleanup = Some(item);
        self.wake.notify_all();
        Ok(true)
    }
    pub fn take_event(&self) -> Option<Vec<u8>> {
        let mut s = self.state.lock().ok()?;
        let event = s.events.pop_front()?;
        s.bytes -= event.len();
        Some(event)
    }
    pub fn read_terminal(&self) -> Option<Terminal> {
        self.state.lock().ok()?.terminal.clone()
    }
    pub fn caller_receipt(&self) -> Option<CloseReceipt> {
        self.state.lock().ok()?.caller_receipt
    }
    pub fn start_close_deadline(&self, timeout: Duration) -> Option<Instant> {
        let mut state = self.state.lock().ok()?;
        if state.caller_receipt.is_some() {
            return None;
        }
        state.close_requested = true;
        let deadline = Instant::now().checked_add(timeout)?;
        state.deadline = Some(deadline);
        Some(deadline)
    }
    pub fn expire_deadline(&self, now: Instant) -> Option<Instant> {
        let mut state = self.state.lock().ok()?;
        if let Some(deadline) = state.deadline {
            if deadline <= now {
                state.deadline = None;
                if state.caller_receipt.is_none() {
                    state.caller_receipt = Some(CloseReceipt::CallerDeadlineUnresolved);
                }
            }
        }
        state.deadline
    }
    pub fn mark_close_requested(&self) {
        if let Ok(mut s) = self.state.lock() {
            s.close_requested = true;
        }
    }
    pub fn close_requested(&self) -> bool {
        self.state
            .lock()
            .map(|s| s.close_requested)
            .unwrap_or(false)
    }
    pub fn read_cleanup(&self) -> Option<Cleanup> {
        self.state.lock().ok()?.cleanup.clone()
    }
    pub fn failed(&self) -> bool {
        self.state.lock().map(|s| s.failed).unwrap_or(true)
    }
    /// Register under the same lock as the producer to avoid a lost wake.
    pub fn register_event_waker(&self, waker: &Waker) -> bool {
        let Ok(mut s) = self.state.lock() else {
            return true;
        };
        if s.failed || !s.events.is_empty() || s.terminal.is_some() {
            return true;
        }
        s.event_waker = Some(waker.clone());
        false
    }
    pub fn register_terminal_waker(&self, waker: &Waker) -> bool {
        let Ok(mut s) = self.state.lock() else {
            return true;
        };
        if s.failed || s.caller_receipt.is_some() {
            return true;
        }
        s.terminal_waker = Some(waker.clone());
        false
    }
    /// Called only by the Rust dispatcher, never from a JNI callback or while a registry lock is held.
    pub fn dispatch_wakers(&self) {
        let wakers = if let Ok(mut s) = self.state.lock() {
            let event = if s.failed || !s.events.is_empty() || s.terminal.is_some() {
                s.event_waker.take()
            } else {
                None
            };
            let terminal = if s.failed || s.caller_receipt.is_some() {
                s.terminal_waker.take()
            } else {
                None
            };
            (event, terminal)
        } else {
            (None, None)
        };
        if let Some(waker) = wakers.0 {
            waker.wake();
        }
        if let Some(waker) = wakers.1 {
            waker.wake();
        }
    }
}
/// Serializes ID allocation and the corresponding JNI submission as one operation.
pub(crate) struct Submission {
    next: Mutex<i64>,
}
impl Default for Submission {
    fn default() -> Self {
        Self {
            next: Mutex::new(1),
        }
    }
}
impl Submission {
    pub fn send<T>(&self, submit: impl FnOnce(i64) -> Result<T>) -> Result<T> {
        let mut next = self.next.lock().map_err(|_| PlaybackError::BridgeFailed)?;
        if *next == i64::MAX {
            return Err(PlaybackError::ResourceLimit);
        }
        let id = *next;
        *next += 1;
        submit(id)
    }
}
pub(crate) type PlayerLease = Arc<Mailbox>;

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use std::task::{Wake, Waker};
    struct WakeFlag(AtomicBool);
    impl Wake for WakeFlag {
        fn wake(self: Arc<Self>) {
            self.0.store(true, Ordering::Release);
        }
    }
    #[test]
    fn terminal_and_late_cleanup_survive_full_event_queue() {
        let mailbox = Mailbox::default();
        for _ in 0..MAX_EVENTS {
            mailbox.event(vec![1]).unwrap();
        }
        assert_eq!(mailbox.event(vec![2]), Err(PlaybackError::QueueOverflow));
        let terminal = Terminal {
            sequence: 1,
            outcome: CloseOutcome::Unresolved,
            receipt: vec![3],
        };
        assert_eq!(mailbox.terminal(terminal.clone()), Ok(true));
        assert_eq!(mailbox.terminal(terminal.clone()), Ok(false));
        let cleanup = Cleanup {
            sequence: 2,
            proof: vec![4],
        };
        assert_eq!(mailbox.cleanup(cleanup.clone()), Ok(true));
        assert_eq!(mailbox.read_terminal(), Some(terminal));
        assert_eq!(mailbox.read_cleanup(), Some(cleanup));
    }
    #[test]
    fn conflicting_terminal_does_not_change_first_outcome() {
        let mailbox = Mailbox::default();
        let first = Terminal {
            sequence: 1,
            outcome: CloseOutcome::Unresolved,
            receipt: vec![],
        };
        mailbox.terminal(first.clone()).unwrap();
        let later = Terminal {
            sequence: 2,
            outcome: CloseOutcome::Succeeded,
            receipt: vec![],
        };
        assert_eq!(mailbox.terminal(later), Err(PlaybackError::BridgeFailed));
        assert_eq!(mailbox.read_terminal(), Some(first));
    }
    #[test]
    fn dispatcher_wakes_terminal_without_normal_event_capacity() {
        let mailbox = Mailbox::default();
        let flag = Arc::new(WakeFlag(AtomicBool::new(false)));
        let waker = Waker::from(flag.clone());
        assert!(!mailbox.register_terminal_waker(&waker));
        for _ in 0..MAX_EVENTS {
            mailbox.event(vec![1]).unwrap();
        }
        mailbox
            .terminal(Terminal {
                sequence: 1,
                outcome: CloseOutcome::Unresolved,
                receipt: vec![],
            })
            .unwrap();
        assert!(!flag.0.load(Ordering::Acquire));
        mailbox.dispatch_wakers();
        assert!(flag.0.load(Ordering::Acquire));
    }
    #[test]
    fn event_registration_observes_already_queued_event() {
        let mailbox = Mailbox::default();
        mailbox.event(vec![1]).unwrap();
        let waker = Waker::from(Arc::new(WakeFlag(AtomicBool::new(false))));
        assert!(mailbox.register_event_waker(&waker));
    }
    #[test]
    fn callback_lease_remains_live_until_guard_exits() {
        let mailbox = Mailbox::default();
        assert!(mailbox.callbacks_quiescent());
        let callback = mailbox.callback_guard();
        assert!(!mailbox.callbacks_quiescent());
        drop(callback);
        assert!(mailbox.callbacks_quiescent());
    }
    #[test]
    fn deadline_is_immutable_even_when_terminal_arrives_later() {
        let mailbox = Mailbox::default();
        let flag = Arc::new(WakeFlag(AtomicBool::new(false)));
        let waker = Waker::from(flag.clone());
        assert!(!mailbox.register_terminal_waker(&waker));
        let deadline = mailbox
            .start_close_deadline(Duration::from_secs(1))
            .unwrap();
        mailbox.expire_deadline(deadline);
        mailbox.dispatch_wakers();
        assert!(flag.0.load(Ordering::Acquire));
        assert_eq!(
            mailbox.caller_receipt(),
            Some(CloseReceipt::CallerDeadlineUnresolved)
        );
        mailbox
            .terminal(Terminal {
                sequence: 1,
                outcome: CloseOutcome::Unresolved,
                receipt: vec![],
            })
            .unwrap();
        assert_eq!(
            mailbox.caller_receipt(),
            Some(CloseReceipt::CallerDeadlineUnresolved)
        );
        assert_eq!(
            mailbox.read_terminal().unwrap().outcome,
            CloseOutcome::Unresolved
        );
    }
}
