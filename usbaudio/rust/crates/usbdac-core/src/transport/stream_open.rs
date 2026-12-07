use super::*;
use crate::error::OrControl;

// A positive active-epoch contradiction survives an unusable retry read.
pub(super) fn active_rate_evidence(
    requested: u32,
    previous_mismatch: Option<u32>,
    read: Option<u32>,
    verified: bool,
) -> (Option<u32>, bool) {
    match read.filter(|rate| *rate > 0) {
        Some(rate) if rate != requested => (Some(rate), true),
        Some(rate) if previous_mismatch.is_none() || verified => (Some(rate), false),
        _ => (previous_mismatch, previous_mismatch.is_some()),
    }
}

// Called only after SET_INTERFACE. The fresh read starts a new evidence epoch;
// the caller must not supply the pre-alternate CUR as evidence.
fn post_alt_rate_evidence(
    requested: u32,
    retry_allowed: bool,
    read: impl FnOnce() -> Option<u32>,
    retry: impl FnOnce() -> (Option<u32>, bool),
) -> (Option<u32>, bool, bool) {
    let mut reported = read().filter(|rate| *rate > 0);
    let mut mismatch = reported.is_some_and(|rate| rate != requested);
    if mismatch && retry_allowed {
        let (retry_read, retry_verified) = retry();
        (reported, mismatch) =
            active_rate_evidence(requested, reported, retry_read, retry_verified);
    }
    let verified = !mismatch && reported == Some(requested);
    (reported, mismatch, verified)
}

pub(super) const SWAP_RATES_UNVERIFIED_REASON: &str =
    "SWAP_RATES device: the partner rate was set and the read-back is not rate proof; clock remains unverified";

pub(super) const PASS_THROUGH_UNVERIFIED_REASON: &str =
    "clock path passes a multiplier without ratio controls; the read-back is not rate proof and the clock remains unverified";

pub(super) const NO_EP_GENERAL_UNVERIFIED_REASON: &str =
    "UAC1 endpoint has no EP_GENERAL record, so no rate control and no proof of its rate; clock remains unverified";

pub(super) const INVALID_AFTER_SWITCH_REASON: &str =
    "clock reports Clock Validity FALSE after the alternate switch; clock remains unverified";

/// The UAC1 endpoint SAM_FREQ requests a playback open sends after the
/// alternate (UAC1 §5.2.3.2.3.1): a seam so the open's rate step runs against
/// a fake endpoint in tests.
pub(super) trait Uac1EndpointRateIo {
    fn set_rate(&mut self, rate: u32) -> Result<(), String>;
    fn get_rate(&mut self) -> Result<u32, String>;
}

struct UsbUac1EndpointRateIo<'a> {
    handle: &'a DeviceHandle<Context>,
    interface: u8,
    endpoint: u8,
}

impl Uac1EndpointRateIo for UsbUac1EndpointRateIo<'_> {
    fn set_rate(&mut self, rate: u32) -> Result<(), String> {
        set_uac1_sampling_frequency(self.handle, self.interface, self.endpoint, rate)
    }
    fn get_rate(&mut self) -> Result<u32, String> {
        get_uac1_sampling_frequency(self.handle, self.interface, self.endpoint)
    }
}

/// What the open's UAC1 rate step left: whether the SET was sent and
/// acknowledged, and the positive rate the endpoint read back, if any.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Uac1RateEvidence {
    pub(super) attempted: bool,
    pub(super) succeeded: bool,
    pub(super) reported: Option<u32>,
}

/// The open's UAC1 rate step for an endpoint with a rate control: one SET_CUR
/// after the alternate, then a GET_CUR even when the SET stalls (an exact
/// positive read-back also proves a read-only endpoint). A `GET_SAMPLE_RATE`
/// row sends no GET_CUR, as Linux never reads such a rate
/// (references/linux/sound/usb/clock.c:495-498). A lost device records the
/// clock evidence so far and returns `Error::DeviceLost`.
pub(super) fn program_uac1_playback_rate(
    io: &mut impl Uac1EndpointRateIo,
    rate: u32,
) -> Result<Uac1RateEvidence, Error> {
    let set_result = io.set_rate(rate);
    let succeeded = set_result.is_ok();
    if let Err(error) = set_result {
        if crate::error::is_device_gone(&error) {
            set_clock_verification(true, false, false, None);
            return Err(Error::DeviceLost);
        }
        dev_eprintln!("[clock-diag] UAC1 post-alt SET_CUR failed: {}", error);
    }
    if settings().has(crate::Quirk::SkipSampleRateReadback) {
        dev_eprintln!("[clock-diag] UAC1 post-alt GET_CUR omitted (GET_SAMPLE_RATE row)");
        return Ok(Uac1RateEvidence {
            attempted: true,
            succeeded,
            reported: None,
        });
    }
    let reported = match io.get_rate() {
        Ok(rate) => (rate > 0).then_some(rate),
        Err(error) => {
            if crate::error::is_device_gone(&error) {
                set_clock_verification(true, succeeded, false, None);
                return Err(Error::DeviceLost);
            }
            dev_eprintln!("[clock-diag] UAC1 post-alt GET_CUR unavailable: {}", error);
            None
        }
    };
    Ok(Uac1RateEvidence {
        attempted: true,
        succeeded,
        reported,
    })
}

/// Rate evidence after the post-switch Clock Validity read: a FALSE reading
/// withdraws verification and names why; anything else keeps it.
fn active_validity_evidence(
    validity: &ProgrammedClockValidity,
    verified: bool,
) -> (bool, Option<&'static str>) {
    if *validity == ProgrammedClockValidity::Invalid {
        (false, Some(INVALID_AFTER_SWITCH_REASON))
    } else {
        (verified, None)
    }
}

/// A stream's clock evidence after its alternate is active.
#[derive(Debug, Clone, Copy)]
pub(super) struct ClockEvidence {
    pub(super) is_uac1: bool,
    pub(super) clock_present: bool,
    pub(super) attempted: bool,
    pub(super) succeeded: bool,
    pub(super) verified: bool,
    pub(super) reported: Option<u32>,
    pub(super) requested: u32,
    pub(super) post_alt_mismatch: bool,
    pub(super) multiplied: bool,
    /// CLK-7: the clock path passes a multiplier with no ratio controls, so
    /// the source was programmed 1:1 and no read-back proves the wire rate.
    pub(super) pass_through: bool,
    pub(super) dsd: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ClockGate {
    Verified,
    /// Admitted in the unverified-clock tier: plays, never bit-perfect.
    Unverified,
    Refused,
}

/// The open's clock admission gate. Missing PCM evidence may use the explicit
/// unverified-rate tier; a positive mismatch, a failed SET, a multiplied clock
/// and DSD (native or DoP) still require exact live evidence.
pub(super) fn rate_gate(evidence: &ClockEvidence, validity_downgraded: bool) -> ClockGate {
    let e = evidence;
    if e.pass_through {
        return pass_through_gate(e);
    }
    if e.verified && !(e.clock_present && e.attempted && !e.succeeded) {
        return ClockGate::Verified;
    }
    // A clock withdrawn for Clock Validity FALSE is admitted by the host's
    // `require_verified_rate = false`, or by SkipClockValidation, which means
    // the device's clock validation is ignored (as it was before this check
    // refused anything); never under a RequireVerifiedRate quirk. DSD and
    // multiplied clocks are refused below either way, as the quirk's readback
    // skip never covered them.
    let unverified_tier = if validity_downgraded {
        !settings().has(crate::Quirk::RequireVerifiedRate)
            && (!settings().config.require_verified_rate || settings().skip_clock_validation())
    } else {
        settings().allow_unusable_clock_readback(
            e.is_uac1,
            e.attempted,
            e.succeeded,
            e.reported,
            e.multiplied,
            e.dsd,
        )
    };
    let known_mismatch = e
        .reported
        .is_some_and(|rate| rate > 0 && rate != e.requested);
    if known_mismatch
        || e.post_alt_mismatch
        || (e.attempted && !e.succeeded)
        || (!unverified_tier && (e.clock_present || settings().require_verified_rate()))
        || e.multiplied
        || e.dsd
    {
        ClockGate::Refused
    } else {
        ClockGate::Unverified
    }
}

/// CLK-7: a clock behind a Clock Multiplier with no ratio controls. Linux
/// passes the rate through (references/linux/sound/usb/clock.c:434-439) and
/// plays; the ratio is unknown (UAC2 §4.7.2.3 lets both controls be absent,
/// uac2_audio20.txt:2622-2626), so no read-back proves the wire rate and the
/// stream is never verified. Like any multiplied clock without exact
/// evidence it is refused under the default `require_verified_rate = true`;
/// the host's `require_verified_rate = false` admits it rate-unverified.
/// A failed SET, no evidence at all (neither an acknowledged SET nor a
/// read-back), a positive different source rate, DSD and
/// `Quirk::RequireVerifiedRate` refuse. Clock Validity FALSE refuses only
/// where the validity rule would (it is admitted by the same opt-out).
fn pass_through_gate(e: &ClockEvidence) -> ClockGate {
    let known_mismatch = e
        .reported
        .is_some_and(|rate| rate > 0 && rate != e.requested);
    let evidence = (e.attempted && e.succeeded) || e.reported.is_some_and(|rate| rate > 0);
    if !evidence
        || known_mismatch
        || e.post_alt_mismatch
        || (e.attempted && !e.succeeded)
        || e.dsd
        || settings().has(crate::Quirk::RequireVerifiedRate)
        || settings().config.require_verified_rate
    {
        ClockGate::Refused
    } else {
        ClockGate::Unverified
    }
}

/// Admission of the evidence together with the Clock Validity read after the
/// alternate switch; a FALSE reading withdraws verification and names why.
pub(super) fn clock_admission(
    evidence: ClockEvidence,
    post_switch_validity: Option<&ProgrammedClockValidity>,
) -> (ClockGate, Option<&'static str>) {
    let (verified, reason) = post_switch_validity.map_or((evidence.verified, None), |validity| {
        active_validity_evidence(validity, evidence.verified)
    });
    let gate = rate_gate(
        &ClockEvidence {
            verified,
            ..evidence
        },
        reason.is_some(),
    );
    (gate, reason)
}

/// One reading of a UAC 2.0 or UAC 3.0 Clock Source through
/// [`clock_admission`]. Linux programs both through one path:
/// `snd_usb_init_sample_rate` sends UAC3 (all but BADD) on to UAC2's
/// `set_sample_rate_v2v3` (references/linux/sound/usb/clock.c:698-720),
/// which only logs a failed or zero GET_CUR and a mismatch
/// (clock.c:662-678) and refuses a Clock Validity FALSE after programming
/// (clock.c:691-694). Capture, duplex input and full ADC3 playback therefore
/// admit exactly what UAC2 playback admits.
///
/// `requested` and `reported` share units (the wire rate); a failed or zero
/// read is `None`. `attempted` is whether a SAM_FREQ SET_CUR for this rate
/// was sent and acknowledged on this source, by this step or by the owner
/// that programmed it (a refused SET never reaches here). `invalid` is a
/// Clock Validity FALSE reading that the caller sends to the gate (ruling 7).
pub(super) fn source_reading_gate(
    requested: u32,
    reported: Option<u32>,
    attempted: bool,
    invalid: bool,
    path: SourcePath,
) -> ClockGate {
    let reported = reported.filter(|rate| *rate > 0);
    let evidence = ClockEvidence {
        is_uac1: false,
        clock_present: true,
        attempted,
        succeeded: attempted,
        verified: requested > 0 && reported == Some(requested),
        reported,
        requested,
        post_alt_mismatch: false,
        multiplied: path.multiplied || path.pass_through,
        pass_through: path.pass_through,
        dsd: path.dsd,
    };
    let validity = if invalid {
        ProgrammedClockValidity::Invalid
    } else {
        ProgrammedClockValidity::Valid
    };
    clock_admission(evidence, Some(&validity)).0
}

/// What a clock path adds to a source reading's admission.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct SourcePath {
    /// The path passes a Clock Multiplier whose ratio was read.
    pub(super) multiplied: bool,
    /// CLK-7: the path passes a Clock Multiplier with no ratio controls.
    pub(super) pass_through: bool,
    /// The stream carries DSD (native or DoP).
    pub(super) dsd: bool,
}

/// Keep alternate ownership with the handle, including spawn failure and
/// unwinding. Declared before the transfer pools so their Drops retire USB
/// callbacks before this owner resets interfaces or releases the handle.
pub(super) struct StreamUsbOwner {
    claimed: Option<ClaimedHandle>,
    lock_requested: bool,
    capture: Option<Arc<duplex::Attachment>>,
}
impl StreamUsbOwner {
    fn new(
        claimed: ClaimedHandle,
        lock_requested: bool,
        capture: Option<Arc<duplex::Attachment>>,
    ) -> Self {
        Self {
            claimed: Some(claimed),
            lock_requested,
            capture,
        }
    }
    pub(super) fn claimed(&self) -> &ClaimedHandle {
        self.claimed.as_ref().expect("live USB stream owner")
    }
}
impl Drop for StreamUsbOwner {
    fn drop(&mut self) {
        if let Some(claimed) = self.claimed.take() {
            duplex::cleanup_claimed(claimed, self.capture.as_ref(), None, self.lock_requested);
        }
    }
}

