//! Keeping a run going when the DAC wedges.
//!
//! Some DACs stop answering USB after a stream ends: the AP80 Pro-X, for one,
//! leaves SET_INTERFACE unanswered after some streams, so the driver cannot
//! retire the stream and every later open fails until the DAC is replugged.
//! Instead of ending the run (or failing every later case), the validator
//! recovers and retries the case once:
//!
//! 1. Wait for the driver to retire the stream (bounded).
//! 2. Ask the device whether it answers (`Dac::probe`), a few times.
//! 3. If it does not, ask the host to reconnect it ([`Reconnect`]): on macOS
//!    the worker asks the user to replug the DAC and opens it again.
//!
//! Every recovery is recorded in `Report::recoveries`, the failed first
//! attempt stays in the retried case's evidence, and a run that needed a
//! recovery is never reported as a clean pass.

use super::{Capture, Report};
use serde_json::{json, Value};
use std::{
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};
use usbdac_core::Dac;

/// Longest wait for the driver to retire a stream whose close failed.
const RETIREMENT_WAIT: Duration = Duration::from_secs(30);
/// Pauses before each device probe while waiting for the DAC to answer.
const PROBE_BACKOFF_MS: [u64; 3] = [250, 1_000, 3_000];
/// Recoveries per run; past this the run stops as `device_unresponsive`.
pub(crate) const MAX_RECOVERIES: usize = 6;

/// What the host does when the DAC stops answering and waiting does not
/// bring it back: typically ask the user to unplug and replug it, then open
/// it again with the same configuration.
pub trait Reconnect {
    /// Takes the unresponsive DAC (close or drop it) and returns the same
    /// device opened again, or `None` to end the run.
    fn reconnect(&self, unresponsive: Dac, reason: &str) -> Option<Dac>;
}

/// The DAC the run uses: borrowed from the host (no reconnect possible), or
/// owned, so a reconnect can replace it.
pub(crate) enum DacSlot<'a> {
    Borrowed(&'a Dac),
    Owned(Option<Dac>),
}

impl DacSlot<'_> {
    pub(crate) fn get(&self) -> &Dac {
        match self {
            Self::Borrowed(dac) => dac,
            Self::Owned(dac) => dac
                .as_ref()
                .expect("a run stops before using a DAC that was not reconnected"),
        }
    }
}

/// Why a case may have left the device wedged.
pub(crate) struct Failure {
    /// The stream did not close cleanly (cancelled transfers not retired).
    pub(crate) close_failed: bool,
    pub(crate) error: String,
}

pub(crate) enum Recovery {
    /// The device answers and nothing was stuck: an ordinary failure.
    NotNeeded,
    /// The device answers again (after waiting or a reconnect): retry.
    Recovered,
    /// The device stays unresponsive: stop the run with this reason.
    Failed(String),
}

/// Everything a run needs to recover: the DAC, the host's reconnect hook and
/// the stop flags.
pub(crate) struct Recoverable<'s, 'a> {
    pub(crate) slot: &'s mut DacSlot<'a>,
    pub(crate) reconnect: Option<&'s dyn Reconnect>,
    pub(crate) cancel: &'s AtomicBool,
    pub(crate) device_lost: &'s AtomicBool,
}

impl Recoverable<'_, '_> {
    fn stopped(&self) -> bool {
        self.cancel.load(Ordering::Acquire) || self.device_lost.load(Ordering::Acquire)
    }
}

