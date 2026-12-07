//! Bounded, append-on-disk evidence and exact-format USB DAC acceptance runs.
//! The host must warn users to turn down the amplifier before starting. This
//! crate never changes hardware volume. USB delivery does not prove audibility.
mod conversion_check;
mod fallback;
mod host_timing;
mod producer_timing;
mod profiles_check;
mod recovery;
mod report_html;
use fallback::run_fallback;
pub use recovery::Reconnect;
use recovery::{DacSlot, Failure, Recoverable};
pub use report_html::write_html_report;
use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, SyncSender},
        Arc, Mutex,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use usbdac_core::{AltFormat, Capabilities, Dac, DacEvent, Encoding, StreamFormat, StreamRequest};

const LOG_LIMIT: u64 = 8 * 1024 * 1024;
const NATIVE_USB_LOG_RESERVE: u64 = 256 * 1024;
const NATIVE_USB_QUEUE_CAPACITY: usize = 128;
const TONE_HZ: f64 = 997.0;
const AMPLITUDE: f64 = 0.01;
/// Device probes after failures, per run: enough to see a state persist or
/// change without flooding the report.
const MAX_FAILURE_PROBES: usize = 8;
/// Host files the platform worker adds (`attachments/`): per file, and in all.
const ATTACHMENT_LIMIT: u64 = 8 * 1024 * 1024;
const ATTACHMENTS_LIMIT: u64 = 24 * 1024 * 1024;

/// When the last stream closed, for the settle time before the next open.
static LAST_STREAM_CLOSE: Mutex<Option<Instant>> = Mutex::new(None);

pub(crate) fn mark_stream_closed() {
    if let Ok(mut last) = LAST_STREAM_CLOSE.lock() {
        *last = Some(Instant::now());
    }
}

/// Milliseconds since the previous stream closed, if one has.
pub(crate) fn since_previous_close_ms() -> Option<u64> {
    LAST_STREAM_CLOSE
        .lock()
        .ok()
        .and_then(|last| last.map(|at| at.elapsed().as_millis() as u64))
}

#[derive(Debug, Clone, Serialize)]
pub struct RunOptions {
    pub duration_ms: u64,
    pub leg_timeout_ms: u64,
    /// Run the Passage Profiles cases after the exact matrix (see
    /// `profiles_check`).
    pub passage_profiles: bool,
}
impl Default for RunOptions {
    fn default() -> Self {
        Self {
            duration_ms: 1500,
            leg_timeout_ms: 10000,
            passage_profiles: true,
        }
    }
}
#[derive(Debug, Clone, Serialize)]
pub struct Progress {
    pub index: usize,
    pub total: usize,
    pub phase: String,
    pub leg: String,
}
#[derive(Debug, Clone, Serialize)]
pub struct LegResult {
    pub request: String,
    pub advertised_alt: String,
    pub negotiated: Option<String>,
    pub status: String,
    pub admission: Option<String>,
    pub error: Option<String>,
    pub termination_reason: Option<String>,
    pub error_stage: Option<String>,
    pub error_code: Option<String>,
    pub close_outcome: Value,
    pub payload_sha256: Option<String>,
    pub payload_bytes: u64,
    pub evidence: Value,
}
#[derive(Debug, Clone, Serialize)]
pub struct Report {
    pub schema_version: u32,
    pub started_unix_ms: u128,
    pub coverage: String,
    pub signal: Value,
    pub capabilities: Value,
    pub mode_coverage: Value,
    pub status: String,
    pub plan: Vec<Value>,
    pub unattempted_plan: Vec<Value>,
    pub admission_plan: Vec<Value>,
    pub unattempted_admission_plan: Vec<Value>,
    pub admission_results: Vec<LegResult>,
    pub fallback_results: Vec<Value>,
    pub termination_reason: Option<String>,
    pub legs: Vec<LegResult>,
    /// Fallback cases with accepted host-timing loss or a timing annotation
    /// after all normal checks passed. Only accepted losses count toward the cap.
    pub host_timing_incidents: Vec<Value>,
    /// Passage Profiles on this device: EQ at each verified rate, profile
    /// changes during playback, and bit-exact bypass.
    pub profile_results: Vec<Value>,
    /// What the device answered when asked directly after a failure: USB
    /// status, device descriptor, clock rate and validity (`Dac::probe`).
    pub failure_probes: Vec<Value>,
    /// Each time the DAC was found wedged after a case (stream not retired,
    /// or the device not answering) and how the run got it back: waiting
    /// (`recovered_in_place`), a replug (`reconnected`) or not at all.
    pub recoveries: Vec<Value>,
    pub cancelled: bool,
    pub error: Option<String>,
}

pub struct Capture {
    dir: PathBuf,
    started: Instant,
    file: Mutex<File>,
    debug: SyncSender<DebugMessage>,
    native_usb_debug: SyncSender<Value>,
    native_usb_dropped: AtomicU64,
    dropped: Arc<AtomicU64>,
    io_error: Arc<Mutex<Option<String>>>,
}
enum DebugMessage {
    Row(Value),
    Wake,
    Flush(mpsc::Sender<()>),
}

struct DebugBudget {
    written: u64,
    limit: u64,
    truncated: bool,
    marker: &'static [u8],
}

impl DebugBudget {
    fn write(&mut self, file: &mut File, row: &Value) -> io::Result<()> {
        if self.truncated {
            return Ok(());
        }
        let mut bytes = serde_json::to_vec(row)?;
        bytes.push(b'\n');
        let marker_len = self.marker.len() as u64;
        if bytes.len() > 65536 || self.written + bytes.len() as u64 + marker_len > self.limit {
            self.truncated = true;
            if self.written + marker_len <= self.limit {
                return file.write_all(self.marker);
            }
            return Ok(());
        }
        self.written += bytes.len() as u64;
        file.write_all(&bytes)
    }
}