/// What a running stream hands back to its owner.
pub(crate) struct StreamHandle {
    pub(crate) usb_handle_identity: usize,
    pub(crate) stop: Arc<AtomicBool>,
    pub(crate) thread: Option<JoinHandle<()>>,
    pub(crate) shared: Arc<StreamShared>,
    pub(crate) capture: Option<capture_stream::CaptureHandle>,
}

impl StreamHandle {
    /// Request stop and wait briefly; a stalled cancellation retains ownership in the worker.
    pub(crate) fn stop(&mut self) -> Result<(), String> {
        self.stop.store(true, Ordering::Release);
        match self.thread.take() {
            Some(handle) => {
                let deadline = Instant::now() + Duration::from_secs(3);
                while !handle.is_finished() && Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(10));
                }
                if !handle.is_finished() {
                    // The worker retains SessionGuard, context, handle, FD and
                    // all transfer storage until cancellation really retires.
                    return Err("USB output is still retiring cancelled transfers".into());
                }
                handle.join().map_err(|payload| {
                    format!(
                        "USB output thread panicked: {}",
                        panic_payload_message(payload.as_ref())
                    )
                })
            }
            None => Ok(()),
        }
    }
}

impl Drop for StreamHandle {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

/// Opens the stream for the format the negotiation stored: programs the clock,
/// switches the alternate setting and starts the output thread.
pub(crate) fn start_stream(
    events: EventSink,
    expected: &crate::StreamFormat,
) -> Result<StreamHandle, Error> {
    start_stream_with_capture(events, expected, None)
}

pub(crate) fn start_stream_with_capture(
    events: EventSink,
    expected: &crate::StreamFormat,
    capture: Option<(&crate::capture::CaptureRequest, usize)>,
) -> Result<StreamHandle, Error> {
    start_stream_guarded(events, expected, capture, None)
}

pub(crate) fn start_stream_layout(
    events: EventSink,
    expected: &crate::StreamFormat,
    constraint: &crate::pcm_layout::PcmChannelConstraint,
) -> Result<StreamHandle, Error> {
    start_stream_guarded(events, expected, None, Some(constraint))
}

fn start_stream_guarded(
    events: EventSink,
    expected: &crate::StreamFormat,
    capture: Option<(&crate::capture::CaptureRequest, usize)>,
    constraint: Option<&crate::pcm_layout::PcmChannelConstraint>,
) -> Result<StreamHandle, Error> {
    // Wait briefly for a previous stream's thread to finish its teardown: a
    // stream closed a moment ago may still be releasing the interface.
    for attempt in 0..15 {
        if !USB_SESSION_ACTIVE.load(Ordering::SeqCst) {
            break;
        }
        if attempt == 0 {
            dev_eprintln!("USB direct: previous session still active, waiting for cleanup...");
        }
        thread::sleep(Duration::from_millis(100));
    }

    let session = {
        let _session_gate = USB_SESSION_GATE.lock();
        if USB_SESSION_CLEAR_PENDING.load(Ordering::SeqCst) {
            return Err(Error::InvalidState("the DAC is being closed".to_string()));
        }
        if is_usb_session_active() {
            return Err(Error::InvalidState(
                "a previous stream is still stopping".to_string(),
            ));
        }
        Arc::new(SessionGuard::start_locked())
    };
    start_stream_inner_with_capture(events, &session, expected, capture, constraint)
}

#[allow(unused_assignments)]
fn start_stream_inner_with_capture(
    events: EventSink,
    session: &Arc<SessionGuard>,
    expected: &crate::StreamFormat,
    capture: Option<(&crate::capture::CaptureRequest, usize)>,
    constraint: Option<&crate::pcm_layout::PcmChannelConstraint>,
) -> Result<StreamHandle, Error> {
    let config = settings().config.clone();
    let (state, mut playback_format) = {
        let guard = SESSION_STATE.lock();
        let Some(state) = guard.as_ref() else {
            return Err(Error::InvalidState("no DAC is open".to_string()));
        };
        let Some(effective_playback_format) = state.playback_format else {
            return Err(Error::InvalidState(
                "no negotiated stream format; call negotiate first".to_string(),
            ));
        };
        (state.clone(), effective_playback_format)
    };
    set_engine_state(EngineState::UsbInit, None);
    let clock_settle_delay_ms = settings().settle_delay_ms();

    let claimed_handle = (if constraint.is_some() {
        take_retained_usb_handle(
            &state.device,
            Some(
                state
                    .negotiated_layout_owner
                    .as_ref()
                    .ok_or_else(|| Error::InvalidState("constrained PCM owner missing".into()))?,
            ),
        )
    } else {
        open_claimed_usb_handle(&state.device)
    })
    .map_err(|error| {
        set_last_error(Some(error.clone()));
        set_direct_mode_refusal_reason(Some(error.clone()));
        set_engine_state(EngineState::Error, Some(error.clone()));
        Error::Claim(error)
    })?;
    let usb_handle_identity = claimed_handle.handle.as_raw() as usize;
    let mut requested_playback_format = state.requested_playback_format.unwrap_or(playback_format);
    let device = claimed_handle.handle.device();
    let speed = resolve_device_speed(&device);
    let lock_requested = current_lock_requested_for_fd(state.device.fd);
    if constraint.is_none() {
        set_capability_model(
            build_usb_capability_model(
                &device,
                &claimed_handle.handle,
                speed,
                &claimed_handle.claimed_interfaces,
            )
            .ok(),
        );
    }
    let selected = if let Some(constraint) = constraint {
        let pin = state
            .negotiated_layout_candidate
            .as_ref()
            .ok_or_else(|| Error::InvalidState("strict candidate missing".into()));
        pin.and_then(|pin| {
            scan::preview_named_layout(&claimed_handle, playback_format, speed, constraint)
                .and_then(|candidates| {
                    candidates
                        .into_iter()
                        .find(|(candidate, _, _)| {
                            uac2_live_alternate::same_strict_transport(candidate, pin)
                        })
                        .map(|(candidate, _, _)| candidate)
                        .ok_or_else(|| Error::InvalidState("strict candidate changed".into()))
                })
        })
        .and_then(|candidate| {
            if let Some(alternate) = &state.negotiated_uac2_alternate {
                let rebuilt = uac2_live_alternate::rebuild_uac2_live_alternate_strict(
                    &claimed_handle,
                    playback_format,
                    speed,
                    alternate,
                    constraint,
                )
                .map_err(|error| error.into_error(offered_alt_settings()))?;
                if !uac2_live_alternate::same_strict_transport(&candidate, &rebuilt) {
                    return Err(Error::InvalidState(
                        "strict managed alternate changed".into(),
                    ));
                }
            }
            Ok(candidate)
        })
    } else {
        select_owned_stream_candidate(&claimed_handle, playback_format, speed)
            .map_err(|error| error.into_error(offered_alt_settings()))
    };
    let candidate = match selected {
        Ok(candidate) => candidate,
        Err(error) => {
            set_last_error(Some(error.to_string()));
            set_direct_mode_refusal_reason(Some(error.to_string()));
            set_engine_state(EngineState::Error, Some(error.to_string()));
            cleanup_claimed_handle(claimed_handle, None, lock_requested);
            return Err(error);
        }
    };
    let vendor_profile = match vendor_pcm::for_candidate(&claimed_handle.handle, &candidate) {
        Ok(profile) => profile,
        Err(error) => {
            cleanup_claimed_handle(claimed_handle, None, lock_requested);
            return Err(Error::Transfer(error));
        }
    };
    let channel_map = match if constraint.is_some()
        && playback_format.dsd_transport == DsdTransportMode::Native
    {
        playback_map::strict_native_dsd_maps(&device, &claimed_handle.handle, &candidate).and_then(
            |(projected, raw)| {
                if state.negotiated_dsd_raw_map.as_ref() == Some(&raw) {
                    Ok(projected)
                } else {
                    Err("native DSD HC cluster changed since negotiation".into())
                }
            },
        )
    } else if constraint.is_some() {
        let config = device.active_config_descriptor().map_err(|e| e.to_string());
        config
            .and_then(|config| {
                read_active_configuration_bytes_checked(&claimed_handle.handle, &config)
                    .map_err(|e| e.to_string())
            })
            .and_then(|raw| {
                playback_map::from_raw_strict(
                    &raw,
                    candidate.interface_number,
                    candidate.alt_setting,
                    candidate.channels,
                )
            })
    } else {
        playback_map::for_candidate(&device, &claimed_handle.handle, &candidate)
    } {
        Ok(map) => map,
        Err(error) => {
            cleanup_claimed_handle(claimed_handle, None, lock_requested);
            return Err(Error::Control(error));
        }
    };
    let selected_pacing = if let Some(source) = candidate.implicit_feedback {
        crate::capabilities::Pacing::ImplicitFeedback {
            interface_number: source.interface_number,
            alt_setting: source.alt_setting,
            endpoint: source.address,
        }
    } else if let Some(feedback) = candidate.feedback_endpoint {
        crate::capabilities::Pacing::ExplicitFeedback {
            endpoint: feedback.address,
        }
    } else if candidate.sync_type == SyncType::Asynchronous {
        crate::capabilities::Pacing::Unsynchronized
    } else {
        expected.pacing
    };
    let selected_rate = native_wire_rate(playback_format, candidate.subslot_size);
    if expected.interface_number != candidate.interface_number
        || expected.alt_setting != candidate.alt_setting
        || expected.endpoint_address != candidate.endpoint_address
        || expected.pacing != selected_pacing
        || Some(expected.sample_rate) != selected_rate
        || expected.subslot_bytes != candidate.subslot_size
        || expected.channels != candidate.channels
        || expected.channel_map != channel_map
        || expected.service_interval_us != candidate.service_interval_us
        || expected.native_dsd_signature
            != (if playback_format.dsd_transport == DsdTransportMode::Native {
                candidate.native_dsd.map(|p| p.signature())
            } else {
                None
            })
    {
        cleanup_claimed_handle(claimed_handle, None, lock_requested);
        return Err(Error::InvalidState(
            "USB stream candidate changed since negotiation; negotiate again".into(),
        ));
    }
    if playback_format.dsd_transport == DsdTransportMode::Native {
        // Native DSD clock frames contain subslot_size bytes per channel.
        // The producer still supplies interleaved byte-rate samples.
        let standard_adc3 = candidate.native_dsd.is_some_and(|profile| {
            profile.origin == native_dsd::NativeDsdOrigin::StandardAdc3
                && profile.word_bytes == 8
                && candidate.subslot_size == 8
                && candidate.bit_resolution == 64
        });
        if (!matches!(candidate.subslot_size, 1 | 2 | 4) && !standard_adc3)
            || selected_rate.is_none()
        {
            let error = "USB native DSD refused: invalid subslot or source bit rate".to_string();
            set_last_error(Some(error.clone()));
            set_direct_mode_refusal_reason(Some(error.clone()));
            cleanup_claimed_handle(claimed_handle, None, lock_requested);
            return Err(Error::Unsupported {
                reason: error,
                offered: offered_alt_settings(),
            });
        }
        let wire_rate = selected_rate.expect("validated native word cadence");
        playback_format.sample_rate = wire_rate;
        requested_playback_format.sample_rate = wire_rate;
        if let Some(current) = SESSION_STATE.lock().as_mut() {
            current.playback_format = Some(playback_format);
            current.requested_playback_format = Some(requested_playback_format);
        }
    }
    let adc3_route = match if constraint.is_some() || vendor_profile.is_some() || candidate.is_uac1
    {
        Ok(None)
    } else {
        adc3_route_for_candidate(&device, &claimed_handle.handle, &candidate)
    } {
        Ok(route) => route,
        Err(error) => {
            cleanup_claimed_handle(claimed_handle, None, lock_requested);
            return Err(Error::Transfer(error));
        }
    };
    if let Some(route) = adc3_route.as_ref() {
        if let Err(error) = verify_adc3_route(route) {
            cleanup_claimed_handle(claimed_handle, None, lock_requested);
            return Err(Error::InvalidState(error));
        }
    }
    let clock_choice = if vendor_profile.is_some() || candidate.is_uac1 {
        None
    } else if let Some(route) = adc3_route.as_ref() {
        route.choice.clone().map(|choice| {
            (
                AudioControlClock {
                    interface_number: choice.control_interface,
                    clock_id: choice.source_id,
                },
                choice,
            )
        })
    } else {
        match candidate_audio_control_clock_choice(&device, &claimed_handle.handle, &candidate) {
            Ok(choice) => choice,
            Err(error) => {
                cleanup_claimed_handle(claimed_handle, None, lock_requested);
                return Err(Error::Transfer(error));
            }
        }
    };
    if clock_choice.as_ref().map(|(_, choice)| choice) != expected.clock.as_ref() {
        cleanup_claimed_handle(claimed_handle, None, lock_requested);
        return Err(Error::InvalidState(
            "clock route changed since negotiation".into(),
        ));
    }
    // Select and validate the complete pair while all streaming alternates are idle.
    let mut attachment = match capture
        .map(|(request, capacity)| {
            duplex::prepare(&claimed_handle, &candidate, expected, request, capacity)
        })
        .transpose()
    {
        Ok(value) => value,
        Err(error) => {
            cleanup_claimed_handle(claimed_handle, None, lock_requested);
            return Err(error);
        }
    };
    if let Some(route) = adc3_route.as_ref() {
        if let Err(error) =
            apply_adc3_clock_plan(&claimed_handle, route, playback_format.sample_rate)
        {
            duplex::cleanup_claimed(claimed_handle, attachment.as_ref(), None, lock_requested);
            return Err(Error::Transfer(error));
        }
    }
    // ADC3 must never enter the generic UAC2 frequency programming branch.
    let uac2_choice = if adc3_route.is_some() {
        None
    } else {
        clock_choice.as_ref().map(|(_, choice)| choice)
    };
    let multiplied_clock = has_multiplier(uac2_choice);
    // CLK-7: a multiplier without ratio controls; the source is programmed
    // 1:1 (`apply_wire_frequency`) and the stream is never rate-verified.
    let pass_through_clock = has_pass_through_multiplier(uac2_choice);
    if let Err(error) = uac2_clock_ratio(uac2_choice) {
        duplex::cleanup_claimed(claimed_handle, attachment.as_ref(), None, lock_requested);
        return Err(Error::Transfer(error));
    }
    let clock = if adc3_route.is_some() {
        None
    } else {
        clock_choice.as_ref().map(|(clock, _)| *clock)
    };
    let clock_detection_msg = if let Some(profile) = vendor_profile.as_ref() {
        format!(
            "vendor PCM model-backed {}Hz (programmable={}); live implicit lock required",
            playback_format.sample_rate, profile.rate_control
        )
    } else {
        match (adc3_route.as_ref(), &clock) {
            (Some(route), _) => match route.choice.as_ref() {
                Some(choice) => format!(
                    "ADC3 clock resolved: interface={}, clockId={}, via_terminal_link={:?}",
                    choice.control_interface, choice.source_id, candidate.terminal_link
                ),
                None => "ADC3 BADD fixed 48000Hz clock".to_string(),
            },
            (None, Some(c)) => format!(
                "Clock found: interface={}, clockId={}, via_terminal_link={:?}",
                c.interface_number, c.clock_id, candidate.terminal_link,
            ),
            (None, None) => {
                "Clock NOT FOUND: no UAC2 clock entity in any AudioControl descriptor".to_string()
            }
        }
    };
    dev_eprintln!(
        "[USB] Clock entity for '{}': {}",
        state.device.product_name,
        clock_detection_msg
    );

    set_last_error(Some(format!("[clock-diag] {}", clock_detection_msg)));
    set_direct_mode_refusal_reason(None);
    set_usb_stream_stable(false);
    // The hardware volume control of the terminal this stream feeds. Normally
    // the one found when the DAC was opened; replaced if the stream plays
    // through a different Feature Unit.
    if vendor_profile.is_some() {
        // The source-proven vendor interface has no class volume contract.
        // Fixed output remains an explicit host opt-in through the normal guard.
        install_volume_control(None);
        set_hardware_volume_error(Some(
            "vendor PCM has fixed output without a proven hardware volume control".into(),
        ));
    } else {
        refresh_stream_volume_control(
            &state.device,
            &device,
            candidate.terminal_link,
            candidate.interface_number,
            candidate.channels,
            adc3_route
                .as_ref()
                .map(|route| route.control)
                .or_else(|| clock.map(|clock| clock.interface_number)),
        );
    }
    // The stream's own terminal may have no volume control, or one the start-up
    // step could not make safe: with a control required, nothing is programmed.
    if let Err(error) = ensure_volume_if_required(config.require_hardware_volume) {
        set_last_error(Some(error.message()));
        set_direct_mode_refusal_reason(Some(error.message()));
        set_engine_state(EngineState::Error, Some(error.message()));
        duplex::cleanup_claimed(claimed_handle, attachment.as_ref(), None, lock_requested);
        return Err(error);
    }
    set_clock_status(
        (candidate.is_uac1
            || clock.is_some()
            || adc3_route
                .as_ref()
                .and_then(|route| route.choice.as_ref())
                .is_some())
        .then(|| ClockStatus {
            reported_sample_rate: state
                .clock_status
                .as_ref()
                .and_then(|status| status.reported_sample_rate),
        }),
    );
    set_clock_verification(
        state.clock_control_attempted,
        state.clock_control_succeeded,
        state.clock_verification_passed,
        state
            .clock_status
            .as_ref()
            .and_then(|status| status.reported_sample_rate),
    );

    dev_eprintln!(
        "[USB] Candidate device='{}' mode={:?} requested={}Hz effective={}Hz resampling={} endpoint=0x{:02x} interface={} alt={} clock={} feedbackEndpoint={} sync={:?} usage={:?} service={}us maxPacket={} speed={:?} fmt={} channels={} subslot={} bitResolution={} sampleRates={:?}",
        state.device.product_name,
        state.dac_mode,
        requested_playback_format.sample_rate,
        playback_format.sample_rate,
        requested_playback_format.sample_rate != playback_format.sample_rate,
        candidate.endpoint_address,
        candidate.interface_number,
        candidate.alt_setting,
        clock.map(|clock| clock.clock_id).unwrap_or_default(),
        candidate
            .feedback_endpoint
            .map(|feedback| format!(
                "0x{:02x}/{}",
                feedback.address,
                transfer_type_label(feedback.transfer_type)
            ))
            .unwrap_or_else(|| "none".to_string()),
        candidate.sync_type,
        candidate.usage_type,
        candidate.service_interval_us,
        candidate.max_packet_bytes,
        speed,
        format_tag_label(candidate.format_tag),
        candidate.channels,
        candidate.subslot_size,
        candidate.bit_resolution,
        candidate.sample_rates,
    );

    dev_eprintln!(
        "[USB] Interface={} alt={} endpoint=0x{:02x} syncAddress=0x{:02x} interval={} serviceIntervalUs={} refresh={}",
        candidate.interface_number,
        candidate.alt_setting,
        candidate.endpoint_address,
        candidate.synch_address,
        candidate.endpoint_interval,
        candidate.service_interval_us,
        candidate.refresh,
    );

    if let Err(error) = claimed_handle.ensure_interface_claimed(candidate.interface_number) {
        set_last_error(Some(error.clone()));
        set_direct_mode_refusal_reason(Some(error.clone()));
        set_engine_state(EngineState::Error, Some(error.clone()));
        duplex::cleanup_claimed(claimed_handle, attachment.as_ref(), None, lock_requested);
        return Err(Error::Claim(error));
    }

    if let Some(constraint) = constraint {
        let check = scan::preview_named_layout(&claimed_handle, playback_format, speed, constraint)
            .and_then(|candidates| {
                candidates
                    .into_iter()
                    .find(|(next, map, _)| {
                        uac2_live_alternate::same_strict_transport(next, &candidate)
                            && constraint.matches_pinned_map(&expected.channel_map, map)
                    })
                    .map(|_| ())
                    .ok_or_else(|| {
                        Error::InvalidState("layout changed before stream activation".into())
                    })
            });
        if let Err(error) = check {
            duplex::cleanup_claimed(claimed_handle, attachment.as_ref(), None, lock_requested);
            return Err(error);
        }
    }

    if let Some(source) = candidate
        .implicit_feedback
        .filter(|source| source.interface_number != candidate.interface_number)
    {
        if !claimed_handle
            .claimed_interfaces
            .contains(&source.interface_number)
        {
            duplex::cleanup_claimed(claimed_handle, attachment.as_ref(), None, lock_requested);
            return Err(Error::Claim(
                "implicit source interface was not claimed".into(),
            ));
        }
        if let Err(error) = claimed_handle.ensure_interface_claimed(source.interface_number) {
            duplex::cleanup_claimed(claimed_handle, attachment.as_ref(), None, lock_requested);
            return Err(Error::Claim(error));
        }
        if let Err(error) = claimed_handle.set_alternate_setting(source.interface_number, 0) {
            duplex::cleanup_claimed(claimed_handle, attachment.as_ref(), None, lock_requested);
            return Err(Error::Transfer(error));
        }
    }
    if let Err(error) = claimed_handle.set_alternate_setting(candidate.interface_number, 0) {
        let message = format!(
            "Failed to reset USB interface {} to alt 0: {}",
            candidate.interface_number, error
        );
        set_last_error(Some(message.clone()));
        set_direct_mode_refusal_reason(Some(message.clone()));
        set_engine_state(EngineState::Error, Some(message.clone()));
        duplex::cleanup_claimed(claimed_handle, attachment.as_ref(), None, lock_requested);
        return Err(Error::Transfer(message));
    }
    thread::sleep(Duration::from_millis(50));
    if let Err(error) = if vendor_profile.is_some() {
        Ok(())
    } else {
        apply_itf_mode(&claimed_handle, &candidate, playback_format.dsd_transport)
    } {
        duplex::cleanup_claimed(claimed_handle, attachment.as_ref(), None, lock_requested);
        return Err(Error::Transfer(error));
    }
    if let Err(error) = if vendor_profile.is_some() || candidate.is_uac1 {
        Ok(())
    } else {
        verify_requested_clock_route(&claimed_handle, playback_format.sample_rate)
    } {
        duplex::cleanup_claimed(claimed_handle, attachment.as_ref(), None, lock_requested);
        return Err(Error::InvalidState(error));
    }

    // Whether this open's full ADC3 steps sent the source an acknowledged SET.
    let mut adc3_programmed = false;
    let mut clock_control_attempted = if clock.is_some() {
        false
    } else {
        state.clock_control_attempted
    };
    if settings().has(crate::Quirk::SetInterfaceFirst)
        && candidate.implicit_feedback.is_none()
        && playback_format.dsd_transport == DsdTransportMode::None
    {
        if let Err(error) =
            claimed_handle.set_alternate_setting(candidate.interface_number, candidate.alt_setting)
        {
            duplex::cleanup_claimed(
                claimed_handle,
                attachment.as_ref(),
                Some(candidate.interface_number),
                lock_requested,
            );
            return Err(Error::Transfer(format!(
                "interface-first activation failed: {error}"
            )));
        }
    }
    let mut clock_control_succeeded = if clock.is_some() {
        false
    } else {
        state.clock_control_succeeded
    };
    let mut clock_verification_passed = if clock.is_some() {
        false
    } else {
        state.clock_verification_passed
    };
    let mut reported_sample_rate = state
        .clock_status
        .as_ref()
        .and_then(|status| status.reported_sample_rate);

    if clock.is_some() {
        reported_sample_rate = None;
    }
    if let Some(clock) = clock {
        if let Err(error) = claimed_handle.ensure_interface_claimed(clock.interface_number) {
            set_last_error(Some(error.clone()));
            set_direct_mode_refusal_reason(Some(error.clone()));
            set_engine_state(EngineState::Error, Some(error.clone()));
            duplex::cleanup_claimed(
                claimed_handle,
                attachment.as_ref(),
                Some(candidate.interface_number),
                lock_requested,
            );
            return Err(Error::Claim(error));
        }
        match state.dac_mode {
            DacMode::FullControl => {
                // ALWAYS send SET_CUR + verify, even if a previous negotiation
                // already programmed the clock. The alt-setting reset to 0 above
                // can cause some DACs to revert to a default rate (384kHz etc.),
                // and cached state from a prior session cannot be trusted.
                let clock_outcome = apply_wire_frequency(
                    &claimed_handle.handle,
                    clock,
                    uac2_choice,
                    playback_format.sample_rate,
                    clock_settle_delay_ms,
                );
                // A multiplied clock with a known ratio is only read; one
                // behind a pass-through multiplier is programmed (CLK-7).
                let read_only_multiplier = multiplied_clock && !pass_through_clock;
                clock_control_attempted = !(read_only_multiplier
                    || clock_outcome.clock_ok && !clock_outcome.set_cur_succeeded);
                clock_control_succeeded = clock_outcome.set_cur_succeeded;
                reported_sample_rate = clock_outcome.reported_sample_rate;
                clock_verification_passed = clock_outcome.rate_verified
                    && clock_outcome.reported_sample_rate == Some(playback_format.sample_rate);
                set_clock_verification(
                    clock_control_attempted,
                    clock_control_succeeded,
                    clock_verification_passed,
                    reported_sample_rate,
                );

                let clock_result_msg = format!(
                    "[clock-diag] SET_CUR {}Hz: clockOk={}, rateVerified={}, reported={}Hz, clockId={}, iface={}{}",
                    playback_format.sample_rate,
                    clock_outcome.clock_ok,
                    clock_outcome.rate_verified,
                    clock_outcome.reported_sample_rate.unwrap_or(0),
                    clock.clock_id,
                    clock.interface_number,
                    clock_outcome.message.as_ref().map(|m| format!(", msg={}", m)).unwrap_or_default(),
                );
                dev_eprintln!("{}", clock_result_msg);
                set_last_error(Some(clock_result_msg));

                // ALSA fails prepare when the programmed clock is invalid
                // (references/linux/sound/usb/clock.c:692-694, -ENXIO); do not
                // activate the alternate on it.
                // CLK2-2: likewise when its validity could not be established
                // (clock.c:279-287, then 692-694).
                if clock_outcome.clock_invalid || clock_outcome.validity_unestablished {
                    let refusal = if clock_outcome.clock_invalid {
                        format!(
                            "USB direct refused: clock {} reports Clock Validity FALSE at {}Hz",
                            clock.clock_id, playback_format.sample_rate
                        )
                    } else {
                        format!(
                            "USB direct refused: clock {} validity could not be established at {}Hz ({})",
                            clock.clock_id,
                            playback_format.sample_rate,
                            clock_outcome.message.as_deref().unwrap_or("no reading"),
                        )
                    };
                    set_last_error(Some(refusal.clone()));
                    set_direct_mode_refusal_reason(Some(refusal.clone()));
                    set_engine_state(EngineState::Error, Some(refusal));
                    duplex::cleanup_claimed(
                        claimed_handle,
                        attachment.as_ref(),
                        Some(candidate.interface_number),
                        lock_requested,
                    );
                    return Err(Error::ClockUnverified {
                        requested_hz: playback_format.sample_rate,
                        reported_hz: reported_sample_rate.filter(|rate| *rate > 0),
                    });
                }

                if !clock_outcome.clock_ok {
                    dev_eprintln!(
                        "[USB] SET_CUR {}Hz -> FAILED: DAC reported={}Hz, verified={}",
                        playback_format.sample_rate,
                        clock_outcome.reported_sample_rate.unwrap_or(0),
                        clock_verification_passed,
                    );
                }

                if clock_outcome.known_mismatch {
                    dev_eprintln!(
                        "[USB] SET_CUR {}Hz -> MISMATCH: DAC reports {}Hz",
                        playback_format.sample_rate,
                        clock_outcome.reported_sample_rate.unwrap_or_default(),
                    );
                }

                dev_eprintln!(
                    "[USB] VALIDATION: usbClaimed={}, alt={}, endpoint=0x{:02x}, requestedRate={}Hz, dacRate={}Hz, verified={}",
                    claimed_handle.claimed_interfaces.contains(&candidate.interface_number),
                    candidate.alt_setting,
                    candidate.endpoint_address,
                    playback_format.sample_rate,
                    reported_sample_rate.unwrap_or(0),
                    clock_verification_passed,
                );
            }
            DacMode::FixedClock | DacMode::AdaptiveStreaming => {
                reported_sample_rate =
                    get_wire_frequency(&claimed_handle.handle, clock, uac2_choice)
                        .ok()
                        .filter(|rate| *rate > 0);
                clock_verification_passed =
                    reported_sample_rate == Some(playback_format.sample_rate);

                set_clock_verification(
                    clock_control_attempted,
                    clock_control_succeeded,
                    clock_verification_passed,
                    reported_sample_rate,
                );
            }
        }
    } else if let Some(route) = adc3_route.as_ref() {
        // UAC3 goes through UAC2's rate path in Linux
        // (references/linux/sound/usb/clock.c:709-718); its read-back after
        // programming goes through the same gate (`adc3_reading_admission`).
        let admission = match adc3::configure_adc3_playback(
            &claimed_handle.handle,
            route,
            playback_format.sample_rate,
            playback_format.dsd_transport != DsdTransportMode::None,
        ) {
            Ok(admission) => admission,
            Err(error) => {
                set_clock_verification(
                    route.clock.is_some(),
                    false,
                    false,
                    match &error {
                        Error::ClockUnverified { reported_hz, .. } => *reported_hz,
                        _ => None,
                    },
                );
                duplex::cleanup_claimed(claimed_handle, attachment.as_ref(), None, lock_requested);
                return Err(error);
            }
        };
        // BADD's fixed rate has no Clock Source; it keeps its descriptor proof.
        clock_control_attempted = true;
        clock_control_succeeded = true;
        adc3_programmed = admission.reading.programmed;
        clock_verification_passed = admission.verified;
        reported_sample_rate = admission.reading.reported;
        set_clock_verification(true, true, clock_verification_passed, reported_sample_rate);
    } else if let Some(profile) = vendor_profile.as_ref() {
        clock_control_attempted = false;
        clock_control_succeeded = false;
        clock_verification_passed = !profile.rate_control
            && playback_format.dsd_transport == DsdTransportMode::None
            && profile.supports_rate(playback_format.sample_rate);
        reported_sample_rate = if profile.rate_control {
            None
        } else {
            Some(playback_format.sample_rate)
        };
        set_clock_verification(
            false,
            false,
            clock_verification_passed,
            reported_sample_rate,
        );
    } else if candidate.is_uac1 {
        // No live endpoint rate evidence survives SET_INTERFACE. Populate it
        // only after the playback alternate has been activated below.
        clock_control_attempted = false;
        clock_control_succeeded = false;
        clock_verification_passed = false;
        reported_sample_rate = None;
        set_clock_verification(false, false, false, None);
    } else {
        let message = format!(
            "[clock-diag] Cannot verify {}Hz: no clock entity for alt {} — will refuse",
            playback_format.sample_rate, candidate.alt_setting
        );
        reported_sample_rate = None;
        clock_verification_passed = false;
        set_clock_verification(
            clock_control_attempted,
            clock_control_succeeded,
            false,
            None,
        );
        dev_eprintln!("{}", message);
        set_last_error(Some(message));
    }

    if let Some(capture) = attachment
        .as_mut()
        .filter(|_| vendor_profile.is_none() && !candidate.is_uac1)
    {
        if let Err(error) =
            duplex::configure_with_retry(capture, &claimed_handle, &candidate, expected)
        {
            duplex::cleanup_claimed(claimed_handle, attachment.as_ref(), None, lock_requested);
            return Err(error);
        }
    }
    if let Some(route) = adc3_route.as_ref() {
        if let Err(error) = verify_adc3_implicit_activation(
            &claimed_handle,
            &candidate,
            route,
            playback_format.sample_rate,
        ) {
            duplex::cleanup_claimed(claimed_handle, attachment.as_ref(), None, lock_requested);
            return Err(Error::Transfer(error));
        }
    }
    if let Some(source) = candidate.implicit_feedback {
        if source.interface_number != candidate.interface_number {
            if let Err(error) = claimed_handle.ensure_interface_claimed(source.interface_number) {
                duplex::cleanup_claimed(
                    claimed_handle,
                    attachment.as_ref(),
                    Some(candidate.interface_number),
                    lock_requested,
                );
                return Err(Error::Claim(error));
            }
            if let Err(error) =
                claimed_handle.set_alternate_setting(source.interface_number, source.alt_setting)
            {
                duplex::cleanup_claimed(
                    claimed_handle,
                    attachment.as_ref(),
                    Some(candidate.interface_number),
                    lock_requested,
                );
                return Err(Error::Transfer(format!(
                    "implicit feedback alternate activation failed: {}",
                    error
                )));
            }
        } else if source.alt_setting != candidate.alt_setting {
            duplex::cleanup_claimed(
                claimed_handle,
                attachment.as_ref(),
                Some(candidate.interface_number),
                lock_requested,
            );
            return Err(Error::Transfer(
                "implicit source alternate conflicts with playback".into(),
            ));
        }
    }
    if vendor_profile.is_some() {
        if let Err(error) =
            vendor_pcm::for_candidate(&claimed_handle.handle, &candidate).and_then(|profile| {
                if profile == vendor_profile {
                    Ok(())
                } else {
                    Err("vendor PCM signature changed before activation".into())
                }
            })
        {
            duplex::cleanup_claimed(claimed_handle, attachment.as_ref(), None, lock_requested);
            return Err(Error::Transfer(error));
        }
    }
    if let Err(error) =
        claimed_handle.set_alternate_setting(candidate.interface_number, candidate.alt_setting)
    {
        let msg = format!(
            "Failed to set USB alt setting {} on interface {}: {}",
            candidate.alt_setting, candidate.interface_number, error
        );
        set_last_error(Some(msg.clone()));
        set_direct_mode_refusal_reason(Some(msg.clone()));
        set_engine_state(EngineState::Error, Some(msg.clone()));
        duplex::cleanup_claimed(claimed_handle, attachment.as_ref(), None, lock_requested);
        return Err(Error::Transfer(msg));
    }
    // CLK-8: enable an advertised endpoint Pitch Control once the endpoint
    // exists, before a UAC1 rate, as snd_usb_endpoint_prepare does
    // (references/linux/sound/usb/endpoint.c:1521-1523, pcm.c:237-262); a
    // refused UAC1 request fails the open, as it fails Linux's prepare
    // (`endpoint_pitch::enable`). Vendor PCM profiles keep their own
    // activation sequence.
    let pitch_replay = if vendor_profile.is_some() {
        None
    } else {
        match endpoint_pitch::selected(
            &claimed_handle,
            candidate.interface_number,
            candidate.alt_setting,
            candidate.endpoint_address,
        ) {
            Ok(Some(request)) => match endpoint_pitch::enable(
                &mut endpoint_pitch::HandlePitchIo(&claimed_handle.handle),
                candidate.endpoint_address,
                request,
            ) {
                Ok(enabled) => enabled.then_some(PitchReplay {
                    endpoint: candidate.endpoint_address,
                    request,
                }),
                Err(error) => {
                    duplex::cleanup_claimed(
                        claimed_handle,
                        attachment.as_ref(),
                        Some(candidate.interface_number),
                        lock_requested,
                    );
                    return Err(error);
                }
            },
            Ok(None) => None,
            Err(error) => {
                // The descriptor lookup is advisory: no request is sent.
                dev_eprintln!("[USB] Pitch Control lookup failed: {}", error);
                None
            }
        }
    };
    if let Some(capture) = attachment.as_ref().filter(|capture| {
        capture.shared_implicit
            && !candidate.is_uac1
            && capture.endpoint.vendor_pcm.is_none()
            && capture.endpoint.adc3_route.is_none()
    }) {
        // Playback activated the shared IN source. Reprove its pinned capture
        // contract after both SET_INTERFACE operations, before publishing it.
        if let Err(error) =
            capture_stream::verify_standard_capture(&claimed_handle, &capture.endpoint)
        {
            duplex::cleanup_claimed(
                claimed_handle,
                attachment.as_ref(),
                Some(candidate.interface_number),
                lock_requested,
            );
            return Err(error);
        }
    }
    if vendor_profile.is_some() && attachment.is_none() {
        if let Err(error) =
            vendor_pcm::for_candidate(&claimed_handle.handle, &candidate).and_then(|profile| {
                if profile == vendor_profile {
                    Ok(())
                } else {
                    Err("vendor PCM signature changed after activation".into())
                }
            })
        {
            duplex::cleanup_claimed(
                claimed_handle,
                attachment.as_ref(),
                Some(candidate.interface_number),
                lock_requested,
            );
            return Err(Error::Transfer(error));
        }
    }
    if let Some(profile) = vendor_profile.as_ref() {
        let verification = (|| {
            if let Some(capture) = attachment.as_mut() {
                duplex::configure_with_retry(capture, &claimed_handle, &candidate, expected)?;
            } else {
                capture_stream::verify_vendor_interface_alternate(
                    &claimed_handle,
                    profile.interface_number,
                    profile.alt_setting,
                )?;
                if profile.input_interface_number != profile.interface_number {
                    capture_stream::verify_vendor_interface_alternate(
                        &claimed_handle,
                        profile.input_interface_number,
                        profile.input_alt_setting,
                    )?;
                }
            }
            Ok(())
        })();
        if let Err(error) = verification {
            duplex::cleanup_claimed(
                claimed_handle,
                attachment.as_ref(),
                Some(candidate.interface_number),
                lock_requested,
            );
            return Err(error);
        }
    }
    // Program only after both the exact profile and active streaming
    // alternates are proven. The helper independently reproves the endpoint
    // request contract; a successful write still requires USB cadence proof.
    let programmed_vendor_rate = vendor_profile
        .as_ref()
        .is_some_and(|profile| profile.rate_control);
    if let Some(profile) = vendor_profile
        .as_ref()
        .filter(|profile| profile.rate_control)
    {
        clock_control_attempted = true;
        if let Err(error) =
            vendor_pcm::program_rate(&claimed_handle, profile, playback_format.sample_rate)
        {
            set_clock_verification(true, false, false, None);
            duplex::cleanup_claimed(
                claimed_handle,
                attachment.as_ref(),
                Some(candidate.interface_number),
                lock_requested,
            );
            return Err(error);
        }
        clock_control_succeeded = true;
        clock_verification_passed = false;
        reported_sample_rate = None;
        set_clock_verification(true, true, false, None);
    }
    thread::sleep(Duration::from_millis(50));

    let mut adc3_status_clock_proven = false;
    let mut adc3_post_switch_validity = None;
    let mut uac1_status_rate = None;
    // CLK2-3: a UAC1 endpoint without EP_GENERAL admitted rate-unverified.
    let mut uac1_without_ep_general = false;
    if let Some(route) = adc3_route.as_ref() {
        let admission = adc3::configure_adc3_post_activation(
            &claimed_handle.handle,
            route,
            playback_format.sample_rate,
            adc3_programmed,
            playback_format.dsd_transport != DsdTransportMode::None,
        );
        if let Ok(admission) = admission {
            // The post-switch reading is the live evidence, as a UAC2
            // post-alternate read-back is; the gate below decides on it.
            adc3_programmed |= admission.reading.programmed;
            clock_verification_passed = admission.verified;
            reported_sample_rate = admission.reading.reported;
            if route.clock.is_some() {
                adc3_post_switch_validity = Some(if admission.reading.invalid {
                    ProgrammedClockValidity::Invalid
                } else {
                    ProgrammedClockValidity::Valid
                });
            }
        }
        if let Err(error) = admission {
            set_clock_verification(
                clock_control_attempted,
                clock_control_succeeded,
                false,
                match &error {
                    Error::ClockUnverified { reported_hz, .. } => *reported_hz,
                    _ => None,
                },
            );
            let restored = duplex::cleanup_claimed(
                claimed_handle,
                attachment.as_ref(),
                Some(candidate.interface_number),
                lock_requested,
            );
            return Err(if restored || matches!(error, Error::DeviceLost) {
                error
            } else {
                Error::Transfer(
                    "ADC3 clock verification failed and cleanup was not verified".into(),
                )
            });
        }
        // Both OUT and any embedded implicit IN alternate are active now.
        // Prove their advertised live PCM format before publishing the stream.
        if let Err(error) =
            adc3::verify_adc3_active_formats(&claimed_handle.handle, route).or_control()
        {
            duplex::cleanup_claimed(
                claimed_handle,
                attachment.as_ref(),
                Some(candidate.interface_number),
                lock_requested,
            );
            return Err(error);
        }
        adc3_status_clock_proven = route.clock.is_some();
    }
    if let Some(route) = attachment
        .as_ref()
        .filter(|capture| !capture.shared_implicit)
        .and_then(|capture| capture.endpoint.adc3_route.as_ref())
    {
        // Final OUT activation/programming can affect independently activated IN.
        if let Err(error) =
            adc3::verify_adc3_active_formats(&claimed_handle.handle, route).or_control()
        {
            duplex::cleanup_claimed(
                claimed_handle,
                attachment.as_ref(),
                Some(candidate.interface_number),
                lock_requested,
            );
            return Err(error);
        }
    }

    // The UAC1 endpoint rate this activation sets after the alternate, for a
    // FORCE_IFACE_RESET restart to set again (`iface_reset`).
    let mut uac1_rate_replay = None;
    // A UAC1 SET_CUR ACK may round to a supported rate. Read the active
    // endpoint even when SET stalls: an exact positive CUR also proves a
    // read-only clock. Explicitly absent controls use only descriptor evidence.
    if candidate.is_uac1 {
        let profile = match uac1_playback_rate_profile(
            &claimed_handle,
            &candidate,
            playback_format.sample_rate,
        ) {
            Ok(profile) => profile,
            Err(error) => {
                duplex::cleanup_claimed(
                    claimed_handle,
                    attachment.as_ref(),
                    Some(candidate.interface_number),
                    lock_requested,
                );
                return Err(if crate::error::is_device_gone(&error) {
                    Error::DeviceLost
                } else {
                    Error::Control(error)
                });
            }
        };
        let fixed_readback = if settings().has(crate::Quirk::FixedRate) && profile.fixed_at_request
        {
            get_uac1_sampling_frequency(
                &claimed_handle.handle,
                candidate.interface_number,
                candidate.endpoint_address,
            )
            .ok()
            .filter(|rate| {
                fixed_rate_live_proof(
                    playback_format.sample_rate,
                    Some(*rate),
                    profile.fixed_at_request,
                    true,
                )
            })
        } else {
            None
        };
        if let Some(capture) = attachment.as_ref() {
            match capture.configure_uac1(&claimed_handle, &candidate, expected) {
                Ok((attempted, succeeded, reported)) => {
                    clock_control_attempted = attempted;
                    clock_control_succeeded = succeeded;
                    reported_sample_rate = reported;
                }
                Err(error) => {
                    set_clock_verification(false, false, false, None);
                    duplex::cleanup_claimed(
                        claimed_handle,
                        attachment.as_ref(),
                        Some(candidate.interface_number),
                        lock_requested,
                    );
                    return Err(error);
                }
            }
        } else if let Some(rate) = fixed_readback {
            clock_control_attempted = false;
            clock_control_succeeded = false;
            reported_sample_rate = Some(rate);
        } else if profile.sampling_control != Some(false) {
            let evidence = match program_uac1_playback_rate(
                &mut UsbUac1EndpointRateIo {
                    handle: &claimed_handle.handle,
                    interface: candidate.interface_number,
                    endpoint: candidate.endpoint_address,
                },
                playback_format.sample_rate,
            ) {
                Ok(evidence) => evidence,
                Err(error) => {
                    duplex::cleanup_claimed(
                        claimed_handle,
                        attachment.as_ref(),
                        Some(candidate.interface_number),
                        lock_requested,
                    );
                    return Err(error);
                }
            };
            clock_control_attempted = evidence.attempted;
            clock_control_succeeded = evidence.succeeded;
            reported_sample_rate = evidence.reported;
            uac1_rate_replay = Some(Uac1RateReplay {
                endpoint: candidate.endpoint_address,
                rate: playback_format.sample_rate,
                read_back: reported_sample_rate == Some(playback_format.sample_rate),
            });
        }
        set_dac_mode(if profile.host_paced_at_request {
            DacMode::AdaptiveStreaming
        } else {
            DacMode::FixedClock
        });
        clock_verification_passed = uac1_playback_rate_verified(
            playback_format.sample_rate,
            reported_sample_rate,
            profile,
            playback_format.dsd_transport == DsdTransportMode::None,
        );
        uac1_without_ep_general = !profile.ep_general && !clock_verification_passed;
        // Tag only this activation's exact readback from an explicitly
        // controllable endpoint. Descriptor and host-paced admission never
        // authorize a later sampling-frequency CUR claim.
        if profile.sampling_control == Some(true)
            && clock_verification_passed
            && playback_format.sample_rate > 0
            && reported_sample_rate == Some(playback_format.sample_rate)
        {
            uac1_status_rate = Some(playback_format.sample_rate);
        }
        set_clock_verification(
            clock_control_attempted,
            clock_control_succeeded,
            clock_verification_passed,
            reported_sample_rate,
        );
        let message = format!(
            "[clock-diag] UAC1 post-alt endpoint=0x{:02x}: requested={}Hz reported={:?}Hz attempted={} succeeded={} verified={}",
            candidate.endpoint_address, playback_format.sample_rate, reported_sample_rate,
            clock_control_attempted, clock_control_succeeded, clock_verification_passed,
        );
        dev_eprintln!("{}", message);
        set_last_error(Some(message));
    }

    if !claimed_handle
        .claimed_interfaces
        .contains(&candidate.interface_number)
    {
        let refusal = format!(
            "USB direct refused: interface {} not claimed (endpoint=0x{:02x}, alt={})",
            candidate.interface_number, candidate.endpoint_address, candidate.alt_setting
        );
        set_last_error(Some(refusal.clone()));
        set_direct_mode_refusal_reason(Some(refusal.clone()));
        set_engine_state(EngineState::Error, Some(refusal.clone()));
        duplex::cleanup_claimed(
            claimed_handle,
            attachment.as_ref(),
            Some(candidate.interface_number),
            lock_requested,
        );
        return Err(Error::Claim(refusal));
    }

    if candidate.alt_setting == 0 {
        let refusal = format!(
            "USB direct refused: invalid alt setting 0 on interface {} (endpoint=0x{:02x})",
            candidate.interface_number, candidate.endpoint_address
        );
        set_last_error(Some(refusal.clone()));
        set_direct_mode_refusal_reason(Some(refusal.clone()));
        set_engine_state(EngineState::Error, Some(refusal.clone()));
        duplex::cleanup_claimed(
            claimed_handle,
            attachment.as_ref(),
            Some(candidate.interface_number),
            lock_requested,
        );
        return Err(Error::Unsupported {
            reason: refusal,
            offered: offered_alt_settings(),
        });
    }

    if candidate.endpoint_address == 0 {
        let refusal = "USB direct refused: no valid isochronous OUT endpoint found".to_string();
        set_last_error(Some(refusal.clone()));
        set_direct_mode_refusal_reason(Some(refusal.clone()));
        duplex::cleanup_claimed(
            claimed_handle,
            attachment.as_ref(),
            Some(candidate.interface_number),
            lock_requested,
        );
        return Err(Error::Unsupported {
            reason: refusal,
            offered: offered_alt_settings(),
        });
    }

    // Post-alt-setting clock re-verification.
    // Some DACs reset their clock when the alt setting changes. Re-read
    // GET_CUR after switching to the streaming alt setting and if the
    // rate is wrong, try one more SET_CUR + verify cycle.
    // Skip for devices with broken clock readback (SkipClockValidation quirk).
    let mut post_alt_readback_hz = None;
    let mut post_alt_mismatch = false;
    let mut unverified_clock_reason: Option<&'static str> = None;
    if let Some(clock) = clock {
        // SET_INTERFACE starts a new live-read epoch. Neither a prior CUR nor
        // RANGE membership can establish the active clock rate.
        reported_sample_rate = None;
        clock_verification_passed = false;
        // A SWAP_RATES read-back is never rate proof (clock.c:672-677).
        let skip = (settings().skip_clock_validation() || swap_base_rates())
            && !multiplied_clock
            && playback_format.dsd_transport == DsdTransportMode::None;
        if !skip {
            (
                reported_sample_rate,
                post_alt_mismatch,
                clock_verification_passed,
            ) = post_alt_rate_evidence(
                playback_format.sample_rate,
                !multiplied_clock && matches!(state.dac_mode, DacMode::FullControl),
                || get_wire_frequency(&claimed_handle.handle, clock, uac2_choice).ok(),
                || {
                    let retry = apply_wire_frequency(
                        &claimed_handle.handle,
                        clock,
                        uac2_choice,
                        playback_format.sample_rate,
                        clock_settle_delay_ms,
                    );
                    clock_control_attempted = true;
                    clock_control_succeeded = retry.set_cur_succeeded;
                    (retry.reported_sample_rate, retry.rate_verified)
                },
            );
            if clock_verification_passed {
                post_alt_readback_hz = reported_sample_rate;
            }
        }
        set_clock_verification(
            clock_control_attempted,
            clock_control_succeeded,
            clock_verification_passed,
            reported_sample_rate,
        );
    } else if let Some(route) = adc3_route.as_ref() {
        // A Full ADC3 route exposes a real source CUR. Reuse the activation
        // verifier, which performs no writes and checks the live source rate,
        // multiplier ratio, selector route and validity after SET_INTERFACE.
        // BADD's descriptor-defined fixed rate is not independent readback.
        if route.clock.is_some()
            && candidate.sync_type == SyncType::Asynchronous
            && candidate.feedback_endpoint.is_some()
            && candidate.usb_speed == Speed::High
            && candidate.service_interval_us > 125
        {
            match verify_adc3_capture_activation(
                &claimed_handle.handle,
                route,
                playback_format.sample_rate,
            ) {
                Ok(true) => post_alt_readback_hz = Some(playback_format.sample_rate),
                Ok(false) => log_warn!(
                    "[USB] ADC3 post-alt clock read-back is rate-unverified; no feedback inference"
                ),
                Err(error) => log_warn!(
                    "[USB] ADC3 post-alt clock readback unavailable for feedback inference: {}",
                    error
                ),
            }
        }
    }

    dev_eprintln!(
        "USB direct output opened '{}' requested {} Hz / {}-bit / {} ch, transport {} / {} ch / {}-byte subslot on endpoint 0x{:02x} (interface {}, alt {}, speed {:?})",
        state.device.product_name,
        playback_format.sample_rate,
        playback_format.bit_depth,
        playback_format.channels,
        format_tag_label(candidate.format_tag),
        candidate.channels,
        candidate.subslot_size,
        candidate.endpoint_address,
        candidate.interface_number,
        candidate.alt_setting,
        speed,
    );

    // A rate-set clock that reports Clock Valid = false cannot lock its PLL to
    // the requested carrier. The alt-setting switch above already happened, so
    // this is the post-switch state. DoP data is then clocked against this DAC's
    // free-running oscillator instead of the host's nominal packet timing; the
    // resulting beat shows up as slow, periodic chop (first after tens of
    // seconds, then every few seconds) that looks like a transport bug but is
    // really a clock-lock refusal. Linux validates the clock only while it
    // programs the rate, before SET_INTERFACE (clock.c:690-694,
    // endpoint.c:1525-1531); an invalid clock there already refused above
    // (CLK-2). Here a FALSE reading withdraws verification and goes through
    // the same admission gate as any other unverified clock (`clock_admission`).
    let post_switch_validity = clock.map(|clock| {
        let validity = active_clock_validity(&claimed_handle.handle, clock, uac2_choice);
        log_info!(
            "[clock-diag] Clock Validity after switch: clock={} iface={} validity={:?} rate={}Hz",
            clock.clock_id,
            clock.interface_number,
            validity,
            playback_format.sample_rate,
        );
        validity
    });
    // A SWAP_RATES read-back is never rate proof, on any clock path
    // (references/linux/sound/usb/clock.c:672-677), nor is a source read-back
    // behind a multiplier whose ratio is unknown (CLK-7, clock.c:434-439).
    if clock.is_some() && (swap_base_rates() || pass_through_clock) {
        clock_verification_passed = false;
    }
    // A full ADC3 route's evidence (its read-back after programming, after
    // the switch, and Clock Validity after the switch) goes through the same
    // gate; BADD has no Clock Source and keeps its descriptor proof.
    let adc3_clock = adc3_route.as_ref().filter(|route| route.clock.is_some());
    let (gate, downgrade_reason) = clock_admission(
        match adc3_clock {
            Some(route) => {
                let pass_through = adc3::adc3_has_pass_through(route);
                ClockEvidence {
                    is_uac1: false,
                    clock_present: true,
                    attempted: adc3_programmed,
                    succeeded: adc3_programmed,
                    verified: clock_verification_passed && !pass_through,
                    reported: reported_sample_rate,
                    requested: playback_format.sample_rate,
                    post_alt_mismatch: false,
                    multiplied: has_multiplier(route.choice.as_ref()),
                    pass_through,
                    dsd: playback_format.dsd_transport != DsdTransportMode::None
                        || route.native_dsd_profile().is_some(),
                }
            }
            None => ClockEvidence {
                is_uac1: candidate.is_uac1,
                clock_present: clock.is_some(),
                attempted: clock_control_attempted,
                succeeded: clock_control_succeeded,
                verified: clock_verification_passed,
                reported: reported_sample_rate,
                requested: playback_format.sample_rate,
                post_alt_mismatch,
                multiplied: multiplied_clock,
                pass_through: pass_through_clock,
                dsd: playback_format.dsd_transport != DsdTransportMode::None,
            },
        },
        post_switch_validity
            .as_ref()
            .or(adc3_post_switch_validity.as_ref()),
    );
    if let Some(reason) = downgrade_reason {
        post_alt_readback_hz = None;
        clock_verification_passed = false;
        unverified_clock_reason = Some(reason);
        log_warn!(
            "[clock-diag] Clock reports Clock Validity FALSE at {}Hz after the alternate switch; the stream is rate-unverified",
            playback_format.sample_rate,
        );
    }

    // Missing PCM clock evidence may use the explicit unverified-rate opt-in.
    // UAC1 positive mismatches and DSD still require exact live evidence.
    if gate != ClockGate::Verified && !programmed_vendor_rate {
        set_clock_verification(
            clock_control_attempted,
            clock_control_succeeded,
            false,
            reported_sample_rate,
        );
        if gate == ClockGate::Refused {
            let refusal = match downgrade_reason {
                Some(_) => format!(
                    "USB direct refused: clock reports Clock Validity FALSE at {}Hz after the alternate switch and an unverified clock is not admitted",
                    playback_format.sample_rate
                ),
                None => format!(
                    "USB direct refused: clock not verified at {}Hz (reported={:?}, SET succeeded={})",
                    playback_format.sample_rate, reported_sample_rate, clock_control_succeeded
                ),
            };
            set_last_error(Some(refusal.clone()));
            set_direct_mode_refusal_reason(Some(refusal.clone()));
            set_engine_state(EngineState::Error, Some(refusal));
            duplex::cleanup_claimed(
                claimed_handle,
                attachment.as_ref(),
                Some(candidate.interface_number),
                lock_requested,
            );
            return Err(Error::ClockUnverified {
                requested_hz: playback_format.sample_rate,
                reported_hz: reported_sample_rate.filter(|rate| *rate > 0),
            });
        }
        log_warn!("[USB] Clock unverified: admitted in the unverified tier; consider a device-specific readback quirk after hardware validation");
    }

    // Zero is an unusable reply, never a verified/requested frequency.
    if reported_sample_rate == Some(0) {
        reported_sample_rate = None;
    }
    if let Some(rate) = reported_sample_rate {
        if rate != playback_format.sample_rate && (!candidate.is_uac1 || rate > 0) {
            // Check if this device has the IgnoreInvalidSampleRate quirk.
            // Some DACs (e.g. Fosi DS2) always report 0Hz via GET_CUR even
            // when operating correctly at the requested rate.
            let ignore_invalid_rate = settings().ignore_invalid_sample_rate();

            if ignore_invalid_rate
                && !candidate.is_uac1
                && !multiplied_clock
                && playback_format.dsd_transport == DsdTransportMode::None
            {
                dev_eprintln!(
                    "[USB] DAC reported {}Hz (expected {}Hz) but IgnoreInvalidSampleRate quirk is active — continuing",
                    rate, playback_format.sample_rate,
                );
                reported_sample_rate = Some(playback_format.sample_rate);
            } else {
                let refusal = format!(
                    "USB direct refused: DAC clock mismatch (requested {}Hz, reported {}Hz)",
                    playback_format.sample_rate, rate,
                );
                dev_eprintln!("[USB] {}", refusal);
                set_last_error(Some(refusal.clone()));
                set_direct_mode_refusal_reason(Some(refusal.clone()));
                set_engine_state(EngineState::Error, Some(refusal.clone()));
                duplex::cleanup_claimed(
                    claimed_handle,
                    attachment.as_ref(),
                    Some(candidate.interface_number),
                    lock_requested,
                );
                return Err(Error::ClockUnverified {
                    requested_hz: playback_format.sample_rate,
                    reported_hz: Some(rate),
                });
            }
        }
    }

    let bytes_per_frame = candidate.subslot_size as usize * candidate.channels as usize;
    if bytes_per_frame == 0 {
        let refusal = format!(
            "USB direct refused: zero-size frame (subslot={}, channels={})",
            candidate.subslot_size, candidate.channels,
        );
        dev_eprintln!("[USB] {}", refusal);
        set_last_error(Some(refusal.clone()));
        set_direct_mode_refusal_reason(Some(refusal.clone()));
        duplex::cleanup_claimed(
            claimed_handle,
            attachment.as_ref(),
            Some(candidate.interface_number),
            lock_requested,
        );
        return Err(Error::Transfer(refusal));
    }

    dev_eprintln!("[USB] === PRE-STREAM VALIDATION ===");
    dev_eprintln!(
        "[USB]   requested_rate  = {}Hz",
        playback_format.sample_rate
    );
    dev_eprintln!(
        "[USB]   dac_reported    = {}Hz",
        reported_sample_rate.unwrap_or(0)
    );
    dev_eprintln!("[USB]   clock_verified  = {}", clock_verification_passed);
    dev_eprintln!("[USB]   bit_depth       = {}", playback_format.bit_depth);
    dev_eprintln!("[USB]   channels        = {}", playback_format.channels);
    dev_eprintln!("[USB]   subslot_size    = {} bytes", candidate.subslot_size);
    dev_eprintln!("[USB]   bytes_per_frame = {}", bytes_per_frame);
    dev_eprintln!(
        "[USB]   interval_us     = {}",
        candidate.service_interval_us
    );
    dev_eprintln!(
        "[USB]   max_packet_size = {} bytes",
        candidate.max_packet_bytes
    );
    dev_eprintln!("[USB] ============================");

    log_info!(
        "[USB] FINAL_STREAM_FORMAT: sample_rate_hz={} dac_reported_hz={:?} clock_verified={} \
         app_bit_depth={} transport_bit_resolution={} subslot_bytes={} channels={} \
         endpoint=0x{:02x} alt={} format_tag=0x{:04x} max_packet_bytes={}",
        playback_format.sample_rate,
        reported_sample_rate,
        clock_verification_passed,
        playback_format.bit_depth,
        candidate.bit_resolution,
        candidate.subslot_size,
        playback_format.channels,
        candidate.endpoint_address,
        candidate.alt_setting,
        candidate.format_tag,
        candidate.max_packet_bytes,
    );

    // Retain the exact selected route and raw root rate; never derive a
    // Clock Source from a wire cadence alone (UAC1, BADD and vendor PCM).
    let status_targets = (|| -> Result<Vec<audio_status::StreamStatusTarget>, Error> {
        let mut targets = Vec::new();
        if vendor_profile.is_none() {
            if candidate.is_uac1 {
                // Cached descriptor discovery is optional: missing or
                // ambiguous collection ownership leaves playback unchanged.
                if let Ok(config) = claimed_handle.handle.device().active_config_descriptor() {
                    let standard = config
                        .interfaces()
                        .flat_map(|i| i.descriptors())
                        .any(|alt| {
                            alt.interface_number() == candidate.interface_number
                                && alt.setting_number() == candidate.alt_setting
                                && alt.class_code() == USB_CLASS_AUDIO
                                && alt.sub_class_code() == USB_SUBCLASS_AUDIOSTREAMING
                                && scan::alsa_as_protocol(alt.protocol_code()) == 0
                        });
                    if let Some(control) =
                        uac1_status::collection_owner(&config, candidate.interface_number).filter(
                            |control| {
                                standard && claimed_handle.claimed_interfaces.contains(control)
                            },
                        )
                    {
                        targets.push(audio_status::StreamStatusTarget::uac1(
                            control,
                            candidate.interface_number,
                            candidate.alt_setting,
                            candidate.endpoint_address,
                            uac1_status_rate,
                            candidate.terminal_link,
                        ));
                    }
                }
            }
            if let Some((_, choice)) = clock_choice.as_ref().filter(|_| !candidate.is_uac1) {
                // AS status remains useful without frequency evidence, but a
                // nominal/ignored/fallback rate must never become a CUR claim.
                let proven_clock = if clock_verification_passed
                    && (if adc3_route.is_some() {
                        adc3_status_clock_proven
                    } else {
                        post_alt_readback_hz == Some(playback_format.sample_rate)
                    })
                    && choice.resolution == crate::clock_resolution::ClockResolution::Resolved
                {
                    let source_rate =
                        if let Some(route) = adc3_route.as_ref() {
                            route
                                .source_rate(playback_format.sample_rate)
                                .map_err(Error::Control)?
                        } else {
                            uac2_clock_ratio(Some(choice))
                                .map_err(Error::Control)?
                                .source_rate(playback_format.sample_rate)
                                .ok_or_else(|| {
                                    Error::Control(
                                "status watch cannot represent the exact playback root rate".into())
                                })?
                        };
                    Some((choice, source_rate))
                } else {
                    None
                };
                let protocol = if adc3_route.is_some() { 0x30 } else { 0x20 };
                let mut target = audio_status::StreamStatusTarget::new(
                    protocol,
                    choice.control_interface,
                    candidate.interface_number,
                    candidate.alt_setting,
                    proven_clock,
                );
                if let Some(route) = adc3_route.as_ref() {
                    for (interface, expected_mask) in route.active_format_expectations() {
                        target.add_adc3_active_format(interface, expected_mask);
                    }
                }
                target.add_data_endpoint(
                    candidate.interface_number,
                    candidate.alt_setting,
                    candidate.endpoint_address,
                );
                if let Some(source) = candidate.implicit_feedback {
                    target.add_data_endpoint(
                        source.interface_number,
                        source.alt_setting,
                        source.address,
                    );
                }
                targets.push(target);
                if let (Some(source), Some((_, root_rate))) =
                    (candidate.implicit_feedback, proven_clock)
                {
                    let peer = if let Some(route) = adc3_route.as_ref() {
                        route.implicit_status_route().and_then(|peer| {
                            peer.choice.as_ref().map(|choice| {
                                (
                                    choice.clone(),
                                    peer.source_rate(playback_format.sample_rate),
                                )
                            })
                        })
                    } else {
                        claimed_handle
                            .handle
                            .device()
                            .active_config_descriptor()
                            .ok()
                            .and_then(|config| {
                                let terminal = config
                                    .interfaces()
                                    .flat_map(|i| i.descriptors())
                                    .find(|alt| {
                                        alt.interface_number() == source.interface_number
                                            && alt.setting_number() == source.alt_setting
                                    })
                                    .and_then(|alt| parse_android_streaming_interface_format(&alt))
                                    .and_then(|format| format.terminal_link);
                                strict_implicit_clock(
                                    &config,
                                    &claimed_handle.handle,
                                    choice.control_interface,
                                    terminal,
                                )
                                .map(|peer| {
                                    let rate = uac2_clock_ratio(Some(&peer)).and_then(|ratio| {
                                        ratio.source_rate(playback_format.sample_rate).ok_or_else(
                                            || "implicit status root rate is not exact".into(),
                                        )
                                    });
                                    (peer, rate)
                                })
                            })
                    };
                    if let Some((peer, Ok(peer_rate))) = peer {
                        if peer.control_interface == choice.control_interface
                            && peer.source_id == choice.source_id
                            && peer_rate == root_rate
                        {
                            targets.push(audio_status::StreamStatusTarget::new(
                                protocol,
                                peer.control_interface,
                                source.interface_number,
                                source.alt_setting,
                                Some((&peer, peer_rate)),
                            ));
                        }
                    }
                }
            }
        }
        if let Some(capture) = attachment.as_ref() {
            if let Some(target) = capture_stream::status_target(
                &claimed_handle,
                &capture.endpoint,
                capture.rate_verified(),
            )? {
                targets.push(target);
            }
        }
        Ok(targets)
    })();
    let status_targets = match status_targets {
        Ok(targets) => targets,
        Err(error) => {
            duplex::cleanup_claimed(
                claimed_handle,
                attachment.as_ref(),
                Some(candidate.interface_number),
                lock_requested,
            );
            return Err(error);
        }
    };

    // Resolve only the selected standard endpoint after its exact alternate
    // has been established. Vendor routes and asynchronous pacing keep their
    // separate bootstrap/feedback contracts.
    let lock_delay = if vendor_profile.is_none()
        && matches!(
            candidate.sync_type,
            SyncType::Synchronous | SyncType::Adaptive
        ) {
        match endpoint_lock::selected_delay(
            &claimed_handle,
            candidate.interface_number,
            candidate.alt_setting,
            candidate.endpoint_address,
            playback_format.dsd_transport != DsdTransportMode::Native,
        )
        .or_control()
        {
            Ok(delay) => delay,
            Err(error) => {
                duplex::cleanup_claimed(
                    claimed_handle,
                    attachment.as_ref(),
                    Some(candidate.interface_number),
                    lock_requested,
                );
                return Err(error);
            }
        }
    } else {
        None
    };

    set_last_error(None);
    set_direct_mode_refusal_reason(None);
    let unsynchronized_async = candidate.sync_type == SyncType::Asynchronous
        && candidate.feedback_endpoint.is_none()
        && candidate.implicit_feedback.is_none();
    if unsynchronized_async {
        let admission = if settings().allow_unsynchronized_async() {
            "explicit allow_unsynchronized_async"
        } else {
            "full-speed UAC1 default policy"
        };
        log_warn!(
            "[USB] Streaming an asynchronous endpoint without feedback at the nominal rate ({admission}); device FIFO timing is unobserved and the stream is not bit-perfect"
        );
    }
    set_unsynchronized_async(unsynchronized_async);
    let pcm_truncated = playback_format.dsd_transport == DsdTransportMode::None
        && !playback_format.is_dop
        && candidate.bit_resolution < playback_format.bit_depth;
    if pcm_truncated {
        log_warn!(
            "[USB] Alternate {} has {} significant bits for a {}-bit request; the low bits are dropped and the stream is not bit-perfect",
            candidate.alt_setting,
            candidate.bit_resolution,
            playback_format.bit_depth
        );
    }
    set_pcm_truncated(pcm_truncated);
    set_stream_active(true);
    set_engine_state(EngineState::UsbReady, None);
    set_software_volume_active(false);
    let channels = playback_format.channels as usize;
    let compatibility_admissions = CompatibilityAdmissions::new(
        unsynchronized_async,
        // Vendor-rate programming has its own cadence proof and wire protocol;
        // its ACK is never a standard frequency SET/GET_CUR fallback.
        clock_control_attempted && !programmed_vendor_rate,
        clock_control_succeeded,
        clock_verification_passed,
        reported_sample_rate,
    )
    .with_unverified_clock_reason(unverified_clock_reason.or_else(|| {
        // CLK2-3: no SET was sent, so the acknowledged-SET tier does not name it.
        (uac1_without_ep_general && !clock_control_attempted)
            .then_some(NO_EP_GENERAL_UNVERIFIED_REASON)
            .or_else(|| {
                (swap_base_rates() && clock.is_some() && !clock_verification_passed)
                    .then_some(SWAP_RATES_UNVERIFIED_REASON)
                    .or_else(|| {
                        // CLK-7: an exact read-back behind a pass-through multiplier
                        // (UAC2 or ADC3) is admitted unverified; say so.
                        ((clock.is_some() && pass_through_clock)
                            || adc3_route.as_ref().is_some_and(adc3::adc3_has_pass_through))
                        .then_some(PASS_THROUGH_UNVERIFIED_REASON)
                    })
            })
    }));
    let runtime_stats = Arc::new(
        RuntimeStats::new(
            effective_ring_rate(&playback_format),
            channels,
            config.buffer_capacity_ms as usize,
            config.buffer_target_ms as usize,
            config.start_threshold_ms as usize,
            config.processing_buffer_target_ms as usize,
        )
        .with_feedback_trace(config.capture_feedback_trace),
    );
    if let Some(trace) = runtime_stats.feedback_trace.as_ref() {
        let suggestions: Vec<_> = state
            .unreadable_clocks
            .lock()
            .iter()
            .map(|(key, strikes)| (*key, *strikes))
            .collect();
        trace.record_clock_readback_suggestions(suggestions);
    }
    runtime_stats
        .implicit_feedback
        .store(candidate.implicit_feedback.is_some(), Ordering::Release);
    runtime_stats.feedback_required.store(
        candidate.implicit_feedback.is_some()
            || (candidate.sync_type == SyncType::Asynchronous
                && candidate.feedback_endpoint.is_some()),
        Ordering::Release,
    );
    set_runtime_stats(Some(Arc::clone(&runtime_stats)));
    let pcm_buffer = Arc::new(Mutex::new(PcmRing::new(
        runtime_stats.buffer_capacity_samples,
        channels,
    )));
    let shared = Arc::new(StreamShared::new(
        pcm_buffer,
        runtime_stats,
        events,
        playback_format,
        candidate.subslot_size,
    ));
    let stop = Arc::new(AtomicBool::new(false));

    let reader_attachment = attachment.clone();
    let usb_stop = Arc::clone(&stop);
    let usb_shared = Arc::clone(&shared);
    let backend_product_name = state.device.product_name.clone();
    let backend_endpoint_address = candidate.endpoint_address;
    let backend_interface_number = candidate.interface_number;
    let backend_alt_setting = candidate.alt_setting;
    let output_session = Arc::clone(session);
    let realtime_priority = config.realtime_priority;
    // Publish before spawning: the output thread can fail immediately and must
    // not have its error state overwritten by the caller.
    set_engine_state(EngineState::Streaming, None);
    // QUIRK_FLAG_FORCE_IFACE_RESET (usbaudio.h:215-217): what a flush that
    // stops the OUT endpoint sends before resubmitting.
    let iface_reset = settings()
        .force_interface_reset()
        .then_some(InterfaceResetPlan {
            interface: candidate.interface_number,
            alternate: candidate.alt_setting,
            uac1_rate: uac1_rate_replay,
            pitch: pitch_replay,
        });
    let stream_usb_owner = StreamUsbOwner::new(claimed_handle, lock_requested, attachment.clone());
    let worker_context = context::current();
    let thread_handle = match thread::Builder::new()
        .name("usbdac-output".to_string())
        .spawn(move || {
            let _owner_scope = worker_context.enter();
            // Keep the interfaces alive until the loop and its USB handles are done.
            let _capture_retirement = attachment
                .as_ref()
                .map(|capture| capture.retirement_guard());
            let _session = output_session;
            if realtime_priority && crate::priority::raise_audio_priority().is_err() {
                dev_eprintln!("[AudioSched] Output thread running without SCHED_FIFO");
            }
            let panic_shared = Arc::clone(&usb_shared);
            let panic_stop = Arc::clone(&usb_stop);
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                run_usb_output_loop(
                    stream_usb_owner,
                    candidate,
                    state,
                    usb_shared,
                    usb_stop,
                    attachment,
                    post_alt_readback_hz,
                    status_targets,
                    lock_delay,
                    compatibility_admissions,
                    iface_reset,
                );
            }));
            if let Err(payload) = result {
                panic_stop.store(true, Ordering::Release);
                let message = format!(
                    "USB output thread panicked: {}",
                    panic_payload_message(payload.as_ref())
                );
                log_error!("{}", message);
                set_last_error(Some(message.clone()));
                set_engine_state(EngineState::Error, Some(message.clone()));
                panic_shared.fail(Error::Transfer(message));
                set_stream_active(false);
                set_runtime_stats(None);
                set_usb_stream_stable(false);
            }
        }) {
        Ok(handle) => handle,
        Err(error) => {
            set_stream_active(false);
            set_runtime_stats(None);
            set_engine_state(
                EngineState::Error,
                Some(format!("Failed to spawn the USB output thread: {}", error)),
            );
            return Err(Error::Transfer(format!(
                "Failed to spawn the USB output thread: {}",
                error
            )));
        }
    };

    let dsd_transport_label = match playback_format.dsd_transport {
        DsdTransportMode::Native => "Native",
        DsdTransportMode::DoP => "DoP",
        DsdTransportMode::None => "None",
    };
    log_info!(
        "[USB] Streaming started device='{}' requested={}Hz effective={}Hz endpoint=0x{:02x} interface={} alt={} dsd_transport={}",
        backend_product_name,
        requested_playback_format.sample_rate,
        playback_format.sample_rate,
        backend_endpoint_address,
        backend_interface_number,
        backend_alt_setting,
        dsd_transport_label,
    );
    let capture_handle = reader_attachment
        .as_ref()
        .map(|capture| capture.reader(Arc::clone(&stop)));
    Ok(StreamHandle {
        usb_handle_identity,
        stop,
        thread: Some(thread_handle),
        shared,
        capture: capture_handle,
    })
}