impl Capture {
    /// Runs one case and, if it failed in a way that may have wedged the
    /// device, recovers and retries it once. Returns the case's final result
    /// and a terminal reason when the device could not be recovered.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn with_recovery<T>(
        &self,
        run: &mut Recoverable<'_, '_>,
        report: &mut Report,
        phase: &str,
        request: &str,
        mut attempt: impl FnMut(&Dac) -> T,
        failure: impl Fn(&T) -> Option<Failure>,
        summarize: impl Fn(&T) -> Value,
        mark_retry: impl Fn(&mut T, Value),
    ) -> (T, Option<String>) {
        let mut state = (run, report);
        retry_once(
            &mut state,
            |(run, _)| attempt(run.slot.get()),
            failure,
            |(run, report), failed| match self.recover(run, report, phase, request, failed) {
                Recovery::Recovered if run.stopped() => Recovery::NotNeeded,
                other => other,
            },
            |_, value| {
                let first = summarize(value);
                self.record(
                    "case_retry",
                    json!({"phase": phase, "request": request, "first_attempt": first}),
                );
                first
            },
            mark_retry,
        )
    }

    /// Waits for retirement, probes the device and, if it stays silent, asks
    /// the host to reconnect it. Records a failure probe and, when anything
    /// was stuck, a recovery entry.
    fn recover(
        &self,
        run: &mut Recoverable<'_, '_>,
        report: &mut Report,
        phase: &str,
        request: &str,
        failed: &Failure,
    ) -> Recovery {
        let started = Instant::now();
        let retired = wait_retired(run.slot.get(), run.cancel, run.device_lost);
        let retirement_ms = started.elapsed().as_millis() as u64;
        let mut probes = Vec::new();
        let mut answered = false;
        for (attempt, pause_ms) in PROBE_BACKOFF_MS.iter().enumerate() {
            // The first probe goes straight away for an ordinary failure, so
            // a DAC that answers costs no time.
            if attempt > 0 || failed.close_failed || !retired {
                thread::sleep(Duration::from_millis(*pause_ms));
            }
            if run.stopped() {
                break;
            }
            let (probe, ok) = self.device_probe(run.slot.get());
            probes.push(probe);
            if ok {
                answered = true;
                break;
            }
        }
        if let Some(first) = probes.first() {
            self.push_failure_probe(report, run.slot.get(), phase, request, &failed.error, first);
        }
        if run.stopped() {
            return Recovery::NotNeeded;
        }
        if !is_stuck(failed, retired, answered) {
            return Recovery::NotNeeded;
        }
        let mut entry = json!({
            "phase": phase, "request": request, "error": failed.error,
            "close_failed": failed.close_failed, "retired": retired,
            "retirement_wait_ms": retirement_ms, "probes": probes,
            "elapsed_ms": self.started.elapsed().as_millis() as u64,
        });
        let outcome = match next_step(report.recoveries.len(), retired, answered) {
            Step::GiveUp => Recovery::Failed("device_unresponsive".into()),
            Step::InPlace => {
                entry["outcome"] = json!("recovered_in_place");
                Recovery::Recovered
            }
            Step::Reconnect => self.reconnect(run, &mut entry, phase, request),
        };
        if let Recovery::Failed(reason) = &outcome {
            entry["outcome"] = json!(reason);
        }
        entry["duration_ms"] = json!(started.elapsed().as_millis() as u64);
        self.record("device_recovery", entry.clone());
        report.recoveries.push(entry);
        self.save(report);
        outcome
    }

    fn reconnect(
        &self,
        run: &mut Recoverable<'_, '_>,
        entry: &mut Value,
        phase: &str,
        request: &str,
    ) -> Recovery {
        let (Some(host), DacSlot::Owned(held)) = (run.reconnect, &mut *run.slot) else {
            entry["reconnect"] = json!("not_available");
            return Recovery::Failed("device_unresponsive".into());
        };
        let Some(old) = held.take() else {
            return Recovery::Failed("device_unresponsive".into());
        };
        let reason = format!("the DAC stopped answering USB after {phase} {request}");
        self.record("reconnect_requested", json!({"reason": reason}));
        match host.reconnect(old, &reason) {
            Some(dac) => {
                let (probe, ok) = self.device_probe(&dac);
                entry["reconnect_probe"] = probe;
                *held = Some(dac);
                if ok {
                    entry["outcome"] = json!("reconnected");
                    Recovery::Recovered
                } else {
                    Recovery::Failed("device_unresponsive".into())
                }
            }
            None => {
                entry["reconnect"] = json!("declined_or_timed_out");
                Recovery::Failed("device_unresponsive".into())
            }
        }
    }
}

/// Runs a case once and, while it failed in a way `recover` brings back,
/// retries it once. `recover` decides; a second failure is recovered (so the
/// next case gets a working DAC) but not retried again.
pub(crate) fn retry_once<C, T>(
    state: &mut C,
    mut attempt: impl FnMut(&mut C) -> T,
    failure: impl Fn(&T) -> Option<Failure>,
    mut recover: impl FnMut(&mut C, &Failure) -> Recovery,
    mut first_attempt: impl FnMut(&mut C, &T) -> Value,
    mark_retry: impl Fn(&mut T, Value),
) -> (T, Option<String>) {
    let mut value = attempt(state);
    let mut retried = false;
    loop {
        let Some(failed) = failure(&value) else {
            return (value, None);
        };
        match recover(state, &failed) {
            Recovery::NotNeeded => return (value, None),
            Recovery::Failed(reason) => return (value, Some(reason)),
            Recovery::Recovered if retried => return (value, None),
            Recovery::Recovered => {
                retried = true;
                let first = first_attempt(state, &value);
                value = attempt(state);
                mark_retry(&mut value, first);
            }
        }
    }
}