impl Capture {
    pub fn new(path: impl AsRef<Path>) -> io::Result<Self> {
        fs::create_dir_all(path.as_ref())?;
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path.as_ref().join("timeline.jsonl"))?;
        let debug_file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path.as_ref().join("debug.jsonl"))?;
        let (debug, rx) = mpsc::sync_channel::<DebugMessage>(1024);
        let (native_usb_debug, native_usb_rx) = mpsc::sync_channel(NATIVE_USB_QUEUE_CAPACITY);
        let dropped = Arc::new(AtomicU64::new(0));
        let io_error = Arc::new(Mutex::new(None));
        let worker_error = io_error.clone();
        std::thread::Builder::new()
            .name("validator-debug-writer".into())
            .spawn(move || {
                let mut file = debug_file;
                let written = file.metadata().map(|m| m.len()).unwrap_or(0);
                let ordinary_limit = LOG_LIMIT - NATIVE_USB_LOG_RESERVE;
                let mut ordinary = DebugBudget {
                    written,
                    limit: ordinary_limit,
                    truncated: false,
                    marker: b"{\"kind\":\"debug_truncated\"}\n",
                };
                let mut native = DebugBudget {
                    written: written.saturating_sub(ordinary_limit),
                    limit: NATIVE_USB_LOG_RESERVE,
                    truncated: false,
                    marker: b"{\"kind\":\"native_usb_debug_truncated\"}\n",
                };
                while let Ok(message) = rx.recv() {
                    // Preserve backend errors and submit context even when
                    // ordinary logging fills its queue or file allowance.
                    for row in native_usb_rx.try_iter().take(NATIVE_USB_QUEUE_CAPACITY) {
                        if let Err(e) = native.write(&mut file, &row) {
                            *worker_error.lock().unwrap() =
                                Some(format!("native USB debug log: {e}"));
                        }
                    }
                    match message {
                        DebugMessage::Row(value) => {
                            if let Err(e) = ordinary.write(&mut file, &value) {
                                *worker_error.lock().unwrap() = Some(format!("debug log: {e}"));
                            }
                        }
                        DebugMessage::Wake => {}
                        DebugMessage::Flush(ack) => {
                            if let Err(e) = file.flush() {
                                *worker_error.lock().unwrap() = Some(format!("debug flush: {e}"));
                            }
                            let _ = ack.send(());
                        }
                    }
                }
            })?;
        let capture = Self {
            dir: path.as_ref().to_owned(),
            started: Instant::now(),
            file: Mutex::new(file),
            debug,
            native_usb_debug,
            native_usb_dropped: AtomicU64::new(0),
            dropped,
            io_error,
        };
        capture.record("capture_started", json!({"unix_ms": unix_ms()}));
        Ok(capture)
    }
    /// Thread-safe hook for host diagnostics, including forwarded Rust DEBUG logs.
    /// The timeline is capped; host values must not include credentials or secrets.
    pub fn record(&self, kind: &str, value: Value) {
        let row =
            json!({"elapsed_ms": self.started.elapsed().as_millis(), "kind": kind, "value": value});
        if kind == "driver_log" || kind == "rust_log" {
            if matches!(
                row["value"]["target"].as_str(),
                Some("usbdac_core::transport::libusb" | "usbdac_core::transport::iso_submit")
            ) {
                if self.native_usb_debug.try_send(row).is_ok() {
                    let _ = self.debug.try_send(DebugMessage::Wake);
                } else {
                    self.native_usb_dropped.fetch_add(1, Ordering::Relaxed);
                }
                return;
            }
            if self.debug.try_send(DebugMessage::Row(row)).is_err() {
                self.dropped.fetch_add(1, Ordering::Relaxed);
            }
            return;
        }
        if let Ok(mut file) = self.file.lock() {
            let mut bytes = serde_json::to_vec(&row).unwrap_or_default();
            if bytes.len() > 65536 {
                bytes = b"{\"kind\":\"oversized_event_omitted\"}".to_vec();
            }
            bytes.push(b'\n');
            if let Err(e) = file.write_all(&bytes).and_then(|_| file.flush()) {
                *self.io_error.lock().unwrap() = Some(format!("timeline: {e}"));
            }
        }
    }
    /// Flush bounded debug output and report any capture write failure.
    pub fn flush_debug(&self) -> io::Result<()> {
        let (tx, rx) = mpsc::channel();
        self.debug
            .send(DebugMessage::Flush(tx))
            .map_err(|_| io::Error::other("debug writer stopped"))?;
        rx.recv()
            .map_err(|_| io::Error::other("debug writer stopped"))?;
        self.record(
            "debug_queue",
            json!({
                "dropped": self.dropped.load(Ordering::Relaxed),
                "native_usb_dropped": self.native_usb_dropped.load(Ordering::Relaxed),
            }),
        );
        if let Some(error) = self.io_error.lock().unwrap().clone() {
            return Err(io::Error::other(error));
        }
        Ok(())
    }

    pub fn run(
        &self,
        dac: &Dac,
        options: RunOptions,
        cancel: &AtomicBool,
        progress: impl Fn(&Progress),
    ) -> Report {
        self.run_with_device_loss(dac, options, cancel, &AtomicBool::new(false), progress)
    }

    /// Runs the suite on a borrowed DAC. A wedged DAC is waited for and
    /// probed, and a case it wedged is retried once; a DAC that stays silent
    /// ends the run as `device_unresponsive` (there is no way to reconnect a
    /// borrowed handle; see [`Self::run_reconnecting`]).
    pub fn run_with_device_loss(
        &self,
        dac: &Dac,
        options: RunOptions,
        cancel: &AtomicBool,
        device_lost: &AtomicBool,
        progress: impl Fn(&Progress),
    ) -> Report {
        let mut slot = DacSlot::Borrowed(dac);
        let mut run = Recoverable {
            slot: &mut slot,
            reconnect: None,
            cancel,
            device_lost,
        };
        self.run_inner(&mut run, options, progress)
    }

    /// Runs the suite on an owned DAC that the host can reconnect: when the
    /// DAC stays silent after a case, `reconnect` gets it (typically the user
    /// replugs it) and the run resumes with the reopened one. Returns the
    /// DAC to close, or `None` if the last reconnect did not produce one.
    pub fn run_reconnecting(
        &self,
        dac: Dac,
        options: RunOptions,
        cancel: &AtomicBool,
        device_lost: &AtomicBool,
        reconnect: &dyn Reconnect,
        progress: impl Fn(&Progress),
    ) -> (Report, Option<Dac>) {
        let mut slot = DacSlot::Owned(Some(dac));
        let mut run = Recoverable {
            slot: &mut slot,
            reconnect: Some(reconnect),
            cancel,
            device_lost,
        };
        let report = self.run_inner(&mut run, options, progress);
        let dac = match slot {
            DacSlot::Owned(dac) => dac,
            DacSlot::Borrowed(_) => None,
        };
        (report, dac)
    }

    fn run_inner(
        &self,
        run: &mut Recoverable<'_, '_>,
        options: RunOptions,
        progress: impl Fn(&Progress),
    ) -> Report {
        let (cancel, device_lost) = (run.cancel, run.device_lost);
        let dac = run.slot.get();
        let mut report = Report { schema_version: 1, started_unix_ms: unix_ms(), coverage: "Each advertised alternate: all discrete rates and standard points within ranges. Separate standard admission probes challenge unrepresented exact requests; unexpected admission is not evidence of decoding. DoP transport is not proof of DAC decoding.".into(), signal: json!({"frequency_hz": TONE_HZ, "amplitude_peak": AMPLITUDE, "channel_polarity": "even positive, odd inverted", "dsd": "first-order delta-sigma, initial integrator zero, chronological MSB-first", "digest": "SHA-256 of bytes accepted by stream.write; DoP marker supplied by driver"}), capabilities: Value::Null, mode_coverage: Value::Null, status: "running".into(), plan: vec![], unattempted_plan: vec![], admission_plan: vec![], unattempted_admission_plan: vec![], admission_results: vec![], fallback_results: vec![], termination_reason: None, legs: vec![], host_timing_incidents: vec![], profile_results: vec![], failure_probes: vec![], recoveries: vec![], cancelled: false, error: None };
        self.record("run_started", json!({"options": options, "info": format!("{:?}", dac.info()), "volume": format!("{:?}", dac.volume().map(|v| v.get()))}));
        let caps = match dac.capabilities() {
            Ok(c) => c,
            Err(e) => {
                report.status = if is_device_lost(&e) || device_lost.load(Ordering::Acquire) {
                    report.termination_reason = Some("device_lost".into());
                    "device_lost"
                } else {
                    "failed"
                }
                .into();
                report.error = Some(format!("capabilities [{}]: {}", e.code(), e));
                self.save(&report);
                return report;
            }
        };
        self.record("capabilities", json!({"debug": format!("{caps:#?}")}));
        report.capabilities = json!({"supports_pcm": caps.supports_pcm, "pcm_sample_rates": caps.pcm_sample_rates, "pcm_bit_depths": caps.pcm_bit_depths, "supports_dop": caps.supports_dop, "dop_max_dsd_bit_rate": caps.dop_max_dsd_bit_rate, "supports_native_dsd": caps.supports_native_dsd, "native_dsd_bit_rates": caps.native_dsd_bit_rates});
        let plans = matrix(&caps);
        let probes = admission_matrix(&caps, &plans);
        report.admission_plan = probes.iter().map(|p| json!({"mode":mode(&p.request.encoding), "rate_hz":request_rate(&p.request), "request":format!("{:?}",p.request)})).collect();
        report.unattempted_admission_plan = report.admission_plan.clone();
        self.record(
            "admission_plan",
            json!({"cases": report.admission_plan.len(), "details": "report.json"}),
        );
        report.plan = plans.iter().map(|p| json!({"mode": mode(&p.request.encoding), "rate_hz": request_rate(&p.request), "request": format!("{:?}", p.request), "advertised_alt": p.alt, "identity": p.identity})).collect();
        report.unattempted_plan = report.plan.clone();
        report.mode_coverage = mode_coverage(&plans, &report.legs);
        if plans.is_empty() {
            report.status = "no_cases".into();
        }
        self.record("plan", json!(report.plan));
        self.save(&report);
        let mut dop_fallback_requests: Vec<StreamRequest> = Vec::new();
        for (index, plan) in plans.iter().enumerate() {
            if let Some(reason) = stop_reason(cancel, device_lost) {
                report.termination_reason = Some(reason.into());
                break;
            }
            let p = Progress {
                index,
                total: plans.len(),
                phase: "running".into(),
                leg: format!("{:?}", plan.request),
            };
            progress(&p);
            self.record("progress", json!(p));
            self.record("mode_transition", json!({"index": index, "request": format!("{:?}", plan.request), "advertised_alt": plan.alt}));
            let (result, stuck) = self.leg_with_recovery(run, &mut report, "exact", plan, &options);
            let mut terminal = result.termination_reason.clone().or(stuck);
            let is_dop = matches!(plan.request.encoding, Encoding::DoP);
            let dop_unconfirmed = is_dop
                && result.negotiated.is_some()
                && matches!(result.status.as_str(), "passed_usb" | "not_covered")
                && result.close_outcome["status"] != "failed";
            let exact_rejected = result.status == "unsupported"
                && result.error_stage.as_deref() == Some("negotiate");
            let should_fallback = (exact_rejected || dop_unconfirmed)
                && terminal.is_none()
                && (!is_dop || !dop_fallback_requests.contains(&plan.request));
            report.legs.push(result);
            report.unattempted_plan = unattempted_plan(&report.plan, report.legs.len());
            report.mode_coverage = mode_coverage(&plans, &report.legs);
            self.save(&report);
            if should_fallback {
                if is_dop {
                    dop_fallback_requests.push(plan.request);
                }
                let p = Progress {
                    index,
                    total: plans.len(),
                    phase: "fallback".into(),
                    leg: format!("{:?}", plan.request),
                };
                progress(&p);
                self.record("progress", json!(p));
                self.record("stream_settle", json!({"phase": "fallback",
                    "request": format!("{:?}", plan.request), "since_previous_close_ms": since_previous_close_ms()}));
                let trigger = if exact_rejected {
                    "exact_unsupported"
                } else {
                    "dop_decoder_unconfirmed"
                };
                let (fallback, stuck) = self.fallback_with_recovery(
                    run,
                    &mut report,
                    &caps,
                    &plan.request,
                    trigger,
                    &options,
                );
                if let Some(reason) = fallback.get("termination_reason").and_then(Value::as_str) {
                    terminal = Some(reason.into());
                }
                terminal = stuck.or(terminal);
                report.fallback_results.push(fallback);
                self.save(&report);
            }
            if terminal.is_some() {
                report.termination_reason = terminal;
                break;
            }
        }
        // Passage Profiles needs only the verified exact formats, so it runs
        // before the long admission and fallback phases: a later stop cannot
        // cost its evidence.
        if report.termination_reason.is_none() && options.passage_profiles {
            self.run_profiles(run, &plans, &mut report, &options, &progress);
        }
        if report.termination_reason.is_none() {
            for (index, plan) in probes.iter().enumerate() {
                if let Some(reason) = stop_reason(cancel, device_lost) {
                    report.termination_reason = Some(reason.into());
                    break;
                }
                let p = Progress {
                    index,
                    total: probes.len(),
                    phase: "probing".into(),
                    leg: format!("{:?}", plan.request),
                };
                progress(&p);
                self.record("progress", json!(p));
                let (result, stuck) =
                    self.leg_with_recovery(run, &mut report, "admission", plan, &options);
                let mut terminal = result.termination_reason.clone().or(stuck);
                let is_dop = matches!(plan.request.encoding, Encoding::DoP);
                let expected_rejected = result.admission.as_deref() == Some("expected_rejected");
                let dop_unconfirmed = is_dop
                    && result.admission.as_deref() == Some("unexpected_admitted")
                    && result.status == "passed_usb"
                    && result.close_outcome["status"] != "failed";
                let should_fallback = (expected_rejected || dop_unconfirmed)
                    && terminal.is_none()
                    && (!is_dop || !dop_fallback_requests.contains(&plan.request));
                let checkpoint = result.admission.as_deref() == Some("unexpected_admitted")
                    || terminal.is_some()
                    || (index + 1) % 32 == 0
                    || should_fallback;
                report.admission_results.push(result);
                report.unattempted_admission_plan =
                    unattempted_plan(&report.admission_plan, report.admission_results.len());
                if checkpoint {
                    self.save(&report);
                }
                if should_fallback {
                    if is_dop {
                        dop_fallback_requests.push(plan.request);
                    }
                    let p = Progress {
                        index,
                        total: probes.len(),
                        phase: "fallback".into(),
                        leg: format!("{:?}", plan.request),
                    };
                    progress(&p);
                    self.record("progress", json!(p));
                    self.record("stream_settle", json!({"phase": "fallback",
                        "request": format!("{:?}", plan.request), "since_previous_close_ms": since_previous_close_ms()}));
                    let trigger = if expected_rejected {
                        "exact_unsupported"
                    } else {
                        "dop_decoder_unconfirmed"
                    };
                    let (fallback, stuck) = self.fallback_with_recovery(
                        run,
                        &mut report,
                        &caps,
                        &plan.request,
                        trigger,
                        &options,
                    );
                    if let Some(reason) = fallback.get("termination_reason").and_then(Value::as_str)
                    {
                        terminal = Some(reason.into());
                    }
                    terminal = stuck.or(terminal);
                    report.fallback_results.push(fallback);
                    self.save(&report);
                }
                if terminal.is_some() {
                    report.termination_reason = terminal;
                    break;
                }
            }
        }
        if report.termination_reason.as_deref() != Some("device_lost") {
            report.termination_reason = stop_reason(cancel, device_lost)
                .map(str::to_owned)
                .or(report.termination_reason);
        }
        report.unattempted_plan = unattempted_plan(&report.plan, report.legs.len());
        report.host_timing_incidents = host_timing_incidents(&report.fallback_results);
        report.cancelled = report.termination_reason.as_deref() == Some("cancelled");
        if report.termination_reason.as_deref() == Some("device_lost") {
            report.status = "device_lost".into();
        } else if report.cancelled {
            report.status = "cancelled".into();
        } else if matches!(
            report.termination_reason.as_deref(),
            Some("retirement_failed" | "device_unresponsive")
        ) || !required_fallbacks_verified(&report)
            || report.legs.len() != plans.len()
            || report.admission_results.len() != probes.len()
        {
            report.status = "failed".into();
        } else if plans.is_empty()
            && report
                .admission_results
                .iter()
                .all(|r| r.admission.as_deref() == Some("expected_rejected"))
            && report
                .fallback_results
                .iter()
                .all(|r| !matches!(r["status"].as_str(), Some("failed" | "inconclusive")))
        {
            report.status = "no_cases".into();
        } else if !plans.is_empty() || !probes.is_empty() {
            report.status = if report.recoveries.is_empty()
                && report.legs.iter().all(|l| l.status == "passed_usb")
                && report
                    .profile_results
                    .iter()
                    .all(|r| r["status"] == "passed_usb" || r["status"] == "not_applicable")
                && report
                    .admission_results
                    .iter()
                    .all(|r| r.admission.as_deref() == Some("expected_rejected"))
                && report
                    .fallback_results
                    .iter()
                    .all(|r| !matches!(r["status"].as_str(), Some("failed" | "inconclusive")))
            {
                "passed_usb"
            } else {
                "completed_with_findings"
            }
            .into();
        }
        progress(&Progress {
            index: report.legs.len(),
            total: plans.len(),
            phase: "finished".into(),
            leg: String::new(),
        });
        self.save(&report);
        report
    }
    /// One exact or admission leg, recovered and retried once if it wedged
    /// the device.
    fn leg_with_recovery(
        &self,
        run: &mut Recoverable<'_, '_>,
        report: &mut Report,
        phase: &str,
        plan: &Plan,
        options: &RunOptions,
    ) -> (LegResult, Option<String>) {
        let (cancel, device_lost) = (run.cancel, run.device_lost);
        let finished = if phase == "admission" {
            "admission_finished"
        } else {
            "leg_finished"
        };
        self.with_recovery(
            run,
            report,
            phase,
            &format!("{:?}", plan.request),
            |dac| {
                let result = self.run_leg(dac, plan, options, cancel, device_lost);
                self.record(finished, leg_summary(&result, plan.identity));
                result
            },
            leg_failure,
            |result| {
                json!({"status": result.status, "error": result.error,
                       "error_stage": result.error_stage, "close_outcome": result.close_outcome})
            },
            |result, first| result.evidence["first_attempt"] = first,
        )
    }

    /// One converted fallback, recovered and retried once if it wedged the
    /// device. A retirement failure that was recovered stays in the evidence
    /// (`close_failure`) but no longer ends the run.
    fn fallback_with_recovery(
        &self,
        run: &mut Recoverable<'_, '_>,
        report: &mut Report,
        caps: &Capabilities,
        request: &StreamRequest,
        trigger: &str,
        options: &RunOptions,
    ) -> (Value, Option<String>) {
        let (cancel, device_lost) = (run.cancel, run.device_lost);
        let (mut fallback, stuck) = self.with_recovery(
            run,
            report,
            "fallback",
            &format!("{request:?}"),
            |dac| {
                let mut fallback = run_fallback(dac, caps, request, options, cancel, device_lost);
                fallback["trigger"] = json!(trigger);
                self.record("fallback_finished", fallback_summary(&fallback));
                fallback
            },
            |fallback| {
                let terminal = fallback["termination_reason"].as_str();
                (matches!(fallback["status"].as_str(), Some("failed" | "inconclusive"))
                    && !matches!(terminal, Some("device_lost" | "cancelled")))
                .then(|| Failure {
                    close_failed: terminal == Some("retirement_failed"),
                    error: error_text(&fallback["error"], &fallback["close"]),
                })
            },
            |fallback| {
                json!({"status": fallback["status"], "error": fallback["error"],
                       "close": fallback["close"], "termination_reason": fallback["termination_reason"]})
            },
            |fallback, first| fallback["first_attempt"] = first,
        );
        if stuck.is_none() && fallback["termination_reason"] == "retirement_failed" {
            fallback["close_failure"] = json!("retirement_failed");
            fallback["termination_reason"] = Value::Null;
        }
        (fallback, stuck)
    }

    /// The Passage Profiles cases, run right after the exact matrix on the
    /// PCM formats it verified: `eq_apply` at each rate, `live_change` at the highest and
    /// `bypass` at the lowest.
    fn run_profiles(
        &self,
        run: &mut Recoverable<'_, '_>,
        plans: &[Plan],
        report: &mut Report,
        options: &RunOptions,
        progress: &impl Fn(&Progress),
    ) {
        let (cancel, device_lost) = (run.cancel, run.device_lost);
        let passed: Vec<(StreamRequest, &Value)> = plans
            .iter()
            .zip(&report.legs)
            .filter(|(_, leg)| leg.status == "passed_usb")
            .map(|(plan, leg)| (plan.request, &leg.evidence["format"]))
            .collect();
        let rates = profiles_check::candidates(&passed);
        if rates.is_empty() {
            report
                .profile_results
                .push(json!({"case": "all", "status": "not_applicable",
                "reason": "no verified mono or stereo PCM format at 8, 16, 24 or 32 bits and 32 kHz or more"}));
            self.save(report);
            return;
        }
        let mut cases: Vec<(&str, StreamRequest)> =
            rates.iter().map(|request| ("eq_apply", *request)).collect();
        cases.push(("live_change", *rates.last().expect("not empty")));
        cases.push(("bypass", rates[0]));
        let total = cases.len();
        for (index, (name, request)) in cases.into_iter().enumerate() {
            if let Some(reason) = stop_reason(cancel, device_lost) {
                report.termination_reason = Some(reason.into());
                break;
            }
            let p = Progress {
                index,
                total,
                phase: "profiles".into(),
                leg: format!("{name} {request:?}"),
            };
            progress(&p);
            self.record("progress", json!(p));
            let (result, stuck) = self.with_recovery(
                run,
                report,
                name,
                &format!("{request:?}"),
                |dac| {
                    let mut transport = profiles_check::DacTransport {
                        dac,
                        cancel,
                        device_lost,
                    };
                    let result = match name {
                        "eq_apply" => {
                            profiles_check::eq_apply(&mut transport, &request, options.duration_ms)
                        }
                        "live_change" => profiles_check::live_change(&mut transport, &request),
                        _ => profiles_check::bypass(&mut transport, &request),
                    };
                    self.record(
                        "profile_case_finished",
                        json!({"case": name, "status": result["status"], "checks": result["checks"],
                               "request": format!("{request:?}")}),
                    );
                    result
                },
                |result| {
                    (result["status"] == "failed").then(|| Failure {
                        close_failed: result["close"]["status"] == "failed",
                        error: error_text(&result["error"], &result["close"]["message"]),
                    })
                },
                |result| {
                    json!({"status": result["status"], "error": result["error"],
                           "close": result["close"], "checks": result["checks"]})
                },
                |result, first| result["first_attempt"] = first,
            );
            let terminal = result["termination_reason"]
                .as_str()
                .map(str::to_owned)
                .or(stuck);
            report.profile_results.push(result);
            self.save(report);
            if terminal.is_some() {
                report.termination_reason = terminal;
                break;
            }
        }
    }

    /// Asks the device directly (`Dac::probe`): whether it still answers USB
    /// and how its clock stands. The flag is whether it answered GET_STATUS.
    pub(crate) fn device_probe(&self, dac: &Dac) -> (Value, bool) {
        match dac.probe(None) {
            Ok(probe) => {
                let outcome = |elapsed: u64, result: Result<Value, String>| match result {
                    Ok(value) => json!({"elapsed_us": elapsed, "ok": value}),
                    Err(error) => json!({"elapsed_us": elapsed, "error": error}),
                };
                let answered = probe.device_status.result.is_ok();
                (
                    json!({
                        "device_status": outcome(probe.device_status.elapsed_us,
                            probe.device_status.result.clone().map(|s| json!(s))),
                        "device_descriptor_hex": outcome(probe.device_descriptor.elapsed_us,
                            probe.device_descriptor.result.clone().map(|bytes| json!(
                                bytes.iter().map(|b| format!("{b:02x}")).collect::<String>()))),
                        "clock_sample_rate_hz": probe.sample_rate_hz.as_ref().map(|o|
                            outcome(o.elapsed_us, o.result.clone().map(|r| json!(r)))),
                        "clock_valid": probe.clock_valid.as_ref().map(|o|
                            outcome(o.elapsed_us, o.result.clone().map(|v| json!(v)))),
                    }),
                    answered,
                )
            }
            Err(error) => (
                json!({"probe_error": format!("[{}] {error}", error.code())}),
                false,
            ),
        }
    }

    /// Records the probe taken after a failure, up to `MAX_FAILURE_PROBES`.
    pub(crate) fn push_failure_probe(
        &self,
        report: &mut Report,
        dac: &Dac,
        phase: &str,
        request: &str,
        error: &str,
        probe: &Value,
    ) {
        if report.failure_probes.len() >= MAX_FAILURE_PROBES {
            return;
        }
        let traced = dac.feedback_trace().map(|trace| format_json(&trace.format));
        let entry = json!({
            "phase": phase, "request": request, "error": error,
            "elapsed_ms": self.started.elapsed().as_millis() as u64,
            "last_stream_format": traced, "probe": probe,
        });
        self.record("failure_probe", entry.clone());
        report.failure_probes.push(entry);
        self.save(report);
    }

    /// Adds a host diagnostic file to the capture (for example macOS's USB
    /// log or IORegistry): `attachments/<name>`, truncated to 8 MB.
    pub fn add_attachment(&self, name: &str, bytes: &[u8]) {
        let safe: String = name
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let result = (|| -> io::Result<()> {
            let dir = self.dir.join("attachments");
            fs::create_dir_all(&dir)?;
            let limit = (ATTACHMENT_LIMIT as usize).min(bytes.len());
            fs::write(dir.join(&safe), &bytes[..limit])
        })();
        match result {
            Ok(()) => self.record(
                "attachment_added",
                json!({"name": safe, "bytes": bytes.len(), "truncated": bytes.len() as u64 > ATTACHMENT_LIMIT}),
            ),
            Err(error) => self.record(
                "capture_warning",
                json!({"message": format!("attachment {safe}: {error}")}),
            ),
        }
    }

    fn save(&self, report: &Report) {
        let result = (|| -> io::Result<()> {
            let data = serde_json::to_vec_pretty(report)?;
            let tmp = self.dir.join("report.json.tmp");
            fs::write(&tmp, data)?;
            fs::rename(tmp, self.dir.join("report.json"))
        })();
        if let Err(e) = result {
            *self.io_error.lock().unwrap() = Some(format!("report: {e}"));
        }
    }
    pub fn export_zip(
        &self,
        path: impl AsRef<Path>,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.record("export_requested", json!({}));
        let mut warnings = Vec::new();
        if let Err(error) = self.flush_debug() {
            warnings.push(format!("capture flush: {error}"));
            self.record(
                "capture_warning",
                json!({"message":format!("capture flush: {error}")}),
            );
        }
        if let Err(error) = write_html_report(&self.dir) {
            let _ = fs::remove_file(self.dir.join("report.html"));
            warnings.push(format!("HTML report unavailable: {error}"));
        }
        let destination = path.as_ref();
        let parent = destination
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        static EXPORT_ID: AtomicU64 = AtomicU64::new(0);
        let staging = parent.join(format!(
            ".usbdac-export-{}-{}.tmp",
            std::process::id(),
            EXPORT_ID.fetch_add(1, Ordering::Relaxed)
        ));
        // Do not remove a pre-existing path if create_new fails.
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&staging)?;
        let write_result = (|| -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
            let mut zip = zip::ZipWriter::new(file);
            let options = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            let mut buffer = [0u8; 32 * 1024];
            for name in [
                "timeline.jsonl",
                "debug.jsonl",
                "report.json",
                "report.html",
            ] {
                let mut source = match File::open(self.dir.join(name)) {
                    Ok(file) => file,
                    Err(error)
                        if (name == "report.json" || name == "report.html")
                            && error.kind() == io::ErrorKind::NotFound =>
                    {
                        continue
                    }
                    Err(error) => {
                        warnings.push(format!("{name} unavailable: {error}"));
                        continue;
                    }
                };
                zip.start_file(name, options)?;
                loop {
                    match source.read(&mut buffer) {
                        Ok(0) => break,
                        Ok(count) => zip.write_all(&buffer[..count])?,
                        Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                        Err(error) => {
                            warnings.push(format!("{name} read incomplete: {error}"));
                            break;
                        }
                    }
                }
            }
            let mut attached = 0u64;
            if let Ok(entries) = fs::read_dir(self.dir.join("attachments")) {
                let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
                paths.sort();
                for path in paths {
                    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                        continue;
                    };
                    let bytes = match fs::read(&path) {
                        Ok(bytes) => bytes,
                        Err(error) => {
                            warnings.push(format!("attachment {name} unavailable: {error}"));
                            continue;
                        }
                    };
                    if attached + bytes.len() as u64 > ATTACHMENTS_LIMIT {
                        warnings.push(format!("attachment {name} omitted: attachments over 24 MB"));
                        continue;
                    }
                    attached += bytes.len() as u64;
                    zip.start_file(format!("attachments/{name}"), options)?;
                    zip.write_all(&bytes)?;
                }
            }
            zip.start_file("capture-status.json", options)?;
            serde_json::to_writer_pretty(
                &mut zip,
                &json!({"partial": !warnings.is_empty(), "warnings": warnings}),
            )?;
            zip.start_file("README.txt", options)?;
            zip.write_all(b"USB transport evidence is not proof of audible output or DoP decoding. Timeline and report may contain device identifiers. See capture-status.json for missing or incomplete evidence.\n")?;
            zip.finish()?.sync_all()?;
            fs::rename(&staging, destination)?;
            Ok(())
        })();
        if write_result.is_err() {
            let _ = fs::remove_file(&staging);
        }
        write_result
    }

    fn run_leg(
        &self,
        dac: &Dac,
        plan: &Plan,
        options: &RunOptions,
        cancel: &AtomicBool,
        device_lost: &AtomicBool,
    ) -> LegResult {
        let timing_origin = Instant::now();
        let mut timing = producer_timing::ProducerTimingCapture::new(timing_origin);
        let mut result = LegResult {
            request: format!("{:?}", plan.request),
            advertised_alt: plan.alt.clone(),
            negotiated: None,
            status: "failed".into(),
            admission: None,
            error: None,
            termination_reason: None,
            error_stage: None,
            error_code: None,
            close_outcome: json!({"status":"not_opened"}),
            payload_sha256: None,
            payload_bytes: 0,
            evidence: json!({}),
        };
        let since_close = since_previous_close_ms();
        self.record(
            "stream_settle",
            json!({"request": format!("{:?}", plan.request), "since_previous_close_ms": since_close}),
        );
        let negotiation_started = Instant::now();
        let negotiation = dac.negotiate(&plan.request);
        timing.record(
            "negotiation",
            negotiation_started,
            negotiation_started.elapsed(),
            0,
            0,
            false,
        );
        let format = match negotiation {
            Ok(f) => f,
            Err(e) => {
                if is_device_lost(&e) {
                    mark_stop(&mut result, "device_lost", "negotiate");
                    return result;
                }
                if plan.probe {
                    let classification = admission_error(&e);
                    result.admission = Some(classification.into());
                    result.status = classification.into();
                    result.error_stage = Some("negotiate".into());
                    result.error_code = Some(e.code().into());
                    result.error = Some(e.to_string());
                    return result;
                }
                result.status = if e.code() == "unsupported" {
                    "unsupported"
                } else if e.code() == "clock_unverified" {
                    "unverified"
                } else {
                    "failed"
                }
                .into();
                result.error_stage = Some("negotiate".into());
                result.error_code = Some(e.code().into());
                result.error = Some(e.to_string());
                return result;
            }
        };
        result.negotiated = Some(format!("{format:#?}"));
        result.evidence["format"] = format_json(&format);
        if !exact_format(&plan.request, &format) {
            if plan.probe {
                result.admission = Some("inconclusive".into());
                result.status = "inconclusive".into();
            } else {
                result.status = "failed".into();
            }
            result.error_stage = Some("negotiate".into());
            result.error_code = Some("format_drift".into());
            result.error = Some(
                "Negotiated format differs from exact request; playback was not attempted".into(),
            );
            return result;
        }
        if let Some(reason) = stop_reason(cancel, device_lost) {
            mark_stop(&mut result, reason, "negotiate");
            return result;
        }
        if plan.probe {
            result.admission = Some("unexpected_admitted".into());
        }
        if !plan.probe
            && (
                format.interface_number,
                format.alt_setting,
                format.subslot_bytes,
                format.valid_bits,
            ) != plan.identity
        {
            result.status = "not_covered".into();
            result.error = Some("Exact request selected a different alternate; this advertised alternate was not exercised".into());
            return result;
        }
        let events = Arc::new(Mutex::new(Vec::<String>::new()));
        let sink = events.clone();
        let event_lost = Arc::new(AtomicBool::new(false));
        let lost_sink = event_lost.clone();
        let stream = match dac.open_stream(
            &format,
            Arc::new(move |e: DacEvent| {
                if matches!(&e, DacEvent::DeviceLost)
                    || matches!(&e, DacEvent::Error(error) if is_device_lost(error))
                {
                    lost_sink.store(true, Ordering::Release);
                }
                if let Ok(mut events) = sink.try_lock() {
                    if events.len() < 1024 {
                        events.push(format!("{e:?}"));
                    }
                }
            }),
        ) {
            Ok(s) => s,
            Err(e) => {
                if is_device_lost(&e) {
                    mark_stop(&mut result, "device_lost", "open");
                    return result;
                }
                result.error_stage = Some("open".into());
                result.error_code = Some(e.code().into());
                result.status = if e.code() == "unsupported" {
                    "unsupported"
                } else if e.code() == "clock_unverified" {
                    "unverified"
                } else {
                    "failed"
                }
                .into();
                result.error = Some(e.to_string());
                return result;
            }
        };
        let deadline = Instant::now() + Duration::from_millis(options.leg_timeout_ms.max(100));
        let mut generator = Signal::new(&format);
        let mut hash = Sha256::new();
        let frames = u64::from(format.sample_rate) * options.duration_ms.clamp(300, 10000) / 1000;
        let mut remaining = frames;
        let mut pending = Vec::new();
        let mut offset = 0;
        let mut prefix = Vec::new();
        let mut next_sample = Instant::now();
        while remaining > 0 || offset < pending.len() {
            if Instant::now() >= next_sample {
                let started = Instant::now();
                let sample = stream.stats();
                timing.sample(&sample, false);
                timing.record(
                    "diagnostic_sampling",
                    started,
                    started.elapsed(),
                    0,
                    0,
                    false,
                );
                next_sample = Instant::now() + Duration::from_millis(20);
            }
            if event_lost.load(Ordering::Acquire) {
                mark_stop(&mut result, "device_lost", "stream");
                break;
            }
            if let Some(reason) = stop_reason(cancel, device_lost) {
                mark_stop(&mut result, reason, "stream");
                break;
            }
            if Instant::now() >= deadline {
                result.error_stage = Some("write".into());
                result.error_code = Some("timeout".into());
                result.error = Some("write deadline exceeded".into());
                break;
            }
            if offset == pending.len() {
                let count = remaining.min(256) as usize;
                let started = Instant::now();
                pending = generator.frames(count);
                timing.record(
                    "generation_on_demand",
                    started,
                    started.elapsed(),
                    0,
                    pending.len(),
                    false,
                );
                offset = 0;
                remaining -= count as u64;
            }
            let started = Instant::now();
            let write = stream.write(&pending[offset..]);
            timing.record(
                "ring_enqueue",
                started,
                started.elapsed(),
                write.as_ref().copied().unwrap_or(0),
                write.as_ref().copied().unwrap_or(0),
                matches!(&write, Ok(0)),
            );
            match write {
                Ok(0) => {
                    let started = Instant::now();
                    std::thread::sleep(Duration::from_millis(2));
                    timing.record("backpressure_wait", started, started.elapsed(), 0, 0, true);
                }
                Ok(n) => {
                    let started = Instant::now();
                    if prefix.len() < 64 {
                        let count = n.min(64 - prefix.len());
                        prefix.extend_from_slice(&pending[offset..offset + count]);
                    }
                    hash.update(&pending[offset..offset + n]);
                    result.payload_bytes += n as u64;
                    offset += n;
                    timing.record(
                        "source_verification_hash",
                        started,
                        started.elapsed(),
                        n,
                        n,
                        false,
                    );
                }
                Err(e) => {
                    if is_device_lost(&e) {
                        mark_stop(&mut result, "device_lost", "write");
                        break;
                    }
                    result.error_stage = Some("write".into());
                    result.error_code = Some(e.code().into());
                    result.error = Some(e.to_string());
                    break;
                }
            }
        }
        if result.error.is_none() {
            if let Err(e) = stream.drain() {
                if is_device_lost(&e) {
                    mark_stop(&mut result, "device_lost", "drain");
                } else {
                    result.error_stage = Some("drain".into());
                    result.error_code = Some(e.code().into());
                    result.error = Some(e.to_string());
                }
            }
        }
        while result.error.is_none() && !stream.is_drained() {
            if Instant::now() >= next_sample {
                let started = Instant::now();
                let sample = stream.stats();
                timing.sample(&sample, false);
                timing.record(
                    "diagnostic_sampling",
                    started,
                    started.elapsed(),
                    0,
                    0,
                    false,
                );
                next_sample = Instant::now() + Duration::from_millis(20);
            }
            if event_lost.load(Ordering::Acquire) {
                mark_stop(&mut result, "device_lost", "stream");
                break;
            }
            if let Some(reason) = stop_reason(cancel, device_lost) {
                mark_stop(&mut result, reason, "stream");
                break;
            }
            if Instant::now() >= deadline {
                result.error_stage = Some("drain".into());
                result.error_code = Some("timeout".into());
                result.error = Some("drain deadline exceeded".into());
                break;
            }
            let started = Instant::now();
            std::thread::sleep(Duration::from_millis(5));
            timing.record("drain_wait", started, started.elapsed(), 0, 0, false);
        }
        let stats = stream.stats();
        timing.sample(&stats, true);
        let (edges, edge_dropped) = producer_timing::worker_edges(dac, timing_origin);
        let producer_timing = timing.finish(stats.underruns, &edges, edge_dropped, 0);
        let feedback = stream.explicit_feedback_diagnostics();
        result.payload_sha256 = Some(format!("{:x}", hash.finalize()));
        let prefix_hex: String = prefix.iter().map(|b| format!("{b:02x}")).collect();
        // The driver's own reason, read before close: closing reports NoStream.
        let blocker = stream.bit_perfect_blocker();
        result.evidence = json!({"format": format_json(&format), "producer_timing":producer_timing, "payload_prefix_hex": prefix_hex, "stats": {"bit_perfect": stats.bit_perfect, "payload_verified": stats.payload_verified, "clock_verified": stats.clock_verified, "underruns": stats.underruns, "lost_frames": stats.lost_frames, "short_packets": stats.short_packets, "zero_packets": stats.zero_packets, "urb_timeouts": stats.urb_timeouts, "frames_written": stats.frames_written, "played_frames": stats.played_frames, "completed_transfers": stats.completed_transfers, "feedback_reports": stats.feedback_reports, "feedback_rate_hz": stats.feedback_rate_hz, "feedback_locked": stats.feedback_locked, "feedback_stale": stats.feedback_stale, "debug": format!("{stats:#?}")}, "bit_perfect_blocker": blocker.map(|b| b.code()), "feedback": format!("{feedback:#?}"), "dac_feedback_trace": format!("{:?}", dac.feedback_trace()), "events": events.lock().map(|v| v.clone()).unwrap_or_default(), "drained": stream.is_drained(), "counter_units": "PCM and DoP: wire frames; native DSD: one byte per channel", "host_enqueue_is_delivery": false, "usb_transport_only": true, "dop_decoder_lock": "not_observed"});
        if result.error.is_none()
            && stats.bit_perfect
            && stats.payload_verified
            && stats.clock_verified
            && stats.lost_frames == 0
            && stats.underruns == 0
            && stats.short_packets == 0
            && stats.zero_packets == 0
            && stats.urb_timeouts == 0
            && stats.played_frames == stats.frames_written
        {
            result.status = "passed_usb".into();
        } else if result.error.is_none() {
            result.status = "unverified".into();
            result.error_stage = Some("evidence".into());
            result.error_code = Some("unverified".into());
            result.error = Some(unverified_reason(stats.feedback_stale, blocker));
        }
        let close = stream.close();
        mark_stream_closed();
        result.evidence["since_previous_close_ms"] = json!(since_close);
        match close {
            Ok(()) => result.close_outcome = json!({"status": "closed"}),
            Err(e) => {
                result.close_outcome =
                    json!({"status": "failed", "code": e.code(), "message": e.to_string()});
                if result.termination_reason.is_none() {
                    result.status = "failed".into();
                }
                if is_device_lost(&e) {
                    mark_stop(&mut result, "device_lost", "close");
                }
            }
        }
        result.evidence["cleanup"] = result.close_outcome["status"].clone();
        if let Some(usb) = iso_submit_evidence(dac, timing_origin) {
            result.evidence["iso_submit_evidence"] = usb;
        }

        if event_lost.load(Ordering::Acquire) || device_lost.load(Ordering::Acquire) {
            mark_stop(&mut result, "device_lost", "stream");
        }
        result.evidence["dac_feedback_trace"] = dac.feedback_trace().map(|trace| json!({
            "format": format_json(&trace.format), "dropped_entries": trace.dropped_entries,
            "failure": trace.failure, "explicit": format!("{:?}", trace.explicit),
            "entries": trace.entries.iter().map(|entry| json!({"elapsed_us": entry.elapsed_us, "event": format!("{:?}", entry.event)})).collect::<Vec<_>>()
        })).unwrap_or(Value::Null);

        result
    }
}
/// Whether a leg failed in a way that may have wedged the device. An
/// admission check whose negotiation the DAC stopped answering comes back
/// `inconclusive` (`admission_error`), so that counts too; a typed refusal
/// (`unsupported`) or a stop (`device_lost`, `cancelled`) does not.
fn leg_failure(result: &LegResult) -> Option<Failure> {
    (matches!(
        result.status.as_str(),
        "failed" | "unverified" | "inconclusive"
    ) && result.termination_reason.is_none())
    .then(|| Failure {
        close_failed: result.close_outcome["status"] == "failed",
        error: result.error.clone().unwrap_or_default(),
    })
}