/// The alternate settings the DAC offers, for error reports.
pub(super) fn offered_alt_settings() -> Vec<crate::capabilities::AltSetting> {
    SESSION_STATE
        .lock()
        .as_ref()
        .and_then(|state| state.capability_model.as_ref())
        .map(|model| model.alt_settings.clone())
        .unwrap_or_default()
}

#[cfg(test)]
mod post_alt_tests {
    use super::post_alt_rate_evidence;

    #[test]
    fn active_epoch_requires_a_fresh_cur_and_retries_only_a_mismatch() {
        let stale_pre_alt = Some(48_000);
        let mut reads = 0;
        let failed = post_alt_rate_evidence(
            48_000,
            true,
            || {
                reads += 1;
                None
            },
            || panic!("no retry on unreadable CUR"),
        );
        assert_eq!(stale_pre_alt, Some(48_000));
        assert_eq!(failed, (None, false, false));
        assert_eq!(reads, 1);
        assert_eq!(
            post_alt_rate_evidence(
                48_000,
                true,
                || Some(48_000),
                || panic!("no retry on exact CUR")
            ),
            (Some(48_000), false, true)
        );
        assert_eq!(
            post_alt_rate_evidence(48_000, true, || Some(44_100), || (None, false)),
            (Some(44_100), true, false)
        );
        assert_eq!(
            post_alt_rate_evidence(48_000, true, || Some(44_100), || (Some(48_000), true)),
            (Some(48_000), false, true)
        );
    }
}