/// Whether a failed case left anything stuck: a stream that did not close or
/// retire, or a device that does not answer. Otherwise it is an ordinary
/// failure of that format and is not retried.
pub(crate) fn is_stuck(failed: &Failure, retired: bool, answered: bool) -> bool {
    failed.close_failed || !retired || !answered
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Step {
    InPlace,
    Reconnect,
    GiveUp,
}

/// What a stuck device needs, given the recoveries already spent.
pub(crate) fn next_step(recoveries: usize, retired: bool, answered: bool) -> Step {
    if recoveries >= MAX_RECOVERIES {
        Step::GiveUp
    } else if retired && answered {
        Step::InPlace
    } else {
        Step::Reconnect
    }
}

/// Waits for the driver to retire this DAC's stream, honouring the stop flags.
fn wait_retired(dac: &Dac, cancel: &AtomicBool, device_lost: &AtomicBool) -> bool {
    let retirement = dac.retirement();
    let deadline = Instant::now() + RETIREMENT_WAIT;
    loop {
        if retirement.wait(Duration::from_millis(500)) {
            return true;
        }
        if Instant::now() >= deadline
            || cancel.load(Ordering::Acquire)
            || device_lost.load(Ordering::Acquire)
        {
            return false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn failed(close_failed: bool) -> Failure {
        Failure {
            close_failed,
            error: "error".into(),
        }
    }

    /// Runs `retry_once` over scripted attempt outcomes and recoveries.
    fn script(
        outcomes: &[bool],
        recoveries: Vec<Recovery>,
    ) -> ((usize, bool, Value), Option<String>, usize) {
        let mut state = (0usize, recoveries.into_iter(), 0usize);
        let (value, terminal) = retry_once(
            &mut state,
            |(attempts, _, _)| {
                let ok = outcomes[*attempts];
                *attempts += 1;
                (*attempts, ok, Value::Null)
            },
            |(_, ok, _)| (!ok).then(|| failed(true)),
            |(_, recoveries, asked), _| {
                *asked += 1;
                recoveries.next().expect("scripted recovery")
            },
            |_, (attempt, _, _)| json!({"attempt": attempt}),
            |(_, _, first), value| *first = value,
        );
        let asked = state.2;
        (value, terminal, asked)
    }

    #[test]
    fn a_wedged_case_is_retried_once_after_recovery() {
        let ((attempts, ok, first), terminal, asked) =
            script(&[false, true], vec![Recovery::Recovered]);
        assert_eq!((attempts, ok, terminal, asked), (2, true, None, 1));
        assert_eq!(first, json!({"attempt": 1}), "the first attempt is kept");
    }

    #[test]
    fn a_second_wedge_is_recovered_but_not_retried_again() {
        let ((attempts, ok, _), terminal, asked) = script(
            &[false, false, true],
            vec![Recovery::Recovered, Recovery::Recovered],
        );
        assert_eq!((attempts, ok, terminal, asked), (2, false, None, 2));
    }

    #[test]
    fn an_unrecoverable_device_ends_the_run_and_an_ordinary_failure_does_not_retry() {
        let ((attempts, _, _), terminal, _) = script(
            &[false],
            vec![Recovery::Failed("device_unresponsive".into())],
        );
        assert_eq!(
            (attempts, terminal.as_deref()),
            (1, Some("device_unresponsive"))
        );
        let ((attempts, ok, _), terminal, _) = script(&[false], vec![Recovery::NotNeeded]);
        assert_eq!((attempts, ok, terminal), (1, false, None));
        let ((attempts, ok, _), _, asked) = script(&[true], vec![]);
        assert_eq!((attempts, ok, asked), (1, true, 0), "a pass costs nothing");
    }

    #[test]
    fn stuck_devices_are_recovered_in_place_reconnected_or_given_up() {
        // An ordinary failure: closed, retired and answering.
        assert!(!is_stuck(&failed(false), true, true));
        assert!(is_stuck(&failed(true), true, true));
        assert!(is_stuck(&failed(false), false, true));
        assert!(is_stuck(&failed(false), true, false));
        assert_eq!(next_step(0, true, true), Step::InPlace);
        // The AP80 case: retirement finished late, SET_INTERFACE unanswered.
        assert_eq!(next_step(0, true, false), Step::Reconnect);
        assert_eq!(next_step(0, false, true), Step::Reconnect);
        assert_eq!(next_step(MAX_RECOVERIES, true, true), Step::GiveUp);
    }
}