/// A case's error for a recovery record: its error, or else what its close
/// reported, never the JSON text `null`.
fn error_text(error: &Value, close: &Value) -> String {
    match (error, close) {
        (Value::String(text), _) => text.clone(),
        (Value::Null, Value::String(text)) => text.clone(),
        (Value::Null, Value::Null) => String::new(),
        (Value::Null, other) => other.to_string(),
        (other, _) => other.to_string(),
    }
}
fn iso_submit_evidence(dac: &Dac, leg_origin: Instant) -> Option<Value> {
    let trace = dac.feedback_trace()?;
    // The retained trace can still be from the previous leg if open failed.
    if trace.started_at < leg_origin
        || (trace.iso_submit_incidents.is_empty() && trace.iso_submit_dropped == 0)
    {
        return None;
    }
    Some(json!({
        "clock": "monotonic microseconds from this stream start",
        "stream_start_offset_us": trace.started_at.duration_since(leg_origin).as_micros(),
        "attempts": trace.iso_submit_incidents,
        "dropped": trace.iso_submit_dropped,
    }))
}

fn host_timing_incidents(fallbacks: &[Value]) -> Vec<Value> {
    fallbacks
        .iter()
        .filter_map(|fallback| {
            let (kind, timing) = ["host_timing_loss", "host_timing_stall"]
                .into_iter()
                .find_map(|kind| fallback.get(kind).map(|timing| (kind, timing)))?;
            Some(json!({
                "source_request": fallback.get("source_request"),
                "target_request": fallback.get("target_request"),
                (kind): timing,
            }))
        })
        .collect()
}