#[cfg(test)]
mod active_validity_tests {
    use super::*;
    use crate::{DacConfig, DeviceInfo, QuirkOverride};

    fn with_config<T>(config: DacConfig, body: impl FnOnce() -> T) -> T {
        let context = super::super::context::SessionContext::unregistered();
        let _entered = context.enter();
        crate::settings::install(crate::settings::Settings::for_device(
            config,
            &DeviceInfo::new(1, 2, "test DAC"),
        ));
        body()
    }

    /// A FullControl PCM stream whose rate was set and read back exactly.
    fn verified_pcm() -> ClockEvidence {
        ClockEvidence {
            is_uac1: false,
            clock_present: true,
            attempted: true,
            succeeded: true,
            verified: true,
            reported: Some(48_000),
            requested: 48_000,
            post_alt_mismatch: false,
            multiplied: false,
            pass_through: false,
            dsd: false,
        }
    }

    // A post-switch FALSE goes through the same gate as any unverified clock:
    // refused when a verified rate is required (the default), for DSD/DoP, a
    // multiplied clock or Quirk::RequireVerifiedRate; admitted otherwise.
    #[test]
    fn a_pass_through_multiplier_is_never_verified_and_needs_the_hosts_opt_out() {
        // CLK-7: Linux passes the rate through a multiplier with no ratio
        // controls (clock.c:434-439); an exact source read-back proves no
        // wire rate, so it is refused by default, like any multiplied clock
        // without exact evidence, and rate-unverified under
        // require_verified_rate = false.
        let pass_through = ClockEvidence {
            multiplied: true,
            pass_through: true,
            ..verified_pcm()
        };
        with_config(DacConfig::default(), || {
            assert_eq!(rate_gate(&pass_through, false), ClockGate::Refused);
            assert_eq!(
                clock_admission(pass_through, Some(&ProgrammedClockValidity::Valid)).0,
                ClockGate::Refused
            );
        });
        // An acknowledged SET alone (unusable read-back) is not admitted by
        // AllowUnusableAfterSuccessfulSet or SkipClockValidation: those
        // waive a read-back, not an unknown ratio.
        let policy = DacConfig {
            clock_readback_policy:
                crate::config::ClockReadbackPolicy::AllowUnusableAfterSuccessfulSet,
            ..DacConfig::default()
        };
        with_config(policy, || {
            let unread = ClockEvidence {
                reported: None,
                verified: false,
                ..pass_through
            };
            assert_eq!(rate_gate(&unread, false), ClockGate::Refused);
        });
        let lenient = DacConfig {
            require_verified_rate: false,
            ..DacConfig::default()
        };
        with_config(lenient.clone(), || {
            assert_eq!(rate_gate(&pass_through, false), ClockGate::Unverified);
            let unread = ClockEvidence {
                reported: None,
                verified: false,
                ..pass_through
            };
            assert_eq!(rate_gate(&unread, false), ClockGate::Unverified);
            // A source already at the rate, read back, with no SET sent.
            let unset = ClockEvidence {
                attempted: false,
                succeeded: false,
                ..pass_through
            };
            assert_eq!(rate_gate(&unset, false), ClockGate::Unverified);
            assert_eq!(
                clock_admission(pass_through, Some(&ProgrammedClockValidity::Invalid)).0,
                ClockGate::Unverified
            );
            for refused in [
                ClockEvidence {
                    succeeded: false,
                    ..pass_through
                },
                ClockEvidence {
                    reported: Some(44_100),
                    verified: false,
                    ..pass_through
                },
                ClockEvidence {
                    post_alt_mismatch: true,
                    ..pass_through
                },
                ClockEvidence {
                    dsd: true,
                    ..pass_through
                },
                ClockEvidence {
                    attempted: false,
                    succeeded: false,
                    reported: None,
                    verified: false,
                    ..pass_through
                },
            ] {
                assert_eq!(
                    rate_gate(&refused, false),
                    ClockGate::Refused,
                    "{refused:?}"
                );
            }
        });
        let quirk = DacConfig {
            quirks: vec![QuirkOverride {
                vendor_id: 1,
                product_id: 2,
                name_contains: None,
                quirks: vec![crate::Quirk::RequireVerifiedRate],
            }],
            ..lenient
        };
        with_config(quirk, || {
            assert_eq!(rate_gate(&pass_through, false), ClockGate::Refused);
        });
    }

