//! The `QUIRK_FLAG_CTL_MSG_DELAY*` gap across threads (LIFE2-3 with VOL-10).
//!
//! Linux leaves the gap after every class request to the device
//! (`snd_usb_ctl_msg_quirk`, `references/linux/sound/usb/quirks.c:2221-2236`,
//! run after each `snd_usb_ctl_msg` at `helper.c:101`). Here two threads send
//! class requests while a stream runs: the status monitor on the USB event
//! owner, which paces itself without sleeping ([`super::audio_status`]), and
//! the blocking control paths, among them the volume re-read a Feature Unit
//! change notice starts (VOL-10). The re-read and the monitor's check of the
//! same notice would otherwise go out back to back. This record keeps the gap
//! between any two of them:
//!
//! - a blocking request takes a turn ([`ClassGap::acquire`]): it waits until
//!   no request is in flight, the gap after the last one has passed, and the
//!   monitor is not waiting for its own turn (the monitor has a verification
//!   budget, the blocking paths do not);
//! - the monitor claims the turn when its pacer is ready and releases it with
//!   the reply ([`ClassGap::monitor_claim`], [`ClassGap::monitor_release`]);
//! - a request a blocking path already spaced by sleeping records its gap
//!   ([`ClassGap::note`]).
//!
//! A claim or a waiting monitor that is not released within a control
//! timeout is treated as gone, so nothing waits on it for ever.
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// After this, an unreleased claim or a monitor that stopped asking no longer
/// holds the gap: the 1 s control timeout plus margin.
const STALE: Duration = Duration::from_millis(1_500);
/// How long a waiting monitor keeps priority without asking again. It asks
/// at every poll, about once per bus interval.
const MONITOR_WAIT_STALE: Duration = Duration::from_millis(50);
/// The longest a blocking waiter sleeps before looking again.
const RECHECK: Duration = Duration::from_millis(1);

#[derive(Debug, Default)]
struct State {
    /// No class request before this instant.
    next: Option<Instant>,
    /// A class request in flight, and since when.
    in_flight: Option<Instant>,
    /// The monitor asked for a turn and was told to wait, and when.
    monitor_waiting: Option<Instant>,
}

impl State {
    fn free(&self, now: Instant) -> bool {
        self.in_flight
            .map_or(true, |since| now.saturating_duration_since(since) >= STALE)
            && self.next.map_or(true, |next| now >= next)
    }

    fn later_next(&mut self, next: Instant) {
        self.next = Some(self.next.map_or(next, |current| current.max(next)));
    }
}

#[derive(Debug, Default)]
pub(super) struct ClassGap {
    state: Mutex<State>,
}

/// The record of the device the calling thread's session owns. Linux's gap
/// follows a request to one device (`snd_usb_ctl_msg_quirk` sleeps after
/// that device's request, `quirks.c:2221-2236`), and the delay comes from
/// that device's row, so each attachment keeps its own record in its
/// [`super::context::SessionContext`]: two delay-row devices never pace
/// each other.
pub(super) fn device_class_gap() -> std::sync::Arc<ClassGap> {
    super::context::current().class_gap.clone()
}

/// A blocking request's turn; dropping it records the gap after the reply.
pub(super) struct ClassTurn<'a> {
    gap: &'a ClassGap,
    delay: Duration,
}

impl Drop for ClassTurn<'_> {
    fn drop(&mut self) {
        let mut state = self.gap.lock();
        state.in_flight = None;
        state.later_next(Instant::now() + self.delay);
    }
}