fn fallback_verified(fallback: &Value) -> bool {
    fallback.get("status").and_then(Value::as_str) == Some("passed_usb")
        && fallback
            .pointer("/selection_verification/passed")
            .and_then(Value::as_bool)
            == Some(true)
        && fallback
            .pointer("/conversion_verification/passed")
            .and_then(Value::as_bool)
            == Some(true)
        && fallback
            .get("target_wire_integrity")
            .and_then(Value::as_str)
            == Some("verified")
}

/// Exact refusals remain independently recorded; overall success additionally
/// requires every requested fallback to be present and independently verified.
fn required_fallbacks_verified(report: &Report) -> bool {
    let losses = report
        .fallback_results
        .iter()
        .filter(|fallback| fallback.get("host_timing_loss").is_some())
        .count();
    if losses > host_timing::MAX_ACCEPTED_INCIDENTS
        || !report.fallback_results.iter().all(fallback_verified)
    {
        return false;
    }
    let required = report
        .legs
        .iter()
        .filter(|leg| {
            leg.status == "unsupported" && leg.error_stage.as_deref() == Some("negotiate")
        })
        .chain(
            report
                .admission_results
                .iter()
                .filter(|leg| leg.admission.as_deref() == Some("expected_rejected")),
        );
    required.into_iter().all(|leg| {
        report.fallback_results.iter().any(|fallback| {
            fallback.get("source_request").and_then(Value::as_str) == Some(leg.request.as_str())
                && fallback_verified(fallback)
        })
    })
}
fn fallback_summary(value: &Value) -> Value {
    json!({"trigger": value.get("trigger"), "source_request": value.get("source_request"), "target_request": value.get("target_request"), "wire_format": value.get("wire_format"), "status": value.get("status"), "termination_reason": value.get("termination_reason"), "conversion": value.get("conversion"), "source_generation": value.get("source_generation"), "conversion_verification": value.get("conversion_verification"), "selection_verification": value.get("selection_verification"), "source_fidelity": value.get("source_fidelity"), "target_wire_integrity": value.get("target_wire_integrity"), "clock_feedback": value.get("clock_feedback"), "host_timing_loss": value.get("host_timing_loss"), "host_timing_stall": value.get("host_timing_stall"), "iso_submit_evidence": value.get("iso_submit_evidence"), "error": value.get("error"), "reason": value.get("reason")})
}
fn leg_summary(leg: &LegResult, advertised_identity: (u8, u8, u8, u8)) -> Value {
    let stats = &leg.evidence["stats"];
    let trace = &leg.evidence["dac_feedback_trace"];
    json!({
        "request": leg.request,
        "advertised_identity": {"interface_number": advertised_identity.0, "alt_setting": advertised_identity.1, "subslot_bytes": advertised_identity.2, "valid_bits": advertised_identity.3},
        "format": leg.evidence.get("format"),
        "status": leg.status,
        "admission": leg.admission,
        "termination_reason": leg.termination_reason,
        "error": leg.error,
        "error_stage": leg.error_stage,
        "error_code": leg.error_code,
        "close_outcome": leg.close_outcome,
        "iso_submit_evidence": leg.evidence.get("iso_submit_evidence"),
        "payload_bytes": leg.payload_bytes,
        "payload_sha256": leg.payload_sha256,
        "stats": {
            "bit_perfect": stats.get("bit_perfect"),
            "payload_verified": stats.get("payload_verified"),
            "clock_verified": stats.get("clock_verified"),
            "underruns": stats.get("underruns"),
            "lost_frames": stats.get("lost_frames"),
            "short_packets": stats.get("short_packets"),
            "zero_packets": stats.get("zero_packets"),
            "urb_timeouts": stats.get("urb_timeouts"),
            "frames_written": stats.get("frames_written"),
            "played_frames": stats.get("played_frames"),
            "completed_transfers": stats.get("completed_transfers"),
            "feedback_reports": stats.get("feedback_reports"),
            "feedback_rate_hz": stats.get("feedback_rate_hz"),
            "feedback_locked": stats.get("feedback_locked"),
        },
        "feedback_trace": {
            "entry_count": trace.get("entries").and_then(Value::as_array).map(Vec::len),
            "dropped_entries": trace.get("dropped_entries"),
            "failure": trace.get("failure"),
        }
    })
}
fn unattempted_plan(plan: &[Value], attempted: usize) -> Vec<Value> {
    plan.iter().skip(attempted).cloned().collect()
}
fn is_device_lost(error: &usbdac_core::Error) -> bool {
    matches!(
        error,
        usbdac_core::Error::DeviceLost
            | usbdac_core::Error::HostUsb {
                kind: usbdac_core::HostUsbFailureKind::DeviceLost,
                ..
            }
    )
}
fn stop_reason(cancel: &AtomicBool, device_lost: &AtomicBool) -> Option<&'static str> {
    if device_lost.load(Ordering::Acquire) {
        Some("device_lost")
    } else if cancel.load(Ordering::Acquire) {
        Some("cancelled")
    } else {
        None
    }
}
fn mark_stop(result: &mut LegResult, reason: &str, stage: &str) {
    result.status = reason.into();
    result.termination_reason = Some(reason.into());
    result.error_stage = Some(stage.into());
    result.error_code = Some(reason.into());
    result.error = Some(
        if reason == "device_lost" {
            "Selected device was lost"
        } else {
            "cancelled"
        }
        .into(),
    );
}
/// Why an exact leg that played without an error is not verified, naming the
/// driver's bit-perfect blocker and calling out lost feedback, which plays on
/// at the last valid rate since explicit feedback loss stopped ending streams.
fn unverified_reason(
    feedback_stale: bool,
    blocker: Option<usbdac_core::BitPerfectBlocker>,
) -> String {
    let base = "Strict lossless, payload, clock or bit-perfect evidence was not established";
    let mut reason = match blocker {
        Some(b) => format!("{base} (driver: {})", b.code()),
        None => base.to_string(),
    };
    if feedback_stale {
        reason.push_str(
            "; clock feedback was lost during the leg and the stream kept playing at the last valid rate",
        );
    }
    reason
}