    #[test]
    fn invalid_after_switch_is_gated_like_any_unverified_clock() {
        let invalid = Some(&ProgrammedClockValidity::Invalid);
        let reason = Some(INVALID_AFTER_SWITCH_REASON);
        with_config(DacConfig::default(), || {
            assert_eq!(
                clock_admission(verified_pcm(), invalid),
                (ClockGate::Refused, reason)
            );
            assert_eq!(
                clock_admission(verified_pcm(), Some(&ProgrammedClockValidity::Valid)),
                (ClockGate::Verified, None)
            );
        });
        let lenient = DacConfig {
            require_verified_rate: false,
            ..DacConfig::default()
        };
        with_config(lenient.clone(), || {
            assert_eq!(
                clock_admission(verified_pcm(), invalid),
                (ClockGate::Unverified, reason)
            );
            let dop = ClockEvidence {
                dsd: true,
                ..verified_pcm()
            };
            assert_eq!(clock_admission(dop, invalid).0, ClockGate::Refused);
            let multiplied = ClockEvidence {
                multiplied: true,
                ..verified_pcm()
            };
            assert_eq!(clock_admission(multiplied, invalid).0, ClockGate::Refused);
        });
        let quirk = DacConfig {
            quirks: vec![QuirkOverride {
                vendor_id: 1,
                product_id: 2,
                name_contains: None,
                quirks: vec![crate::Quirk::RequireVerifiedRate],
            }],
            ..lenient
        };
        with_config(quirk, || {
            assert_eq!(
                clock_admission(verified_pcm(), invalid).0,
                ClockGate::Refused
            );
        });
    }