impl ClassGap {
    pub(super) const fn new() -> Self {
        Self {
            state: Mutex::new(State {
                next: None,
                in_flight: None,
                monitor_waiting: None,
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Wait for a blocking request's turn. `None` when `limit` passes first.
    pub(super) fn acquire(&self, delay: Duration, limit: Option<Instant>) -> Option<ClassTurn<'_>> {
        loop {
            let now = Instant::now();
            let wait = {
                let mut state = self.lock();
                let monitor_waiting = state
                    .monitor_waiting
                    .is_some_and(|since| now.saturating_duration_since(since) < MONITOR_WAIT_STALE);
                if state.free(now) && !monitor_waiting {
                    state.in_flight = Some(now);
                    return Some(ClassTurn { gap: self, delay });
                }
                state
                    .next
                    .and_then(|next| next.checked_duration_since(now))
                    .filter(|_| state.in_flight.is_none() && !monitor_waiting)
                    .unwrap_or(RECHECK)
                    .max(Duration::from_micros(100))
            };
            if limit.is_some_and(|limit| now + wait > limit) {
                return None;
            }
            std::thread::sleep(wait);
        }
    }

    /// The monitor's turn: `true` claims it until [`Self::monitor_release`];
    /// `false` marks the monitor waiting, which holds back blocking requests.
    pub(super) fn monitor_claim(&self, now: Instant) -> bool {
        let mut state = self.lock();
        if state.free(now) {
            state.in_flight = Some(now);
            state.monitor_waiting = None;
            true
        } else {
            state.monitor_waiting = Some(now);
            false
        }
    }

    /// The monitor has a request to send once its own gap has passed.
    pub(super) fn monitor_wait(&self, now: Instant) {
        self.lock().monitor_waiting = Some(now);
    }

    /// The monitor's request completed at `at`.
    pub(super) fn monitor_release(&self, at: Instant, delay: Duration) {
        let mut state = self.lock();
        state.in_flight = None;
        state.later_next(at + delay);
    }

    /// A request completed at `at` that its own thread spaces by sleeping.
    pub(super) fn note(&self, at: Instant, delay: Duration) {
        if !delay.is_zero() {
            self.lock().later_next(at + delay);
        }
    }

    /// When the next class request may go out, if a gap is running.
    #[cfg(test)]
    pub(super) fn next(&self) -> Option<Instant> {
        self.lock().next
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    const GAP: Duration = Duration::from_millis(20);

    #[test]
    fn a_blocking_request_holds_the_monitor_for_its_gap() {
        let gap = ClassGap::new();
        let turn = gap.acquire(GAP, None).expect("free");
        // In flight: the monitor waits.
        assert!(!gap.monitor_claim(Instant::now()));
        drop(turn);
        let released = Instant::now();
        assert!(!gap.monitor_claim(released));
        assert!(gap.monitor_claim(released + GAP));
        gap.monitor_release(released + GAP, GAP);
        assert_eq!(gap.next(), Some(released + GAP + GAP));
    }

    #[test]
    fn a_monitor_request_makes_a_blocking_request_wait_for_its_reply_and_gap() {
        let gap = Arc::new(ClassGap::new());
        assert!(gap.monitor_claim(Instant::now()));
        let done = Arc::new(AtomicBool::new(false));
        let waiter = {
            let (gap, done) = (Arc::clone(&gap), Arc::clone(&done));
            std::thread::spawn(move || {
                let turn = gap.acquire(GAP, None).expect("turn");
                done.store(true, Ordering::SeqCst);
                drop(turn);
                Instant::now()
            })
        };
        std::thread::sleep(Duration::from_millis(10));
        assert!(
            !done.load(Ordering::SeqCst),
            "sent while the monitor's was in flight"
        );
        let replied = Instant::now();
        gap.monitor_release(replied, GAP);
        let sent = waiter.join().unwrap();
        assert!(sent >= replied + GAP);
    }

    #[test]
    fn a_waiting_monitor_goes_before_a_blocking_request() {
        let gap = ClassGap::new();
        gap.note(Instant::now(), GAP);
        assert!(!gap.monitor_claim(Instant::now()));
        // The gap passes while the monitor waits for its next poll: the
        // blocking request cannot take the turn from it.
        let limit = Instant::now() + GAP + Duration::from_millis(5);
        assert!(gap.acquire(GAP, Some(limit)).is_none());
        assert!(gap.monitor_claim(Instant::now()));
        gap.monitor_release(Instant::now(), Duration::ZERO);
        assert!(gap.acquire(GAP, Some(Instant::now() + GAP)).is_some());
    }

    #[test]
    fn a_claim_never_released_stops_holding_the_gap() {
        let gap = ClassGap::new();
        let long_ago = Instant::now();
        assert!(gap.monitor_claim(long_ago));
        assert!(!gap.monitor_claim(long_ago + Duration::from_millis(10)));
        assert!(gap.monitor_claim(long_ago + STALE));
    }
}