fn format_json(f: &StreamFormat) -> Value {
    json!({"encoding": format!("{:?}", f.encoding), "sample_rate": f.sample_rate, "counter_rate_hz": f.counter_rate_hz(), "channels": f.channels, "valid_bits": f.valid_bits, "subslot_bytes": f.subslot_bytes, "interface_number": f.interface_number, "alt_setting": f.alt_setting, "endpoint_address": f.endpoint_address, "service_interval_us": f.service_interval_us, "explicit_feedback": f.explicit_feedback, "pacing": format!("{:?}", f.pacing), "clock": f.clock.as_ref().map(|clock| json!({"control_interface":clock.control_interface, "source_id":clock.source_id, "resolution":clock.resolution.code(), "path":clock.path.iter().map(|hop| json!({"id":hop.id, "kind":hop.kind.code(), "detail":format!("{:?}",hop.kind)})).collect::<Vec<_>>() }))})
}

fn unix_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}
#[derive(Clone)]
struct Plan {
    request: StreamRequest,
    alt: String,
    identity: (u8, u8, u8, u8),
    probe: bool,
}
fn native_dsd_rate(wire_rate: u32, word_bytes: u8) -> Option<u32> {
    if word_bytes == 0 {
        return None;
    }
    wire_rate
        .checked_mul(u32::from(word_bytes) * 8)
        .filter(|rate| *rate >= 2_822_400 && rate & 31 == 0)
}
fn mode(encoding: &Encoding) -> &'static str {
    match encoding {
        Encoding::DoP => "dop",
        Encoding::DsdNative { .. } => "native_dsd",
        _ => "pcm",
    }
}
fn request_rate(request: &StreamRequest) -> u32 {
    match request.encoding {
        Encoding::DsdNative { bit_rate } => bit_rate,
        Encoding::DoP => request.sample_rate.saturating_mul(16),
        _ => request.sample_rate,
    }
}
fn mode_coverage(plans: &[Plan], legs: &[LegResult]) -> Value {
    let mut result = serde_json::Map::new();
    for name in ["pcm", "dop", "native_dsd"] {
        let matching: Vec<_> = plans
            .iter()
            .enumerate()
            .filter(|(_, p)| mode(&p.request.encoding) == name)
            .collect();
        let planned = matching.len();
        let attempted = matching
            .iter()
            .filter(|(index, _)| *index < legs.len())
            .count();
        let exercised = matching
            .iter()
            .filter(|(index, _)| {
                legs.get(*index)
                    .is_some_and(|leg| leg.close_outcome["status"] != "not_opened")
            })
            .count();
        let passed = matching
            .iter()
            .filter(|(index, _)| {
                legs.get(*index)
                    .is_some_and(|leg| leg.status == "passed_usb")
            })
            .count();
        let rates: std::collections::BTreeSet<_> = matching
            .iter()
            .map(|(_, p)| request_rate(&p.request))
            .collect();
        let state = if planned == 0 {
            "no_admitted_cases"
        } else if exercised == 0 {
            "not_exercised"
        } else if exercised < planned {
            "partially_exercised"
        } else {
            "exercised"
        };
        let mut entry = json!({"planned": planned, "attempted": attempted, "exercised": exercised, "passed": passed, "status": state, "rates_hz": rates, "rate_unit": if name == "pcm" { "pcm_samples_per_second" } else { "dsd_bits_per_second" }});
        if name == "dop" {
            entry["decoder"] = json!("not_observed");
        }
        result.insert(name.into(), entry);
    }
    Value::Object(result)
}
fn matrix(caps: &Capabilities) -> Vec<Plan> {
    let mut plans = Vec::new();
    for alt in &caps.alt_settings {
        let mut rates = alt.sample_rates.clone();
        for r in &alt.rate_ranges {
            rates.push(r.min_hz);
            rates.push(r.max_hz);
        }
        if alt.format == AltFormat::Dsd && rates.is_empty() && alt.subslot_bytes > 0 {
            for bit_rate in [2_822_400u32, 5_644_800, 11_289_600, 22_579_200] {
                let bits = u32::from(alt.subslot_bytes) * 8;
                if bit_rate % bits == 0 {
                    rates.push(bit_rate / bits);
                }
            }
        }
        let standards: Vec<u32> = if alt.format == AltFormat::Dsd {
            DSD_RATES
                .iter()
                .filter_map(|rate| {
                    let bits = u32::from(alt.subslot_bytes) * 8;
                    if bits > 0 && rate % bits == 0 {
                        Some(rate / bits)
                    } else {
                        None
                    }
                })
                .collect()
        } else {
            PCM_RATES.to_vec()
        };
        for rate in standards {
            if alt.rate_ranges.iter().any(|r| range_contains(r, rate)) {
                rates.push(rate);
            }
        }
        rates.sort_unstable();
        rates.dedup();
        for rate in rates {
            if rate == 0 || alt.channels == 0 {
                continue;
            }
            let req = match alt.format {
                AltFormat::Pcm if [16, 24, 32].contains(&alt.valid_bits) => {
                    Some(StreamRequest::pcm(rate, alt.channels, alt.valid_bits))
                }
                AltFormat::PcmU8 => Some(StreamRequest::pcm_u8(rate, alt.channels)),
                AltFormat::PcmFloat32 => Some(StreamRequest::pcm_float32(rate, alt.channels)),
                AltFormat::Dsd => native_dsd_rate(rate, alt.subslot_bytes)
                    .map(|r| StreamRequest::dsd_native(r, alt.channels)),
                _ => None,
            };
            let identity = (
                alt.interface_number,
                alt.alt_setting,
                alt.subslot_bytes,
                alt.valid_bits,
            );
            if let Some(request) = req {
                plans.push(Plan {
                    request,
                    alt: format!("{alt:?}"),
                    identity,
                    probe: false,
                });
            }
            if matches!(alt.format, AltFormat::Pcm | AltFormat::Dop)
                && [24, 32].contains(&alt.valid_bits)
                && DSD_RATES.iter().any(|dsd| *dsd / 16 == rate)
                && (u64::from(rate) * u64::from(alt.service_interval_us)).div_ceil(1_000_000)
                    * u64::from(alt.channels)
                    * u64::from(alt.subslot_bytes)
                    <= alt.max_packet_bytes as u64
            {
                if let Some(dsd) = rate.checked_mul(16) {
                    let mut request = StreamRequest::dop(dsd, alt.channels);
                    request.bit_depth = alt.valid_bits;
                    plans.push(Plan {
                        request,
                        alt: format!("{alt:?}"),
                        identity,
                        probe: false,
                    });
                }
            }
        }
    }
    plans
}
const PCM_RATES: &[u32] = &[
    8_000, 11_025, 12_000, 16_000, 22_050, 24_000, 32_000, 44_100, 48_000, 88_200, 96_000, 176_400,
    192_000, 352_800, 384_000, 705_600, 768_000, 1_411_200, 1_536_000,
];
const DSD_RATES: &[u32] = &[
    2_822_400, 3_072_000, 5_644_800, 6_144_000, 11_289_600, 12_288_000, 22_579_200, 24_576_000,
];
fn range_contains(r: &usbdac_core::RateRange, rate: u32) -> bool {
    rate >= r.min_hz
        && rate <= r.max_hz
        && (r.step_hz == 0 || (rate - r.min_hz).checked_rem(r.step_hz) == Some(0))
}
fn admission_error(error: &usbdac_core::Error) -> &'static str {
    if matches!(error, usbdac_core::Error::Unsupported { .. }) {
        "expected_rejected"
    } else {
        "inconclusive"
    }
}
fn exact_format(request: &StreamRequest, format: &StreamFormat) -> bool {
    request.encoding == format.encoding
        && request.channels == format.channels
        && (matches!(request.encoding, Encoding::DsdNative { .. })
            || (request.sample_rate == format.sample_rate
                && request.bit_depth == format.valid_bits))
}
fn admission_matrix(caps: &Capabilities, advertised: &[Plan]) -> Vec<Plan> {
    let mut channels = caps.channel_counts.clone();
    channels.extend(caps.alt_settings.iter().map(|alt| alt.channels));
    channels.extend([1, 2]);
    channels.retain(|c| (1..=32).contains(c));
    channels.sort_unstable();
    channels.dedup();
    admission_requests(&channels, advertised)
}
fn admission_requests(channels: &[u16], advertised: &[Plan]) -> Vec<Plan> {
    let mut requests = Vec::new();
    for &channel in channels {
        for &rate in PCM_RATES {
            for depth in [16, 24, 32] {
                requests.push(StreamRequest::pcm(rate, channel, depth));
            }
            requests.push(StreamRequest::pcm_u8(rate, channel));
            requests.push(StreamRequest::pcm_float32(rate, channel));
        }
        for &rate in DSD_RATES {
            requests.push(StreamRequest::dsd_native(rate, channel));
            for depth in [24, 32] {
                let mut request = StreamRequest::dop(rate, channel);
                request.bit_depth = depth;
                requests.push(request);
            }
        }
    }
    requests
        .into_iter()
        .filter(|request| !advertised.iter().any(|plan| plan.request == *request))
        .map(|request| Plan {
            request,
            alt: "standard admission probe (not represented in advertised plan)".into(),
            identity: (0, 0, 0, 0),
            probe: true,
        })
        .collect()
}
struct Signal {
    encoding: Encoding,
    sample_rate: u32,
    channels: u16,
    subslot_bytes: u8,
    valid_bits: u8,
    frame: u64,
    integrator: Vec<f64>,
    phase: Vec<(f64, f64)>,
    step: f64,
    sin_step: f64,
    cos_step: f64,
}
impl Signal {
    fn new(format: &StreamFormat) -> Self {
        Self::from_spec(
            format.encoding,
            format.sample_rate,
            format.channels,
            format.subslot_bytes,
            format.valid_bits,
        )
    }
    fn from_spec(
        encoding: Encoding,
        sample_rate: u32,
        channels: u16,
        subslot_bytes: u8,
        valid_bits: u8,
    ) -> Self {
        let rate = match encoding {
            Encoding::DsdNative { bit_rate } => bit_rate,
            Encoding::DoP => sample_rate * 16,
            _ => sample_rate,
        };
        let step = std::f64::consts::TAU * TONE_HZ / rate as f64;
        let (sin_step, cos_step) = step.sin_cos();
        Self {
            step,
            sin_step,
            cos_step,
            encoding,
            sample_rate,
            channels,
            subslot_bytes,
            valid_bits,
            frame: 0,
            integrator: vec![0.0; channels as usize],
            phase: vec![(0.0, 1.0); channels as usize],
        }
    }
    fn bit(&mut self, channel: usize, tick: u64, _rate: u32) -> bool {
        let polarity = if channel & 1 == 0 { 1.0 } else { -1.0 };
        // Rebase periodically to avoid accumulated floating-point phase drift.
        if tick & 8191 == 0 {
            self.phase[channel] = (self.step * tick as f64).sin_cos();
        }
        let (sin, cos) = self.phase[channel];
        self.phase[channel] = (
            sin * self.cos_step + cos * self.sin_step,
            cos * self.cos_step - sin * self.sin_step,
        );
        let x = AMPLITUDE * polarity * sin;
        modulate(&mut self.integrator[channel], x)
    }
    fn dsd_byte(&mut self, channel: usize, start: u64, rate: u32) -> u8 {
        let mut b = 0;
        for i in 0..8 {
            b = (b << 1) | u8::from(self.bit(channel, start + i, rate));
        }
        b
    }
    fn frames(&mut self, frames: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(
            frames * usize::from(self.subslot_bytes) * usize::from(self.channels),
        );
        let channels = self.channels as usize;
        let sub = self.subslot_bytes as usize;
        for _ in 0..frames {
            match self.encoding {
                Encoding::DsdNative { bit_rate } => {
                    for byte in 0..sub {
                        for ch in 0..channels {
                            out.push(self.dsd_byte(
                                ch,
                                (self.frame * sub as u64 + byte as u64) * 8,
                                bit_rate,
                            ));
                        }
                    }
                }
                Encoding::DoP => {
                    for ch in 0..channels {
                        let hi = self.dsd_byte(ch, self.frame * 16, self.sample_rate * 16);
                        let lo = self.dsd_byte(ch, self.frame * 16 + 8, self.sample_rate * 16);
                        if sub == 4 {
                            out.push(0);
                        }
                        out.extend_from_slice(&[lo, hi, 0]);
                    }
                }
                enc => {
                    for ch in 0..channels {
                        let polarity = if ch % 2 == 0 { 1.0 } else { -1.0 };
                        let x = AMPLITUDE
                            * polarity
                            * (std::f64::consts::TAU * TONE_HZ * self.frame as f64
                                / self.sample_rate as f64)
                                .sin();
                        match enc {
                            Encoding::PcmU8 => {
                                out.push((128.0 + x * 127.0).round().clamp(0.0, 255.0) as u8)
                            }
                            Encoding::PcmFloat32 => {
                                out.extend_from_slice(&(x as f32).to_le_bytes())
                            }
                            _ => {
                                let bits = self.valid_bits;
                                let value = (x * ((1u64 << (bits - 1)) - 1) as f64).round() as i64;
                                let shifted = value << (sub * 8 - bits as usize);
                                out.extend_from_slice(&shifted.to_le_bytes()[..sub]);
                            }
                        }
                    }
                }
            }
            self.frame += 1;
        }
        out
    }
}