    // SkipClockValidation keeps ignoring Clock Validity after the switch, as
    // before Task 2: no refusal under the default require_verified_rate, and
    // the stream is never claimed verified on that reading.
    #[test]
    fn skip_clock_validation_ignores_a_post_switch_false() {
        let invalid = Some(&ProgrammedClockValidity::Invalid);
        let skip = DacConfig {
            quirks: vec![QuirkOverride {
                vendor_id: 1,
                product_id: 2,
                name_contains: None,
                quirks: vec![crate::Quirk::SkipClockValidation],
            }],
            ..DacConfig::default()
        };
        with_config(skip, || {
            assert!(settings().require_verified_rate());
            // A rate that did read back: downgraded, not refused.
            assert_eq!(
                clock_admission(verified_pcm(), invalid),
                (ClockGate::Unverified, Some(INVALID_AFTER_SWITCH_REASON))
            );
            // Fosi DS2 shape: acknowledged SET, unusable read-back.
            let fosi = ClockEvidence {
                verified: false,
                reported: None,
                ..verified_pcm()
            };
            assert_eq!(clock_admission(fosi, invalid).0, ClockGate::Unverified);
            // DSD/DoP and multiplied clocks stay refused, as the quirk's
            // readback skip never covered them.
            let dop = ClockEvidence {
                dsd: true,
                ..verified_pcm()
            };
            assert_eq!(clock_admission(dop, invalid).0, ClockGate::Refused);
        });
    }