fn modulate(integrator: &mut f64, input: f64) -> bool {
    let bit = *integrator >= 0.0;
    *integrator += input - if bit { 1.0 } else { -1.0 };
    bit
}

#[cfg(test)]
mod tests {
    #[test]
    fn inconclusive_admissions_get_the_device_health_check() {
        use serde_json::json;
        let leg = |status: &str, termination: Option<&str>, close: &str| super::LegResult {
            request: String::new(),
            advertised_alt: String::new(),
            negotiated: None,
            status: status.into(),
            admission: None,
            error: Some("error".into()),
            termination_reason: termination.map(str::to_owned),
            error_stage: None,
            error_code: None,
            close_outcome: json!({"status": close}),
            payload_sha256: None,
            payload_bytes: 0,
            evidence: json!({}),
        };
        for status in ["failed", "unverified", "inconclusive"] {
            assert!(
                super::leg_failure(&leg(status, None, "closed")).is_some(),
                "{status}"
            );
        }
        for status in ["passed_usb", "unsupported"] {
            assert!(
                super::leg_failure(&leg(status, None, "closed")).is_none(),
                "{status}"
            );
        }
        assert!(super::leg_failure(&leg("device_lost", Some("device_lost"), "closed")).is_none());
        assert!(
            super::leg_failure(&leg("failed", None, "failed"))
                .unwrap()
                .close_failed
        );
    }