    // Linux validates only while programming, before SET_INTERFACE
    // (clock.c:690-694, endpoint.c:1525-1531): after the switch a FALSE
    // reading withdraws the rate proof (never verified) and names the reason.
    // Whether that stream is then refused or admitted rate-unverified is
    // `clock_admission`'s call (refused under the default
    // require_verified_rate, for DSD/DoP, multiplied clocks and the
    // RequireVerifiedRate quirk; see the admission tests above).
    #[test]
    fn invalid_clock_after_the_switch_withdraws_the_rate_proof() {
        assert_eq!(
            active_validity_evidence(&ProgrammedClockValidity::Invalid, true),
            (false, Some(INVALID_AFTER_SWITCH_REASON))
        );
        assert_eq!(
            active_validity_evidence(&ProgrammedClockValidity::Invalid, false),
            (false, Some(INVALID_AFTER_SWITCH_REASON))
        );
        for kept in [
            ProgrammedClockValidity::Valid,
            ProgrammedClockValidity::AssumedValid,
            ProgrammedClockValidity::Unreported,
            ProgrammedClockValidity::Unavailable("stall".into()),
        ] {
            assert_eq!(active_validity_evidence(&kept, true), (true, None));
            assert_eq!(active_validity_evidence(&kept, false), (false, None));
        }
    }
}

#[cfg(test)]
mod get_sample_rate_default_tests {
    use super::*;
    use crate::{DacConfig, DeviceInfo};

    // LIFE-1: AudioQuest DragonFly 21b4:0081 carries GET_SAMPLE_RATE
    // (quirks.c:2799-2800), so Linux never reads its rate (clock.c:495-498).
    // Under the default config the acknowledged UAC1 SET opens in the
    // unverified-clock tier, never Verified, even with require_verified_rate.
    #[test]
    fn a_get_sample_rate_uac1_stream_opens_unverified_by_default() {
        let context = super::super::context::SessionContext::unregistered();
        let _entered = context.enter();
        let config = DacConfig::default();
        assert!(config.require_verified_rate);
        crate::settings::install(crate::settings::Settings::for_device(
            config,
            &DeviceInfo::new(0x21b4, 0x0081, "DragonFly"),
        ));
        crate::settings::install_descriptor_identity(0x21b4, 0x0081, 0x0100);
        // The read-back was skipped: acknowledged SET, nothing reported.
        let skipped = ClockEvidence {
            is_uac1: true,
            clock_present: false,
            attempted: true,
            succeeded: true,
            verified: false,
            reported: None,
            requested: 44_100,
            post_alt_mismatch: false,
            multiplied: false,
            pass_through: false,
            dsd: false,
        };
        assert_eq!(rate_gate(&skipped, false), ClockGate::Unverified);
        for refused in [
            ClockEvidence {
                dsd: true,
                ..skipped
            },
            ClockEvidence {
                succeeded: false,
                ..skipped
            },
        ] {
            assert_eq!(rate_gate(&refused, false), ClockGate::Refused);
        }
    }

    // CLK2-3 (whole-Low-wave review, Minor 2): a UAC1 endpoint without an
    // EP_GENERAL record gets no rate SET (Linux, clock.c:479-480) and is
    // never verified without a read-back (`uac1_playback_rate_verified`).
    // Its evidence (nothing attempted, nothing read) goes through the gate:
    // refused under the default require_verified_rate, rate-unverified with
    // the host's opt-out, never Verified.
    #[test]
    fn a_uac1_endpoint_without_ep_general_is_rate_unverified() {
        let context = super::super::context::SessionContext::unregistered();
        let _entered = context.enter();
        let evidence = ClockEvidence {
            is_uac1: true,
            clock_present: false,
            attempted: false,
            succeeded: false,
            verified: false,
            reported: None,
            requested: 48_000,
            post_alt_mismatch: false,
            multiplied: false,
            pass_through: false,
            dsd: false,
        };
        for (require_verified_rate, gate) in
            [(true, ClockGate::Refused), (false, ClockGate::Unverified)]
        {
            crate::settings::install(crate::settings::Settings::for_device(
                DacConfig {
                    require_verified_rate,
                    ..DacConfig::default()
                },
                &DeviceInfo::new(0x1234, 0x5678, "UAC1 DAC"),
            ));
            assert_eq!(rate_gate(&evidence, false), gate);
        }
    }

    /// The endpoint the fake device answers for: SET_CUR is acknowledged,
    /// every GET_CUR is recorded (and would report the request).
    struct FakeUac1Endpoint {
        sets: Vec<u32>,
        gets: usize,
    }

    impl Uac1EndpointRateIo for FakeUac1Endpoint {
        fn set_rate(&mut self, rate: u32) -> Result<(), String> {
            self.sets.push(rate);
            Ok(())
        }
        fn get_rate(&mut self) -> Result<u32, String> {
            self.gets += 1;
            Ok(*self.sets.last().unwrap_or(&0))
        }
    }

    // Final review, item 7 (LIFE-1): the open's UAC1 rate step against a fake
    // endpoint, under the default config, for a GET_SAMPLE_RATE row (DragonFly
    // 21b4:0081, quirks.c:2799-2800). Linux never reads such a rate
    // (clock.c:495-498): no GET_CUR is sent, the stream is admitted, and the
    // session reports the clock unverified, so it is never bit-perfect.
    #[test]
    fn a_get_sample_rate_uac1_open_sends_no_get_cur_and_reports_the_clock_unverified() {
        let _serial = super::super::session::PAYLOAD_LATCH_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let context = super::super::context::SessionContext::unregistered();
        let _entered = context.enter();
        crate::settings::install(crate::settings::Settings::for_device(
            DacConfig::default(),
            &DeviceInfo::new(0x21b4, 0x0081, "DragonFly"),
        ));
        crate::settings::install_descriptor_identity(0x21b4, 0x0081, 0x0100);
        let _session = super::super::session::TestSession::install();
        let rate = 44_100;
        let profile = Uac1PlaybackRateProfile {
            sampling_control: Some(true),
            fixed_at_request: false,
            host_paced_at_request: false,
            ep_general: true,
        };

        let mut endpoint = FakeUac1Endpoint {
            sets: Vec::new(),
            gets: 0,
        };
        let evidence = program_uac1_playback_rate(&mut endpoint, rate).unwrap();
        assert_eq!(endpoint.sets, vec![rate], "the rate is set");
        assert_eq!(endpoint.gets, 0, "no GET_CUR sampling-frequency request");
        assert_eq!(
            evidence,
            Uac1RateEvidence {
                attempted: true,
                succeeded: true,
                reported: None,
            }
        );

        // The rest of the open's UAC1 clock path, as start_stream runs it.
        let verified = uac1_playback_rate_verified(rate, evidence.reported, profile, true);
        assert!(!verified);
        set_clock_verification(
            evidence.attempted,
            evidence.succeeded,
            verified,
            evidence.reported,
        );
        let (gate, reason) = clock_admission(
            ClockEvidence {
                is_uac1: true,
                clock_present: false,
                attempted: evidence.attempted,
                succeeded: evidence.succeeded,
                verified,
                reported: evidence.reported,
                requested: rate,
                post_alt_mismatch: false,
                multiplied: false,
                pass_through: false,
                dsd: false,
            },
            None,
        );
        assert_eq!((gate, reason), (ClockGate::Unverified, None), "it opens");
        set_clock_verification(
            evidence.attempted,
            evidence.succeeded,
            false,
            evidence.reported,
        );
        assert_eq!(
            super::super::session::current_bit_perfect_blocker(),
            Some(crate::stream::BitPerfectBlocker::ClockUnverified)
        );

        // A device without the row is still read back, and an exact read-back
        // still verifies (the step itself skips nothing else).
        crate::settings::install(crate::settings::Settings::for_device(
            DacConfig::default(),
            &DeviceInfo::new(0x1209, 0x0001, "plain"),
        ));
        crate::settings::install_descriptor_identity(0x1209, 0x0001, 0x0100);
        let mut plain = FakeUac1Endpoint {
            sets: Vec::new(),
            gets: 0,
        };
        let evidence = program_uac1_playback_rate(&mut plain, rate).unwrap();
        assert_eq!((plain.sets.len(), plain.gets), (1, 1));
        assert_eq!(evidence.reported, Some(rate));
        assert!(uac1_playback_rate_verified(
            rate,
            evidence.reported,
            profile,
            true
        ));
    }
}