    #[test]
    fn recovery_errors_are_text_never_json_null() {
        use serde_json::json;
        let close = json!("Err(Transfer(\"USB output is still retiring cancelled transfers\"))");
        assert_eq!(
            super::error_text(&json!(null), &close),
            close.as_str().unwrap()
        );
        assert_eq!(super::error_text(&json!("boom"), &close), "boom");
        assert_eq!(
            super::error_text(&json!({"code": "x"}), &close),
            r#"{"code":"x"}"#
        );
        assert_eq!(super::error_text(&json!(null), &json!(null)), "");
    }

    #[test]
    fn an_unverified_leg_names_the_blocker_and_lost_feedback() {
        use usbdac_core::BitPerfectBlocker;
        let lost = super::unverified_reason(true, Some(BitPerfectBlocker::FeedbackUnlocked));
        assert!(lost.contains("(driver: feedback_unlocked)"), "{lost}");
        assert!(lost.contains("clock feedback was lost"), "{lost}");
        let other = super::unverified_reason(false, Some(BitPerfectBlocker::LostFrames));
        assert!(other.contains("(driver: lost_frames)"), "{other}");
        assert!(!other.contains("feedback"), "{other}");
        assert!(!super::unverified_reason(false, None).contains("driver:"));
    }

    use super::*;
    #[test]
    fn delta_sigma_known_zero_vector_is_msb_first() {
        let mut state = 0.0;
        let mut byte = 0u8;
        for _ in 0..8 {
            byte = (byte << 1) | u8::from(modulate(&mut state, 0.0));
        }
        assert_eq!(byte, 0xaa);
    }
    #[test]
    fn independent_correlator_recovers_frequency_and_polarity() {
        let rate = 2_822_400.0;
        let n = 282_240;
        let mut states = [0.0, 0.0];
        let mut sums = [0.0, 0.0];
        for i in 0..n {
            let reference = (std::f64::consts::TAU * TONE_HZ * i as f64 / rate).sin();
            for ch in 0..2 {
                let input = AMPLITUDE * reference * if ch == 0 { 1.0 } else { -1.0 };
                let decoded = if modulate(&mut states[ch], input) {
                    1.0
                } else {
                    -1.0
                };
                sums[ch] += decoded * reference;
            }
        }
        let amplitudes = sums.map(|sum| 2.0 * sum / n as f64);
        assert!((amplitudes[0] - AMPLITUDE).abs() < 0.001, "{amplitudes:?}");
        assert!((amplitudes[1] + AMPLITUDE).abs() < 0.001, "{amplitudes:?}");
    }
    fn signal(encoding: Encoding, rate: u32, sub: u8, bits: u8) -> Signal {
        let bit_rate = match encoding {
            Encoding::DsdNative { bit_rate } => bit_rate,
            Encoding::DoP => rate * 16,
            _ => rate,
        };
        let step = std::f64::consts::TAU * TONE_HZ / bit_rate as f64;
        let (sin_step, cos_step) = step.sin_cos();
        Signal {
            encoding,
            sample_rate: rate,
            channels: 2,
            subslot_bytes: sub,
            valid_bits: bits,
            frame: 0,
            integrator: vec![0.0; 2],
            phase: vec![(0.0, 1.0); 2],
            step,
            sin_step,
            cos_step,
        }
    }
    #[test]
    fn generated_pcm_samples_decode_in_wire_order() {
        for (encoding, sub, bits) in [
            (Encoding::PcmU8, 1, 8),
            (Encoding::PcmFloat32, 4, 32),
            (Encoding::Pcm, 2, 16),
            (Encoding::Pcm, 3, 24),
            (Encoding::Pcm, 4, 24),
            (Encoding::Pcm, 4, 32),
        ] {
            let bytes = signal(encoding, 48000, sub, bits).frames(100);
            assert_eq!(bytes.len(), 100 * 2 * sub as usize);
            for frame in 0..100 {
                for channel in 0..2 {
                    let start = (frame * 2 + channel) * sub as usize;
                    let b = &bytes[start..start + sub as usize];
                    let actual = match encoding {
                        Encoding::PcmU8 => (f64::from(b[0]) - 128.0) / 127.0,
                        Encoding::PcmFloat32 => f32::from_le_bytes(b.try_into().unwrap()) as f64,
                        _ => {
                            let mut a = [if b[sub as usize - 1] & 128 != 0 {
                                255
                            } else {
                                0
                            }; 8];
                            a[..sub as usize].copy_from_slice(b);
                            (i64::from_le_bytes(a) >> (sub * 8 - bits)) as f64
                                / ((1u64 << (bits - 1)) - 1) as f64
                        }
                    };
                    let expected = AMPLITUDE
                        * if channel == 0 { 1.0 } else { -1.0 }
                        * (std::f64::consts::TAU * TONE_HZ * frame as f64 / 48000.0).sin();
                    assert!((actual - expected).abs() < if bits == 8 { 0.0041 } else { 0.00004 });
                    if sub == 4 && bits == 24 {
                        assert_eq!(b[0], 0);
                    }
                }
            }
        }
    }
    #[test]
    fn generated_dsd_and_dop_decode_chronological_bits_per_channel() {
        for (encoding, rate, sub) in [
            (Encoding::DsdNative { bit_rate: 2822400 }, 176400, 2),
            (Encoding::DoP, 176400, 3),
            (Encoding::DoP, 176400, 4),
        ] {
            let bytes = signal(encoding, rate, sub, if sub == 4 { 32 } else { 24 }).frames(64);
            let mut states = [0.0, 0.0];
            for frame in 0..64 {
                for ch in 0..2 {
                    let mut expected = [0u8; 2];
                    for bit in 0..16 {
                        let tick = frame * 16 + bit;
                        let x = AMPLITUDE
                            * if ch == 0 { 1.0 } else { -1.0 }
                            * (std::f64::consts::TAU * TONE_HZ * tick as f64 / 2822400.0).sin();
                        expected[bit / 8] =
                            (expected[bit / 8] << 1) | u8::from(modulate(&mut states[ch], x));
                    }
                    match encoding {
                        Encoding::DsdNative { .. } => {
                            assert_eq!(bytes[frame * 4 + ch], expected[0]);
                            assert_eq!(bytes[frame * 4 + 2 + ch], expected[1]);
                        }
                        _ => {
                            let off = (frame * 2 + ch) * sub as usize;
                            let pad = usize::from(sub == 4);
                            if pad == 1 {
                                assert_eq!(bytes[off], 0);
                            }
                            assert_eq!(
                                &bytes[off + pad..off + pad + 3],
                                &[expected[1], expected[0], 0]
                            );
                        }
                    }
                }
            }
        }
    }
    #[test]
    fn native_word_rates_filter_invalid_values_and_include_dsd256() {
        assert_eq!(native_dsd_rate(44_100, 4), None);
        assert_eq!(native_dsd_rate(352_801, 1), None);
        assert_eq!(native_dsd_rate(88_200, 4), Some(2_822_400));
        assert_eq!(native_dsd_rate(705_600, 4), Some(22_579_200));
        assert_eq!(native_dsd_rate(u32::MAX, 4), None);
        assert_eq!(native_dsd_rate(88_200, 0), None);
    }
    #[test]
    fn required_fallback_requires_selection_conversion_and_usb_proof() {
        let rejected = LegResult {
            request: "source".into(),
            advertised_alt: String::new(),
            negotiated: None,
            status: "expected_rejected".into(),
            admission: Some("expected_rejected".into()),
            error: None,
            termination_reason: None,
            error_stage: Some("negotiate".into()),
            error_code: Some("unsupported".into()),
            close_outcome: json!({"status":"not_opened"}),
            payload_sha256: None,
            payload_bytes: 0,
            evidence: json!({}),
        };
        let mut report = Report {
            schema_version: 1,
            started_unix_ms: 0,
            coverage: String::new(),
            signal: Value::Null,
            capabilities: Value::Null,
            mode_coverage: Value::Null,
            status: "running".into(),
            plan: vec![],
            unattempted_plan: vec![],
            admission_plan: vec![],
            unattempted_admission_plan: vec![],
            admission_results: vec![rejected],
            fallback_results: vec![],
            termination_reason: None,
            legs: vec![],
            host_timing_incidents: vec![],
            profile_results: vec![],
            failure_probes: vec![],
            recoveries: vec![],
            cancelled: false,
            error: None,
        };
        assert!(!required_fallbacks_verified(&report));
        report
            .fallback_results
            .push(json!({"source_request":"source", "status":"no_fallback"}));
        assert!(!required_fallbacks_verified(&report));
        report.fallback_results[0] = json!({"source_request":"source", "status":"passed_usb", "selection_verification":{"passed":true}, "conversion_verification":{"passed":true}, "target_wire_integrity":"verified"});
        assert!(required_fallbacks_verified(&report));
        report.fallback_results[0]["selection_verification"]["passed"] = json!(false);
        assert!(!required_fallbacks_verified(&report));
        report.fallback_results[0]["selection_verification"]["passed"] = json!(true);
        report.fallback_results[0]["conversion_verification"]["passed"] = json!(false);
        assert!(!required_fallbacks_verified(&report));
        report.fallback_results[0]["conversion_verification"]["passed"] = json!(true);
        report.fallback_results[0]["target_wire_integrity"] = json!("unverified");
        assert!(!required_fallbacks_verified(&report));
        let timing = host_timing::LossCounters {
            adaptive_queue_us: 16_000,
            max_event_pump_elapsed_us: 45_000,
            max_worker_loop_gap_us: 22_000,
            ..Default::default()
        };
        host_timing::annotate_passing_stall(&mut report.fallback_results[0], &timing);
        assert!(host_timing_incidents(&report.fallback_results).is_empty());
        assert!(!required_fallbacks_verified(&report));

        report.fallback_results[0]["target_wire_integrity"] = json!("verified");
        let mut annotated = report.fallback_results[0].clone();
        annotated["source_request"] = json!("annotated source");
        host_timing::annotate_passing_stall(&mut annotated, &timing);
        assert_eq!(
            annotated["host_timing_stall"]["max_event_pump_elapsed_us"],
            45_000
        );
        report.fallback_results.push(annotated.clone());
        assert!(required_fallbacks_verified(&report));
        assert_eq!(host_timing_incidents(&report.fallback_results).len(), 1);
        annotated["status"] = json!("failed");
        annotated
            .as_object_mut()
            .unwrap()
            .remove("host_timing_stall");
        host_timing::annotate_passing_stall(&mut annotated, &timing);
        assert!(annotated.get("host_timing_stall").is_none());
        assert_eq!(annotated["status"], "failed");

        // One lone host-timing loss passes even with the annotation; a second fails.
        report.fallback_results[0]["host_timing_loss"] = json!({"lost_frames": 353});
        assert!(required_fallbacks_verified(&report));
        assert_eq!(host_timing_incidents(&report.fallback_results).len(), 2);
        let mut second = report.fallback_results[0].clone();
        second["source_request"] = json!("second");
        report.fallback_results.push(second);
        assert!(!required_fallbacks_verified(&report));
    }
    #[test]
    fn native_usb_error_survives_ordinary_debug_truncation() {
        let dir = std::env::temp_dir().join(format!(
            "usbdac-native-debug-{}-{}",
            std::process::id(),
            unix_ms()
        ));
        let capture = Capture::new(&dir).unwrap();
        capture.record("rust_log", json!({"message":"x".repeat(65536)}));
        capture.flush_debug().unwrap();
        capture.record("rust_log", json!({
            "target":"usbdac_core::transport::libusb",
            "level":"WARN",
            "message":"libusb: error [submit_iso_transfer] isochronous transfer failed (dir: Out): unknown error (0xe000404f)",
        }));
        capture.record(
            "rust_log",
            json!({
                "target":"usbdac_core::transport::iso_submit",
                "level":"WARN",
                "message":"OUT submit attempt=1 code=Some(-99) interface=1 alt=2 endpoint=0x01",
            }),
        );
        let path = dir.join("diagnostics.zip");
        capture.export_zip(&path).unwrap();
        let mut archive = zip::ZipArchive::new(File::open(path).unwrap()).unwrap();
        let mut debug = String::new();
        archive
            .by_name("debug.jsonl")
            .unwrap()
            .read_to_string(&mut debug)
            .unwrap();
        assert!(debug.contains("debug_truncated"));
        assert!(debug.contains("0xe000404f"));
        assert!(debug.contains("endpoint=0x01"));
        drop(archive);
        drop(capture);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn mode_coverage_reports_admission_and_decoder_boundary() {
        let plans = vec![Plan {
            request: StreamRequest::dsd_native(22_579_200, 2),
            alt: String::new(),
            identity: (2, 4, 4, 1),
            probe: false,
        }];
        let value = mode_coverage(&plans, &[]);
        assert_eq!(value["pcm"]["status"], "no_admitted_cases");
        assert_eq!(value["dop"]["decoder"], "not_observed");
        assert_eq!(value["native_dsd"]["status"], "not_exercised");
        assert_eq!(value["native_dsd"]["rates_hz"][0], 22_579_200);
    }
    #[test]
    fn export_preserves_available_evidence_after_capture_failures() {
        let dir = std::env::temp_dir().join(format!(
            "usbdac-export-failure-{}-{}",
            std::process::id(),
            unix_ms()
        ));
        let capture = Capture::new(&dir).unwrap();
        capture.record("host_error", json!({"message": "device unavailable"}));
        capture.flush_debug().unwrap();
        fs::remove_file(dir.join("debug.jsonl")).unwrap();
        *capture.io_error.lock().unwrap() = Some("simulated debug flush failure".into());
        let path = dir.join("diagnostics.zip");
        capture.export_zip(&path).unwrap();
        let mut archive = zip::ZipArchive::new(File::open(path).unwrap()).unwrap();
        let mut timeline = String::new();
        std::io::Read::read_to_string(
            &mut archive.by_name("timeline.jsonl").unwrap(),
            &mut timeline,
        )
        .unwrap();
        assert!(timeline.contains("device unavailable"));
        let mut status = String::new();
        std::io::Read::read_to_string(
            &mut archive.by_name("capture-status.json").unwrap(),
            &mut status,
        )
        .unwrap();
        let status: Value = serde_json::from_str(&status).unwrap();
        assert_eq!(status["partial"], true);
        let warnings = status["warnings"].to_string();
        assert!(warnings.contains("simulated debug flush failure"));
        assert!(warnings.contains("debug.jsonl unavailable"));
        drop(archive);
        drop(capture);
        fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn standard_probes_deduplicate_and_classify_typed_results() {
        let advertised = vec![Plan {
            request: StreamRequest::pcm(44_100, 2, 16),
            alt: String::new(),
            identity: (1, 1, 2, 16),
            probe: false,
        }];
        let probes = admission_requests(&[1, 2], &advertised);
        assert!(!probes.iter().any(|p| p.request == advertised[0].request));
        assert!(probes
            .iter()
            .any(|p| p.request == StreamRequest::pcm_u8(48_000, 2)));
        for depth in [24, 32] {
            let mut request = StreamRequest::dop(24_576_000, 2);
            request.bit_depth = depth;
            assert!(probes.iter().any(|p| p.request == request));
        }
        assert_eq!(
            admission_error(&usbdac_core::Error::Unsupported {
                reason: String::new(),
                offered: vec![]
            }),
            "expected_rejected"
        );
        assert_eq!(
            admission_error(&usbdac_core::Error::InvalidArgument("x".into())),
            "inconclusive"
        );
    }
    #[test]
    fn continuous_and_stepped_ranges_admit_only_valid_standard_points() {
        let continuous = usbdac_core::RateRange {
            min_hz: 44_100,
            max_hz: 192_000,
            step_hz: 0,
        };
        assert!(range_contains(&continuous, 48_000));
        assert!(!range_contains(&continuous, 384_000));
        let stepped = usbdac_core::RateRange {
            min_hz: 48_000,
            max_hz: 192_000,
            step_hz: 48_000,
        };
        assert!(range_contains(&stepped, 96_000));
        assert!(!range_contains(&stepped, 88_200));
    }
    #[test]
    fn leg_timeline_summary_excludes_large_raw_trace() {
        let trace = vec![json!({"event": "feedback", "elapsed_us": 123}); 10_000];
        let leg = LegResult {
            request: "PCM 44100".into(),
            advertised_alt: "large descriptor".repeat(100),
            negotiated: None,
            status: "device_lost".into(),
            admission: None,
            error: Some("device lost".into()),
            termination_reason: Some("device_lost".into()),
            error_stage: Some("drain".into()),
            error_code: Some("device_lost".into()),
            close_outcome: json!({"status":"closed"}),
            payload_sha256: None,
            payload_bytes: 2048,
            evidence: json!({"format":{"sample_rate":44100,"interface_number":2,"alt_setting":1}, "stats":{"frames_written":512,"debug":"x".repeat(100_000)}, "dac_feedback_trace":{"entries":trace,"dropped_entries":4}}),
        };
        let summary = leg_summary(&leg, (2, 1, 3, 24));
        assert_eq!(summary["feedback_trace"]["entry_count"], 10_000);
        assert_eq!(summary["feedback_trace"]["dropped_entries"], 4);
        assert_eq!(summary["error_stage"], "drain");
        assert_eq!(summary["format"]["sample_rate"], 44100);
        assert!(serde_json::to_vec(&summary).unwrap().len() < 4096);
    }
    #[test]
    fn device_loss_is_terminal_and_takes_precedence_over_cancel() {
        let cancel = AtomicBool::new(false);
        let lost = AtomicBool::new(false);
        assert_eq!(stop_reason(&cancel, &lost), None);
        cancel.store(true, Ordering::Release);
        assert_eq!(stop_reason(&cancel, &lost), Some("cancelled"));
        lost.store(true, Ordering::Release);
        assert_eq!(stop_reason(&cancel, &lost), Some("device_lost"));
        assert!(is_device_lost(&usbdac_core::Error::DeviceLost));
        let mut leg = LegResult {
            request: "first".into(),
            advertised_alt: String::new(),
            negotiated: None,
            status: "failed".into(),
            admission: None,
            error: None,
            termination_reason: None,
            error_stage: None,
            error_code: None,
            close_outcome: json!({}),
            payload_sha256: None,
            payload_bytes: 0,
            evidence: json!({}),
        };
        mark_stop(&mut leg, "device_lost", "drain");
        assert_eq!(leg.termination_reason.as_deref(), Some("device_lost"));
        assert_eq!(leg.error_stage.as_deref(), Some("drain"));
        let plan = [json!({"rate_hz":44100}), json!({"rate_hz":96000})];
        let completed = [leg];
        let remaining = unattempted_plan(&plan, completed.len());
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0]["rate_hz"], 96000);
    }
    #[test]
    fn capture_exports_before_device() {
        let dir = std::env::temp_dir().join(format!(
            "usbdac-validator-test-{}-{}",
            std::process::id(),
            unix_ms()
        ));
        let capture = Capture::new(&dir).unwrap();
        capture.record("host_error", json!({"scope":"host", "message":"no device"}));
        let path = dir.join("diagnostics.zip");
        capture.export_zip(&path).unwrap();
        let mut archive = zip::ZipArchive::new(File::open(path).unwrap()).unwrap();
        assert!(archive.by_name("timeline.jsonl").is_ok());
        let mut status = String::new();
        archive
            .by_name("capture-status.json")
            .unwrap()
            .read_to_string(&mut status)
            .unwrap();
        let status: Value = serde_json::from_str(&status).unwrap();
        assert_eq!(status["partial"], false);
        assert_eq!(status["warnings"].as_array().unwrap().len(), 0);
        drop(archive);
        drop(capture);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn host_attachments_are_exported_under_a_safe_name() {
        let dir = std::env::temp_dir().join(format!(
            "usbdac-validator-attach-{}-{}",
            std::process::id(),
            unix_ms()
        ));
        let capture = Capture::new(&dir).unwrap();
        capture.add_attachment("macos usb/log.txt", b"kernel: USB reset\n");
        let path = dir.join("diagnostics.zip");
        capture.export_zip(&path).unwrap();
        let mut archive = zip::ZipArchive::new(File::open(path).unwrap()).unwrap();
        let mut text = String::new();
        archive
            .by_name("attachments/macos_usb_log.txt")
            .unwrap()
            .read_to_string(&mut text)
            .unwrap();
        assert_eq!(text, "kernel: USB reset\n");
        drop(archive);
        drop(capture);
        fs::remove_dir_all(dir).unwrap();
    }
}
