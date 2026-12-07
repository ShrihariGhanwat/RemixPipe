//! A capture attachment to the playback worker, never a second USB event owner.
use super::capture_stream::{CaptureEndpoint, CaptureHandle};
use super::*;
use crate::capture::{CapturePacket, CaptureRequest};
use crate::clock_resolution::ClockResolution;
use crate::error::OrControl;
use std::collections::VecDeque;

pub(super) struct Attachment {
    pub(super) endpoint: CaptureEndpoint,
    pub(super) shared_implicit: bool,
    owned: Arc<capture_stream::CaptureSpsc>,
    error: Arc<Mutex<Option<Error>>>,
    retired: Arc<AtomicBool>,
    independent: AtomicBool,
    isolated_failure: Arc<AtomicBool>,
    capture_retired: Arc<AtomicBool>,
    deferred: Arc<capture_stream::DeferredCapture>,
    /// A distinct capture source this attachment programmed: its clock, its
    /// raw original, the target, and whether the target went through the
    /// SWAP_RATES writer (then hand-back writes the raw original back
    /// without comparing read-backs).
    original_rate: Mutex<Option<(ClockChoice, u32, u32, bool)>>,
    uac1_rate: Mutex<Option<Uac1DuplexRate>>,
    rate_uncertain: AtomicBool,
    /// The capture rate was read back, or descriptors or the live rate proof
    /// fix it. False until configured, and in the rate-unverified tier.
    rate_verified: AtomicBool,
    retry_endpoints: Vec<CaptureEndpoint>,
    capacity: usize,
    lock_delay: Option<endpoint_lock::LockDelay>,
}

#[derive(Clone)]
struct Uac1EndpointRate {
    interface: u8,
    address: u8,
    /// `None` when the rate cannot be read (a GET_SAMPLE_RATE row, or a
    /// stalled GET_CUR the unverified tier admits): it is never handed back.
    original: Option<u32>,
    target: u32,
    observed: Option<u32>,
    may_have_changed: bool,
}

#[derive(Clone)]
struct Uac1DuplexRate {
    playback: IsoStreamCandidate,
    expected: crate::StreamFormat,
    endpoints: Vec<Uac1EndpointRate>,
    // A SET_CUR may change either endpoint in the same function, even when
    // it fails or the other endpoint did not need an explicit write.
    mutated: bool,
    playback_owner: u8,
    shared_function: bool,
}

fn uac1_pair_rates(
    output_owner: u8,
    input_owner: u8,
    output: u32,
    input: u32,
) -> Result<(), Error> {
    if output_owner == input_owner && output != input {
        return Err(Error::Unsupported {
            reason: "UAC1 duplex in one audio function requires equal rates".into(),
            offered: vec![],
        });
    }
    Ok(())
}

/// One UAC1 endpoint's rate evidence: its SET_CUR and its final GET_CUR.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Uac1SetEvidence {
    attempted: bool,
    succeeded: bool,
    reported: Option<u32>,
}

/// The original rate of a UAC1 duplex endpoint, read before any write so a
/// failed setup or the close can hand it back.
///
/// Linux never needs it: it does not hand UAC1 rates back, skips the read
/// for GET_SAMPLE_RATE devices and treats a failed read as advisory
/// (references/linux/sound/usb/clock.c:495-525, set_sample_rate_v1). An
/// unreadable rate is `None` (never handed back, the endpoint keeps the
/// target, as under Linux) only where the playback open's gate would admit
/// an acknowledged SET with no read-back; otherwise the pair refuses before
/// any write, as before.
fn uac1_duplex_original_rate(read: Result<u32, Error>) -> Result<Option<u32>, Error> {
    match read {
        Ok(rate) => Ok(Some(rate)),
        Err(Error::DeviceLost) => Err(Error::DeviceLost),
        Err(error) => {
            let admissible = capture_stream::uac1_endpoint_rate_gate(true, true, None, 0, false)
                != stream_open::ClockGate::Refused;
            if admissible {
                Ok(None)
            } else {
                Err(error)
            }
        }
    }
}

/// A rate GET_CUR after the writes: an unusable read is evidence for the
/// gate, not an error.
fn uac1_duplex_final_rate(read: Result<u32, Error>) -> Result<Option<u32>, Error> {
    match read {
        Ok(rate) => Ok(Some(rate)),
        Err(Error::DeviceLost) => Err(Error::DeviceLost),
        Err(_) => Ok(None),
    }
}

/// Admission of both UAC1 duplex endpoint rates after the writes, each
/// through the playback open's gate (`capture_stream::uac1_endpoint_rate_gate`,
/// `stream_open::rate_gate`). `Ok` is whether the capture rate is verified;
/// the playback side reports its own tier from the same evidence. A failed
/// SET without an exact read-back and a different positive rate refuse in
/// either direction (CAP-1; clock.c:485-493 for the SET).
fn uac1_duplex_admission(
    profile: Uac1PlaybackRateProfile,
    output_rate: u32,
    output: Uac1SetEvidence,
    input_control: bool,
    input_rate: u32,
    input: Uac1SetEvidence,
) -> Result<bool, Error> {
    let refused = |requested_hz, reported: Option<u32>| Error::ClockUnverified {
        requested_hz,
        reported_hz: reported.filter(|rate| *rate > 0),
    };
    let output_verified = uac1_playback_rate_verified(output_rate, output.reported, profile, true);
    if capture_stream::uac1_endpoint_rate_gate(
        output.attempted,
        output.succeeded,
        output.reported,
        output_rate,
        output_verified,
    ) == stream_open::ClockGate::Refused
    {
        return Err(refused(output_rate, output.reported));
    }
    if !input_control {
        // A fixed descriptor rate, or the live rate proof before any frame
        // is published (`capture_rate`); there is no endpoint control to read.
        return if input.reported.is_some_and(|rate| rate != input_rate) {
            Err(refused(input_rate, input.reported))
        } else {
            Ok(true)
        };
    }
    match capture_stream::uac1_endpoint_rate_gate(
        input.attempted,
        input.succeeded,
        input.reported,
        input_rate,
        input.reported == Some(input_rate),
    ) {
        stream_open::ClockGate::Verified => Ok(true),
        stream_open::ClockGate::Unverified => Ok(false),
        stream_open::ClockGate::Refused => Err(refused(input_rate, input.reported)),
    }
}

fn uac1_endpoint_owned(endpoint: &Uac1EndpointRate, current: u32) -> bool {
    endpoint
        .original
        .is_some_and(|original| uac1_restore_owned(original, endpoint.target, current))
        || endpoint.observed == Some(current)
}

fn uac1_restore_owned(original: u32, target: u32, current: u32) -> bool {
    current == original || current == target
}

fn uac1_pair_profile(
    claimed: &ClaimedHandle,
    playback: &IsoStreamCandidate,
    expected: &crate::StreamFormat,
    endpoint: &CaptureEndpoint,
) -> Result<(Uac1PlaybackRateProfile, bool, u8), Error> {
    if !playback.is_uac1
        || endpoint.protocol != 0
        || expected.clock.is_some()
        || expected.encoding != crate::Encoding::Pcm
        || playback.format_tag != 1
        || playback.native_dsd.is_some()
        || endpoint.vendor_pcm.is_some()
        || endpoint.adc3_route.is_some()
        || playback.implicit_feedback.is_some()
        || validate_alternates(playback, endpoint)?
    {
        return Err(Error::Unsupported {
            reason: "duplex UAC1 requires independent standard PCM AudioStreaming alternates"
                .into(),
            offered: vec![],
        });
    }
    if endpoint.feedforward().is_some() && settings().disable_feedback() {
        return Err(Error::Unsupported {
            reason: "adaptive UAC1 duplex capture requires feedforward timing".into(),
            offered: vec![],
        });
    }
    let owner =
        capture_stream::uac1_duplex_owners(claimed, playback, endpoint, expected.sample_rate)?;
    uac1_pair_rates(
        owner,
        endpoint.control,
        expected.sample_rate,
        endpoint.format.sample_rate(),
    )?;
    let profile = uac1_playback_rate_profile(claimed, playback, expected.sample_rate)
        .map_err(Error::Control)?;
    if profile.sampling_control != Some(true)
        && !uac1_playback_rate_verified(expected.sample_rate, None, profile, true)
    {
        return Err(Error::Unsupported { reason: "UAC1 duplex OUT has neither explicit rate control nor a fixed or host-paced rate contract".into(), offered: vec![] });
    }
    let input_control = capture_stream::uac1_capture_sampling_control(endpoint)?;
    Ok((profile, input_control, owner))
}

/// Equality of rates is insufficient to establish independent clock ownership.
fn clock_pair(
    playback: Option<&ClockChoice>,
    capture: Option<&ClockChoice>,
    playback_source_rate: u32,
    capture_source_rate: u32,
) -> Result<(), Error> {
    use crate::clock_resolution::ClockResolution;
    match (playback, capture) {
        (Some(out), Some(input))
            if out.resolution == ClockResolution::Resolved
                && input.resolution == ClockResolution::Resolved =>
        {
            if out.control_interface == input.control_interface {
                for left in &out.path {
                    for right in &input.path {
                        if left.id == right.id && left.kind != right.kind {
                            return Err(Error::Unsupported { reason: "duplex clock paths disagree about a shared entity or selector pin".into(), offered: vec![] });
                        }
                    }
                }
            }
            if out.control_interface == input.control_interface
                && out.source_id == input.source_id
                && playback_source_rate != capture_source_rate
            {
                return Err(Error::Unsupported {
                    reason: "shared duplex clock requires equal source rates".into(),
                    offered: vec![],
                });
            }
            // Different, terminal-resolved source IDs in the same function (or
            // sources in distinct functions) can be programmed independently.
            Ok(())
        }
        _ => Err(Error::Unsupported {
            reason: "duplex requires proven terminal clock identities".into(),
            offered: vec![],
        }),
    }
}

fn validate_alternates(
    playback: &IsoStreamCandidate,
    input: &CaptureEndpoint,
) -> Result<bool, Error> {
    if (playback.is_uac1 || input.protocol == 0) && playback.interface_number == input.interface {
        return Err(Error::Unsupported {
            reason: "UAC1 duplex requires separate AudioStreaming interfaces".into(),
            offered: vec![],
        });
    }
    if playback.interface_number == input.interface && playback.alt_setting != input.alternate {
        return Err(Error::Unsupported {
            reason: "duplex alternates conflict on one interface".into(),
            offered: vec![],
        });
    }
    if input
        .feedforward()
        .is_some_and(|pipe| pipe.address == playback.endpoint_address)
    {
        return Err(Error::Unsupported {
            reason: "duplex playback overlaps capture feedforward OUT ownership".into(),
            offered: vec![],
        });
    }
    if playback.endpoint_address == input.address {
        return Err(Error::Unsupported {
            reason: "duplex endpoint directions overlap".into(),
            offered: vec![],
        });
    }
    if playback
        .feedback_endpoint
        .is_some_and(|feedback| feedback.address == input.address)
    {
        return Err(Error::Unsupported {
            reason: "capture overlaps playback explicit feedback IN ownership".into(),
            offered: vec![],
        });
    }
    if let Some(source) = playback.implicit_feedback {
        if source.interface_number == input.interface && source.alt_setting != input.alternate {
            return Err(Error::Unsupported {
                reason: "capture alternate conflicts with implicit feedback".into(),
                offered: vec![],
            });
        }
        if source.address == input.address {
            // An adaptive source consumes host timing on its feedforward OUT;
            // it cannot also provide the asynchronous clock playback owns.
            if input.feedforward().is_some() {
                return Err(Error::Unsupported {
                    reason:
                        "capture requiring feedforward cannot share the owned implicit IN clock"
                            .into(),
                    offered: vec![],
                });
            }
            let exact = source.interface_number == input.interface
                && source.alt_setting == input.alternate
                && source.bytes_per_frame == input.format.bytes_per_frame()
                && source.service_interval_us == input.service_us
                && source.max_packet_bytes == input.packet_bytes;
            if !exact {
                return Err(Error::Unsupported {
                    reason: "capture must exactly match the owned implicit IN wire format".into(),
                    offered: vec![],
                });
            }
            return Ok(true);
        }
    }
    Ok(false)
}

fn input_clock(claimed: &ClaimedHandle, endpoint: &CaptureEndpoint) -> Option<ClockChoice> {
    if let Some(route) = endpoint.adc3_route.as_ref() {
        return route.choice.clone();
    }
    let config = claimed.handle.device().active_config_descriptor().ok()?;
    strict_implicit_clock(
        &config,
        &claimed.handle,
        endpoint.control,
        Some(endpoint.terminal),
    )
}

fn validate_clocks(
    claimed: &ClaimedHandle,
    playback: &IsoStreamCandidate,
    expected: &crate::StreamFormat,
    endpoint: &CaptureEndpoint,
) -> Result<(), Error> {
    if playback.is_uac1 || endpoint.protocol == 0 {
        uac1_pair_profile(claimed, playback, expected, endpoint)?;
        return Ok(());
    }
    if let Some(profile) = endpoint.vendor_pcm.as_ref() {
        capture_stream::verify_vendor_capture(claimed, endpoint)?;
        let proven =
            vendor_pcm::for_candidate(&claimed.handle, playback).map_err(Error::Control)?;
        let exact = proven.as_ref() == Some(profile)
            && profile.supports_rate(expected.sample_rate)
            && expected.clock.is_none()
            && endpoint.format.sample_rate() == expected.sample_rate
            && validate_alternates(playback, endpoint)?;
        if exact {
            return Ok(());
        }
        return Err(Error::Unsupported {
            reason: "duplex must match the exact vendor OUT and shared implicit IN profile".into(),
            offered: vec![],
        });
    }
    let route = adc3_route_for_candidate(&claimed.handle.device(), &claimed.handle, playback)
        .map_err(Error::Control)?;
    if let (Some(output), Some(input)) = (route.as_ref(), endpoint.adc3_route.as_ref()) {
        adc3::validate_adaptive_duplex(
            playback,
            output,
            expected.sample_rate,
            input,
            endpoint.format.sample_rate(),
        )
        .map_err(Error::Control)?;
        // BADD prescribes a common fixed 48 kHz cadence for both directions
        // within one AudioControl function, without programmable Clock Sources.
        if output.clock.is_none()
            && input.clock.is_none()
            && output.control == input.control
            && expected.sample_rate == 48_000
            && endpoint.format.sample_rate() == 48_000
        {
            return Ok(());
        }
    }
    let output = route
        .as_ref()
        .and_then(|route| route.choice.as_ref())
        .or(expected.clock.as_ref());
    let input = input_clock(claimed, endpoint);
    let output_rate = if let Some(route) = route.as_ref() {
        route
            .source_rate(expected.sample_rate)
            .map_err(Error::Control)?
    } else {
        uac2_source_rate(output, expected.sample_rate)?
    };
    let input_rate = capture_source_rate(endpoint, input.as_ref())?;
    clock_pair(output, input.as_ref(), output_rate, input_rate)
}

fn capture_source_rate(
    endpoint: &CaptureEndpoint,
    choice: Option<&ClockChoice>,
) -> Result<u32, Error> {
    if let Some(route) = endpoint.adc3_route.as_ref() {
        route
            .source_rate(endpoint.format.sample_rate())
            .map_err(Error::Control)
    } else {
        uac2_source_rate(choice, endpoint.format.sample_rate())
    }
}

fn uac2_source_rate(choice: Option<&ClockChoice>, wire_rate: u32) -> Result<u32, Error> {
    let ratio = uac2_clock_ratio(choice).map_err(Error::Control)?;
    ratio
        .source_rate(wire_rate)
        .ok_or_else(|| Error::Unsupported {
            reason: "duplex wire rate has no exact representable root source rate".into(),
            offered: vec![],
        })
}

fn retryable_capture(endpoint: &CaptureEndpoint) -> bool {
    endpoint.vendor_pcm.is_none()
        && (endpoint.protocol == 0x20
            || (endpoint.protocol == 0x30
                && endpoint
                    .adc3_route
                    .as_ref()
                    .is_some_and(|route| route.choice.is_some())))
}

/// Retry only descriptor alternatives of the originally selected input route.
fn same_retry_route(primary: &CaptureEndpoint, candidate: &CaptureEndpoint) -> bool {
    retryable_capture(candidate)
        && (
            primary.configuration,
            primary.protocol,
            primary.interface,
            primary.control,
            primary.terminal,
        ) == (
            candidate.configuration,
            candidate.protocol,
            candidate.interface,
            candidate.control,
            candidate.terminal,
        )
}

fn prepare_endpoint(
    claimed: &ClaimedHandle,
    playback: &IsoStreamCandidate,
    expected: &crate::StreamFormat,
    endpoint: CaptureEndpoint,
    capacity: usize,
) -> Result<Attachment, Error> {
    // Before any clock or alternate write.
    capture_stream::swap_rates_capture_preflight(&endpoint)?;
    let shared = validate_alternates(playback, &endpoint)?;
    if !shared {
        let geometry = IsoQueueGeometry::for_config(endpoint.service_us, &settings().config);
        capture_stream::capture_queue_bytes(endpoint.packet_bytes, geometry)?;
    }
    validate_clocks(claimed, playback, expected, &endpoint)?;
    let delay = if shared || endpoint.vendor_pcm.is_some() {
        None
    } else {
        endpoint_lock::selected_delay(
            claimed,
            endpoint.interface,
            endpoint.alternate,
            endpoint.address,
            true,
        )
        .or_control()?
    };
    let mut attachment = Attachment::new(endpoint, shared, capacity)
        .map_err(|e| Error::InvalidArgument(format!("capture buffer: {e:?}")))?;
    attachment.lock_delay = delay;
    attachment.capacity = capacity;
    Ok(attachment)
}

pub(super) fn prepare(
    claimed: &ClaimedHandle,
    playback: &IsoStreamCandidate,
    expected: &crate::StreamFormat,
    request: &CaptureRequest,
    capacity: usize,
) -> Result<Arc<Attachment>, Error> {
    let config = claimed
        .handle
        .device()
        .active_config_descriptor()
        .map_err(|e| Error::Claim(e.to_string()))?;
    let mut endpoints =
        capture_stream::owned_capture_candidates(claimed, &config, request.sample_rate, true)
            .map_err(Error::Claim)?;
    endpoints.retain(|endpoint| {
        endpoint.format.satisfies(request)
            && claimed.claimed_interfaces.contains(&endpoint.interface)
            && claimed.claimed_interfaces.contains(&endpoint.control)
    });
    endpoints.sort_by_key(|e| {
        (
            e.format.subslot_bytes(),
            e.interface,
            e.alternate,
            e.address,
        )
    });
    let mut endpoints = endpoints.into_iter();
    let mut refusal = None;
    while let Some(endpoint) = endpoints.next() {
        match prepare_endpoint(claimed, playback, expected, endpoint, capacity) {
            Ok(mut attachment) => {
                if !attachment.shared_implicit && retryable_capture(&attachment.endpoint) {
                    attachment.retry_endpoints = endpoints
                        .filter(|candidate| same_retry_route(&attachment.endpoint, candidate))
                        .collect();
                }
                return Ok(Arc::new(attachment));
            }
            Err(Error::DeviceLost) => return Err(Error::DeviceLost),
            Err(error) => refusal = Some(error),
        }
    }
    Err(refusal.unwrap_or_else(|| Error::Unsupported {
        reason: "no claimed PCM capture alternate matches the duplex request".into(),
        offered: vec![],
    }))
}

/// Publish each attempted attachment before any clock/alternate mutation so
/// stream-open cleanup always owns that attempt's rollback snapshot.
pub(super) fn configure_with_retry(
    attachment: &mut Arc<Attachment>,
    claimed: &ClaimedHandle,
    playback: &IsoStreamCandidate,
    expected: &crate::StreamFormat,
) -> Result<(), Error> {
    let mut alternatives = None;
    let capacity = attachment.capacity;
    let input = if attachment.retry_endpoints.is_empty() {
        None
    } else {
        input_clock(claimed, &attachment.endpoint)
    };
    loop {
        if attachment.configure(claimed, playback, expected)? {
            return Ok(());
        }
        if !attachment.restore_rate(claimed) {
            return Err(Error::Control(
                "capture clock rollback failed before alternate retry".into(),
            ));
        }
        let endpoint = alternatives.get_or_insert_with(|| attachment.retry_endpoints.clone().into_iter())
            .next().ok_or_else(|| Error::Unsupported {
            reason: "no matching duplex PCM IN alternate is currently available at the verified capture rate".into(),
            offered: vec![],
        })?;
        // Playback and its implicit source remain pinned. Recheck the live
        // pairing before allocating or publishing the next independent IN plan.
        if validate_alternates(playback, &endpoint)? || input_clock(claimed, &endpoint) != input {
            return Err(Error::Unsupported {
                reason: "duplex retry changed the selected capture clock or implicit endpoint"
                    .into(),
                offered: vec![],
            });
        }
        let next = prepare_endpoint(claimed, playback, expected, endpoint, capacity)?;
        *attachment = Arc::new(next);
    }
}

fn independent_direct_clocks(
    input: &ClockChoice,
    output: &ClockChoice,
    capture_control: u8,
) -> bool {
    use crate::clock_resolution::ClockHopKind;
    let direct = |choice: &ClockChoice| {
        choice.resolution == ClockResolution::Resolved
            && matches!(choice.path.as_slice(), [terminal, source]
                if matches!(terminal.kind, ClockHopKind::Terminal)
                    && matches!(source.kind, ClockHopKind::Source)
                    && source.id == choice.source_id)
    };
    direct(input)
        && direct(output)
        && input.control_interface == capture_control
        && input.control_interface != output.control_interface
}

// All route-shape conditions and the two resolved direct clocks must hold.
fn independent_capture_admission(
    route_conditions: [bool; 7],
    input: Option<&ClockChoice>,
    output: Option<&ClockChoice>,
    capture_control: u8,
) -> bool {
    route_conditions.into_iter().all(|condition| condition)
        && input.zip(output).is_some_and(|(input, output)| {
            independent_direct_clocks(input, output, capture_control)
        })
}

impl Attachment {
    pub(super) fn new(
        endpoint: CaptureEndpoint,
        shared_implicit: bool,
        capacity: usize,
    ) -> Result<Self, crate::capture::CaptureError> {
        let owned = Arc::new(capture_stream::CaptureSpsc::new(
            capacity,
            endpoint.format.bytes_per_frame(),
        )?);
        Ok(Self {
            endpoint,
            shared_implicit,
            deferred: owned.deferred.clone(),
            owned,
            error: Arc::new(Mutex::new(None)),
            retired: Arc::new(AtomicBool::new(false)),
            independent: AtomicBool::new(false),
            isolated_failure: Arc::new(AtomicBool::new(false)),
            capture_retired: Arc::new(AtomicBool::new(false)),
            original_rate: Mutex::new(None),
            uac1_rate: Mutex::new(None),
            rate_uncertain: AtomicBool::new(false),
            rate_verified: AtomicBool::new(false),
            retry_endpoints: Vec::new(),
            capacity,
            lock_delay: None,
        })
    }
    fn verify_uac1_pair(
        &self,
        claimed: &ClaimedHandle,
        playback: &IsoStreamCandidate,
        expected: &crate::StreamFormat,
    ) -> Result<(Uac1PlaybackRateProfile, bool, u8), Error> {
        let profile = uac1_pair_profile(claimed, playback, expected, &self.endpoint)?;
        self.verify_uac1_alternates(claimed, playback)?;
        Ok(profile)
    }

    fn verify_uac1_alternates(
        &self,
        claimed: &ClaimedHandle,
        playback: &IsoStreamCandidate,
    ) -> Result<(), Error> {
        capture_stream::verify_active_capture_alt(
            claimed,
            playback.interface_number,
            playback.alt_setting,
        )?;
        capture_stream::verify_active_capture_alt(
            claimed,
            self.endpoint.interface,
            self.endpoint.alternate,
        )?;
        Ok(())
    }

    /// Commit both endpoint clocks together, after OUT activation and before
    /// either worker can submit transfers. The attachment owns partial setup
    /// rollback as soon as the first potentially effective request is sent.
    pub(super) fn configure_uac1(
        &self,
        claimed: &ClaimedHandle,
        playback: &IsoStreamCandidate,
        expected: &crate::StreamFormat,
    ) -> Result<(bool, bool, Option<u32>), Error> {
        if self.uac1_rate.lock().is_some() {
            return Err(Error::InvalidState(
                "UAC1 duplex rate transaction already configured".into(),
            ));
        }
        let (_, _, initial_owner) = uac1_pair_profile(claimed, playback, expected, &self.endpoint)?;
        claimed
            .set_alternate_setting(self.endpoint.interface, self.endpoint.alternate)
            .map_err(Error::Claim)?;
        let (profile, input_control, owner) = self.verify_uac1_pair(claimed, playback, expected)?;
        if owner != initial_owner {
            return Err(Error::InvalidState(
                "UAC1 duplex playback function changed during activation".into(),
            ));
        }
        let mut endpoints = Vec::new();
        for (programmable, interface, address, target) in [
            (
                profile.sampling_control == Some(true),
                playback.interface_number,
                playback.endpoint_address,
                expected.sample_rate,
            ),
            (
                input_control,
                self.endpoint.interface,
                self.endpoint.address,
                self.endpoint.format.sample_rate(),
            ),
        ] {
            if programmable {
                // Both original GET_CUR values are read before any writes so
                // they can be handed back. An unreadable one is admitted only
                // where the unverified tier would admit the stream, and is
                // then never handed back (`uac1_duplex_original_rate`).
                let original = uac1_duplex_original_rate(
                    get_uac1_sampling_frequency(&claimed.handle, interface, address).or_control(),
                )?;
                endpoints.push(Uac1EndpointRate {
                    interface,
                    address,
                    original,
                    target,
                    observed: None,
                    may_have_changed: false,
                });
            }
        }
        *self.uac1_rate.lock() = Some(Uac1DuplexRate {
            playback: playback.clone(),
            expected: expected.clone(),
            endpoints: endpoints.clone(),
            mutated: false,
            playback_owner: owner,
            shared_function: owner == self.endpoint.control,
        });
        let mut output_attempted = false;
        let mut output_written = false;
        let mut input_attempted = false;
        let mut input_written = false;
        for endpoint in &endpoints {
            // A preceding OUT write may already have moved the shared IN root.
            // Recheck both active alternates before every control mutation.
            self.verify_uac1_alternates(claimed, playback)?;
            // An unreadable rate cannot show the target is already set or
            // that nobody else moved it: SET it, as Linux always does when
            // the endpoint has the control (clock.c:478-493).
            if let Some(original) = endpoint.original {
                let current = get_uac1_sampling_frequency(
                    &claimed.handle,
                    endpoint.interface,
                    endpoint.address,
                )
                .or_control()?;
                if current == endpoint.target {
                    continue;
                }
                let observed = self
                    .uac1_rate
                    .lock()
                    .as_ref()
                    .expect("saved UAC1 transaction")
                    .endpoints
                    .iter()
                    .find(|saved| saved.address == endpoint.address)
                    .and_then(|saved| saved.observed);
                if current != original && Some(current) != observed {
                    return Err(Error::InvalidState(
                        "UAC1 duplex endpoint frequency changed outside the transaction".into(),
                    ));
                }
            }
            {
                let mut saved = self.uac1_rate.lock();
                let saved = saved.as_mut().expect("saved UAC1 transaction");
                saved.mutated = true;
                let shared_function = saved.shared_function;
                for other in &mut saved.endpoints {
                    if shared_function || other.address == endpoint.address {
                        other.may_have_changed = true;
                    }
                }
            }
            let output = endpoint.address == playback.endpoint_address;
            let write = set_uac1_sampling_frequency(
                &claimed.handle,
                endpoint.interface,
                endpoint.address,
                endpoint.target,
            )
            .or_control();
            if output {
                output_attempted = true;
                output_written = write.is_ok();
            } else {
                input_attempted = true;
                input_written = write.is_ok();
            }
            if write.is_ok() {
                // Acknowledged UAC1 SET_CUR can round the request. Snapshot
                // both controls immediately, attributing common-root effects
                // to this transaction so failed setup can restore them too.
                // An unreadable endpoint has no snapshot.
                for other in &endpoints {
                    if (owner != self.endpoint.control && other.address != endpoint.address)
                        || other.original.is_none()
                    {
                        continue;
                    }
                    let reported = get_uac1_sampling_frequency(
                        &claimed.handle,
                        other.interface,
                        other.address,
                    )
                    .or_control()?;
                    if let Some(saved) = self
                        .uac1_rate
                        .lock()
                        .as_mut()
                        .expect("saved UAC1 transaction")
                        .endpoints
                        .iter_mut()
                        .find(|saved| saved.address == other.address)
                    {
                        saved.observed = Some(reported);
                    }
                }
            }
            // A stalled SET can still leave the required active rate. Only an
            // exact final GET_CUR commits it; an acknowledged SET with no
            // usable read-back is the unverified tier at most.
            if let Err(Error::DeviceLost) = write {
                return Err(Error::DeviceLost);
            }
        }
        if self.verify_uac1_pair(claimed, playback, expected)?.2 != owner {
            return Err(Error::InvalidState(
                "UAC1 duplex playback function changed during rate setup".into(),
            ));
        }
        let output_reported = if profile.sampling_control == Some(true) {
            uac1_duplex_final_rate(
                get_uac1_sampling_frequency(
                    &claimed.handle,
                    playback.interface_number,
                    playback.endpoint_address,
                )
                .or_control(),
            )?
        } else {
            None
        };
        let input_reported = if input_control {
            uac1_duplex_final_rate(
                get_uac1_sampling_frequency(
                    &claimed.handle,
                    self.endpoint.interface,
                    self.endpoint.address,
                )
                .or_control(),
            )?
        } else {
            None
        };
        let input_verified = uac1_duplex_admission(
            profile,
            expected.sample_rate,
            Uac1SetEvidence {
                attempted: output_attempted,
                succeeded: output_written,
                reported: output_reported,
            },
            input_control,
            self.endpoint.format.sample_rate(),
            Uac1SetEvidence {
                attempted: input_attempted,
                succeeded: input_written,
                reported: input_reported,
            },
        )?;
        if !input_verified {
            log_warn!(
                "[USB] UAC1 duplex capture endpoint 0x{:02x} rate {} Hz not read back (reported={:?}, SET succeeded={}): admitted in the unverified tier",
                self.endpoint.address,
                self.endpoint.format.sample_rate(),
                input_reported,
                input_written,
            );
        }
        self.rate_verified.store(input_verified, Ordering::Release);
        Ok((output_attempted, output_written, output_reported))
    }

    fn restore_uac1_rate(&self, claimed: &ClaimedHandle) -> Result<(), Error> {
        let Some(mut transaction) = self.uac1_rate.lock().clone() else {
            return Ok(());
        };
        if transaction.mutated {
            if self
                .verify_uac1_pair(claimed, &transaction.playback, &transaction.expected)?
                .2
                != transaction.playback_owner
            {
                return Err(Error::InvalidState(
                    "UAC1 duplex playback function changed before rollback".into(),
                ));
            }
            let mut safe = vec![true; transaction.endpoints.len()];
            // Preflight the complete pair before changing either root. An
            // independently proven function can still be restored when its
            // sibling has drifted, but a shared function must remain intact.
            // An endpoint whose rate could not be read at setup has nothing
            // to hand back: it keeps the target, as Linux leaves every UAC1
            // rate, and is neither read nor written here.
            for (index, endpoint) in transaction.endpoints.iter().enumerate() {
                if endpoint.original.is_none() {
                    continue;
                }
                match get_uac1_sampling_frequency(
                    &claimed.handle,
                    endpoint.interface,
                    endpoint.address,
                )
                .or_control()
                {
                    Ok(current) => safe[index] = uac1_endpoint_owned(endpoint, current),
                    Err(Error::DeviceLost) => return Err(Error::DeviceLost),
                    Err(_) => safe[index] = false,
                }
            }
            if transaction.shared_function && safe.contains(&false) {
                return Err(Error::InvalidState(
                    "UAC1 duplex rollback preserved an external endpoint frequency".into(),
                ));
            }
            for (index, is_safe) in safe.iter_mut().enumerate() {
                let Some(original) = transaction.endpoints[index].original else {
                    continue;
                };
                if !*is_safe || !transaction.endpoints[index].may_have_changed {
                    continue;
                }
                self.verify_uac1_alternates(claimed, &transaction.playback)?;
                if transaction.shared_function {
                    for other in transaction
                        .endpoints
                        .iter()
                        .filter(|other| other.original.is_some())
                    {
                        let current = get_uac1_sampling_frequency(
                            &claimed.handle,
                            other.interface,
                            other.address,
                        )
                        .or_control()?;
                        if !uac1_endpoint_owned(other, current) {
                            return Err(Error::InvalidState(
                                "UAC1 duplex frequency drifted during rollback".into(),
                            ));
                        }
                    }
                }
                let endpoint = &transaction.endpoints[index];
                let current = match get_uac1_sampling_frequency(
                    &claimed.handle,
                    endpoint.interface,
                    endpoint.address,
                )
                .or_control()
                {
                    Ok(current) => current,
                    Err(Error::DeviceLost) => return Err(Error::DeviceLost),
                    Err(_) => {
                        *is_safe = false;
                        continue;
                    }
                };
                if !uac1_endpoint_owned(endpoint, current) {
                    *is_safe = false;
                    continue;
                }
                if current != original {
                    let restoring_address = endpoint.address;
                    let write = set_uac1_sampling_frequency(
                        &claimed.handle,
                        endpoint.interface,
                        endpoint.address,
                        original,
                    )
                    .or_control();
                    if let Err(Error::DeviceLost) = write {
                        return Err(Error::DeviceLost);
                    }
                    if write.is_ok() {
                        for other in &mut transaction.endpoints {
                            if !other.may_have_changed
                                || other.original.is_none()
                                || (!transaction.shared_function
                                    && other.address != restoring_address)
                            {
                                continue;
                            }
                            match get_uac1_sampling_frequency(
                                &claimed.handle,
                                other.interface,
                                other.address,
                            )
                            .or_control()
                            {
                                Ok(reported) => other.observed = Some(reported),
                                Err(Error::DeviceLost) => return Err(Error::DeviceLost),
                                Err(_) => {}
                            }
                        }
                    }
                }
            }
            if self
                .verify_uac1_pair(claimed, &transaction.playback, &transaction.expected)?
                .2
                != transaction.playback_owner
            {
                return Err(Error::InvalidState(
                    "UAC1 duplex playback function changed during rollback".into(),
                ));
            }
            // Verify after all restorations: a later request can affect an
            // earlier endpoint through an undisclosed common UAC1 clock root.
            for (index, endpoint) in transaction.endpoints.iter().enumerate() {
                if endpoint.original.is_none() {
                    continue;
                }
                match get_uac1_sampling_frequency(
                    &claimed.handle,
                    endpoint.interface,
                    endpoint.address,
                )
                .or_control()
                {
                    Ok(reported) if Some(reported) == endpoint.original => {}
                    Err(Error::DeviceLost) => return Err(Error::DeviceLost),
                    _ => safe[index] = false,
                }
            }
            if safe.contains(&false) {
                return Err(Error::InvalidState("UAC1 duplex endpoint restoration did not verify; external frequencies preserved".into()));
            }
        }
        *self.uac1_rate.lock() = None;
        Ok(())
    }
    /// A distinct UAC2 capture source on a SWAP_RATES device: one SET through
    /// the swapping writer (references/linux/sound/usb/clock.c:612-613), never
    /// skipped because a raw read-back already equals the request (Linux
    /// skips it, clock.c:654-660; see `clock::program_swap_source` for why we
    /// deviate), sent only to a programmable source whose GET_RANGE serves
    /// the target (`program_swap_duplex_source`), and the
    /// raw original kept for hand-back before it is sent. A root shared with
    /// playback is playback's: playback sent its swapped SET, so nothing is
    /// written here. No raw read-back is compared with the request
    /// (clock.c:672-677); the capture is rate-unverified. Returns the clock.
    fn configure_swap_capture_source(
        &self,
        claimed: &ClaimedHandle,
        expected: &crate::StreamFormat,
    ) -> Result<ClockChoice, Error> {
        configure_swap_capture_source_with(
            &mut UsbSwapDuplexClock { claimed },
            &self.endpoint,
            expected.clock.as_ref(),
            &self.original_rate,
        )
    }

    fn configure(
        &self,
        claimed: &ClaimedHandle,
        playback: &IsoStreamCandidate,
        expected: &crate::StreamFormat,
    ) -> Result<bool, Error> {
        validate_clocks(claimed, playback, expected, &self.endpoint)?;
        if let Some(profile) = &self.endpoint.vendor_pcm {
            // Playback has activated both exact alternates; capture joins the
            // existing implicit IN pool and never opens another companion OUT.
            if profile.interface_number != self.endpoint.interface {
                capture_stream::verify_vendor_interface_alternate(
                    claimed,
                    profile.interface_number,
                    profile.alt_setting,
                )?;
            }
            capture_stream::verify_vendor_capture_alternate(
                claimed,
                &self.endpoint,
                self.endpoint.alternate,
            )?;
            // A vendor rate request has no standard read-back.
            self.rate_verified.store(false, Ordering::Release);
            return Ok(true);
        }
        if self.shared_implicit {
            if self.endpoint.adc3_route.is_none() {
                capture_stream::verify_standard_capture(claimed, &self.endpoint)?;
            }
            // Playback owns both programming and activation of this IN source.
            // Its existing clock transaction has already selected the wire rate.
            let choice = input_clock(claimed, &self.endpoint);
            let multiplied = clock::has_multiplier(choice.as_ref());
            let pass_through = clock::has_pass_through_multiplier(choice.as_ref());
            // BADD has no Clock Source: its fixed 48 kHz keeps the exact check.
            let badd = self.endpoint.adc3_route.is_some() && choice.is_none();
            let reported = if let Some(route) = self.endpoint.adc3_route.as_ref() {
                adc3::verify_adc3_rate_route(&claimed.handle, route).map_err(Error::Control)?;
                if let Some(clock) = choice.as_ref() {
                    get_sampling_frequency(
                        &claimed.handle,
                        clock.control_interface,
                        clock.source_id,
                    )
                    .and_then(|source| route.wire_rate(source))
                    .ok()
                } else {
                    Some(48_000)
                }
            } else {
                let clock = choice
                    .ok_or_else(|| Error::Control("shared capture source disappeared".into()))?;
                verify_uac2_clock_factors(&claimed.handle, &clock).map_err(Error::Control)?;
                get_wire_frequency(
                    &claimed.handle,
                    AudioControlClock {
                        interface_number: clock.control_interface,
                        clock_id: clock.source_id,
                    },
                    Some(&clock),
                )
                .ok()
            };
            if clock::swap_base_rates() && self.endpoint.adc3_route.is_none() {
                // SWAP_RATES: playback sent the shared source its swapped SET
                // and is itself unverified; the raw read-back proves nothing
                // (references/linux/sound/usb/clock.c:612-613, 672-677).
                log_info!(
                    "[USB] SWAP_RATES: shared duplex capture clock raw read-back {reported:?} is not rate proof"
                );
                capture_stream::swap_capture_gate(self.endpoint.format.sample_rate(), false)?;
                self.rate_verified.store(false, Ordering::Release);
            } else if !badd {
                // CAP2-2: the read-back of the source playback programmed goes
                // through the playback gate, with playback's acknowledged SET
                // as the attempt, so the host's opt-outs admit an unusable
                // read-back here as they did for playback. A full UAC3 source
                // takes the same gate, as its playback now does (Linux runs
                // UAC3 through UAC2's set_sample_rate_v2v3,
                // references/linux/sound/usb/clock.c:709-718).
                let verified = capture_stream::v2v3_capture_rate_admission(
                    self.endpoint.format.sample_rate(),
                    reported,
                    session::playback_clock_set_acknowledged(),
                    false,
                    multiplied,
                    pass_through,
                )?;
                self.rate_verified.store(verified, Ordering::Release);
            } else if reported != Some(self.endpoint.format.sample_rate()) {
                // BADD: the profile's fixed 48 kHz.
                return Err(Error::ClockUnverified {
                    requested_hz: self.endpoint.format.sample_rate(),
                    reported_hz: reported,
                });
            } else {
                self.rate_verified.store(true, Ordering::Release);
            }
        } else if clock::swap_base_rates() && self.endpoint.adc3_route.is_none() {
            let clock = self.configure_swap_capture_source(claimed, expected)?;
            // The activation only checks the clock identity on such a device.
            match capture_stream::configure_capture_endpoint_guarded(
                claimed,
                &self.endpoint,
                Some((&clock, 0)),
                true,
            )? {
                capture_stream::CaptureActivation::Unavailable => return Ok(false),
                capture_stream::CaptureActivation::Active { rate_verified } => {
                    self.rate_verified.store(rate_verified, Ordering::Release);
                }
            }
        } else {
            let mut expected_source = None;
            let mut owner_programmed = false;
            if let Some(clock) = input_clock(claimed, &self.endpoint) {
                let reading = get_sampling_frequency(
                    &claimed.handle,
                    clock.control_interface,
                    clock.source_id,
                );
                // CAP2-2: an unreadable or zero original is admitted only
                // under the host's read-back opt-outs; there is then no
                // original to hand back or drift-check. UAC3 alike, as Linux
                // runs it through the same path (clock.c:709-718).
                let original = clock::capture_source_original(
                    clock.source_id,
                    reading,
                    clock::capture_unverified_rate_admitted(clock::has_multiplier(Some(&clock))),
                )
                .map_err(Error::Control)?;
                let target = capture_source_rate(&self.endpoint, Some(&clock))?;
                let shared_root = expected.clock.as_ref().is_some_and(|output| {
                    (output.control_interface, output.source_id)
                        == (clock.control_interface, clock.source_id)
                });
                if shared_root && original.is_some_and(|original| original != target) {
                    return Err(Error::InvalidState(
                        "shared duplex capture source changed from the committed playback rate"
                            .into(),
                    ));
                }
                if self.endpoint.adc3_route.is_none() {
                    verify_uac2_clock_factors(&claimed.handle, &clock).map_err(Error::Control)?;
                }
                // A shared root is playback's: its acknowledged SET is the
                // attempt the capture rate gate counts.
                owner_programmed = shared_root && session::playback_clock_set_acknowledged();
                if let Some(original) = original.or(shared_root.then_some(target)) {
                    if self.endpoint.adc3_route.is_none() || shared_root {
                        expected_source = Some((clock.clone(), original));
                    }
                    if !shared_root && original != target {
                        *self.original_rate.lock() = Some((clock, original, target, false));
                    }
                }
            }
            match capture_stream::configure_capture_endpoint_guarded(
                claimed,
                &self.endpoint,
                expected_source
                    .as_ref()
                    .map(|(choice, original)| (choice, *original)),
                owner_programmed,
            )? {
                capture_stream::CaptureActivation::Unavailable => return Ok(false),
                capture_stream::CaptureActivation::Active { rate_verified } => {
                    self.rate_verified.store(rate_verified, Ordering::Release);
                }
            }
        }
        let current = candidate_audio_control_clock_choice(
            &claimed.handle.device(),
            &claimed.handle,
            playback,
        )
        .map_err(Error::Control)?;
        if current.as_ref().map(|(_, choice)| choice) != expected.clock.as_ref() {
            return Err(Error::InvalidState(
                "playback clock route changed while configuring duplex capture".into(),
            ));
        }
        validate_clocks(claimed, playback, expected, &self.endpoint)?;
        // Restrict the first independent admission to separately owned AC
        // functions with direct, fully resolved roots and no timing companion.
        let input = input_clock(claimed, &self.endpoint);
        let independent = independent_capture_admission(
            [
                !self.shared_implicit,
                playback.implicit_feedback.is_none(),
                !playback.is_uac1,
                self.endpoint.protocol == 0x20,
                self.endpoint.vendor_pcm.is_none() && self.endpoint.adc3_route.is_none(),
                self.endpoint.feedforward().is_none(),
                self.endpoint.interface != playback.interface_number,
            ],
            input.as_ref(),
            expected.clock.as_ref(),
            self.endpoint.control,
        );
        self.independent.store(independent, Ordering::Release);
        Ok(true)
    }
    pub(super) fn reader(&self, stop: Arc<AtomicBool>) -> CaptureHandle {
        CaptureHandle {
            endpoint: self.endpoint.clone(),
            presentation: capture_stream::CapturePresentation::Duplex(self.owned.clone()),
            error: self.error.clone(),
            stop,
            worker: None,
            paired: true,
            retired: Some(self.retired.clone()),
            isolated_failure: Some(self.isolated_failure.clone()),
            capture_retired: Some(self.capture_retired.clone()),
            rate_verified: self.rate_verified(),
        }
    }
    pub(super) fn ingest(
        &self,
        slot: &IsoTransferSlot,
        status: i32,
        scratch: &mut [CapturePacket],
    ) -> Result<(), Error> {
        let mut stats = crate::capture::CaptureStats::default();
        let result = match capture_stream::inspect_slot(slot, status, scratch) {
            Ok((data, detached)) => {
                let classification = stats
                    .record_completion(
                        data.len(),
                        &slot.packet_sizes,
                        scratch,
                        true,
                        0,
                        self.endpoint.format.bytes_per_frame(),
                    )
                    .map_err(|e| Error::Transfer(format!("capture completion: {e:?}")));
                // Publish classified frame totals before the ring's release store
                // can make any payload visible to a concurrent reader.
                self.deferred.record(stats);
                stats = Default::default();
                if classification.is_ok() {
                    let frame_bytes = self.endpoint.format.bytes_per_frame();
                    let mut offset = 0;
                    for (length, packet) in slot.packet_sizes.iter().zip(scratch.iter()) {
                        // CAP-4: whole frames of a ragged packet are kept
                        // (pcm.c:1364-1366), as in standalone capture.
                        let bytes = packet.whole_frame_bytes(*length, frame_bytes);
                        if bytes != 0 {
                            let frames = bytes / frame_bytes;
                            // Terminal admission is not an overrun.
                            if let Ok(accepted) =
                                self.owned.push_packet(&data[offset..offset + bytes])
                            {
                                stats.overrun_frames = stats
                                    .overrun_frames
                                    .saturating_add((frames - accepted) as u64);
                            }
                        }
                        offset += length;
                    }
                }
                if detached {
                    Err(Error::DeviceLost)
                } else {
                    classification
                }
            }
            Err(error) => {
                if status == LIBUSB_TRANSFER_COMPLETED {
                    stats.malformed_completions = 1;
                } else {
                    stats.failed_transfers = 1;
                }
                Err(error)
            }
        };
        self.deferred.record(stats);
        if let Err(error) = &result {
            *self.error.lock() = Some(error.clone());
        }
        result
    }
    /// A qualified recoverable whole-transfer gap has no trustworthy payload
    /// or independently known lost-frame count. Do not latch attachment failure.
    pub(super) fn note_recoverable_transfer_failure(&self) {
        self.deferred.record(crate::capture::CaptureStats {
            failed_transfers: 1,
            ..Default::default()
        });
    }
    fn discard_before_timing(
        &self,
        slot: &IsoTransferSlot,
        status: i32,
        scratch: &mut [CapturePacket],
    ) -> Result<(), Error> {
        let mut stats = crate::capture::CaptureStats::default();
        let result = match capture_stream::inspect_slot(slot, status, scratch) {
            Ok((data, detached)) => {
                let result = stats
                    .record_completion(
                        data.len(),
                        &slot.packet_sizes,
                        scratch,
                        true,
                        0,
                        self.endpoint.format.bytes_per_frame(),
                    )
                    .map_err(|e| Error::Transfer(format!("capture startup completion: {e:?}")));
                if detached {
                    Err(Error::DeviceLost)
                } else {
                    result
                }
            }
            Err(error) => {
                if status == LIBUSB_TRANSFER_COMPLETED {
                    stats.malformed_completions = 1;
                } else {
                    stats.failed_transfers = 1;
                }
                Err(error)
            }
        };
        stats.proof_suppressed_frames = stats.captured_frames;
        self.deferred.record(stats);
        if let Err(error) = &result {
            *self.error.lock() = Some(error.clone());
        }
        result
    }
    /// Whether the configured capture rate is verified (false before
    /// configuration and in the rate-unverified tier).
    pub(super) fn rate_verified(&self) -> bool {
        self.rate_verified.load(Ordering::Acquire)
    }
    pub(super) fn failure(&self) -> Option<Error> {
        self.error.lock().clone()
    }
    pub(super) fn retirement_guard(&self) -> Retirement {
        Retirement(self.retired.clone())
    }
    fn restore_rate(&self, claimed: &ClaimedHandle) -> bool {
        if let Err(error) = self.restore_uac1_rate(claimed) {
            self.rate_uncertain.store(true, Ordering::Release);
            set_last_error(Some(format!(
                "UAC1 duplex clock rollback failed: {}",
                error.message()
            )));
            return false;
        }
        let Some((clock, rate, target, swapped)) = self.original_rate.lock().clone() else {
            return !self.rate_uncertain.load(Ordering::Acquire);
        };
        // Only a distinct source can have a saved rate. Retire callbacks and
        // reset its alternate before restoring that source, while still awake.
        let result = claimed
            .set_alternate_setting(self.endpoint.interface, 0)
            .and_then(|()| {
                if let Some(route) = self.endpoint.adc3_route.as_ref() {
                    claimed.adc3_power.verify_idle(self.endpoint.interface)?;
                    adc3::verify_adc3_rate_route(&claimed.handle, route)?;
                    let config = claimed
                        .handle
                        .device()
                        .active_config_descriptor()
                        .map_err(|e| e.to_string())?;
                    let actual = adc3::adc3_capture_route_for_endpoint(
                        claimed,
                        &config,
                        self.endpoint.interface,
                        self.endpoint.alternate,
                        route,
                    )?;
                    if &actual != route {
                        return Err("ADC3 capture route changed before rollback".into());
                    }
                } else {
                    if clock.path.iter().any(|hop| {
                        matches!(
                            hop.kind,
                            crate::clock_resolution::ClockHopKind::RateMultiplier { .. }
                                | crate::clock_resolution::ClockHopKind::PassThroughMultiplier
                        )
                    }) && !clock::stop_complete_capture_clock_function(
                        claimed,
                        self.endpoint.interface,
                    )? {
                        return Err(
                            "capture multiplier rollback requires complete idle function ownership"
                                .into(),
                        );
                    }
                    verify_uac2_clock_factors(&claimed.handle, &clock)?;
                    if input_clock(claimed, &self.endpoint).as_ref() != Some(&clock) {
                        return Err(
                            "capture clock route drifted; preserving external frequency".into()
                        );
                    }
                }
                if swapped {
                    // After a swapped SET no read-back says what the clock
                    // runs at: the raw original goes back as read, once.
                    return clock::restore_swap_source(
                        &mut clock::UsbSwapSource {
                            handle: &claimed.handle,
                            control: clock.control_interface,
                            source: clock.source_id,
                        },
                        rate,
                    );
                }
                let current = get_sampling_frequency(
                    &claimed.handle,
                    clock.control_interface,
                    clock.source_id,
                )?;
                if current == rate {
                    return Ok(());
                }
                if current != target {
                    return Err("capture source drifted; preserving external frequency".into());
                }
                // `rate` is the raw GET_CUR original: written back as read,
                // never swapped (final review, item 1).
                set_sampling_frequency_raw(
                    &claimed.handle,
                    clock.control_interface,
                    clock.source_id,
                    rate,
                )
            })
            .and_then(|()| {
                if self.endpoint.adc3_route.is_none() {
                    verify_uac2_clock_factors(&claimed.handle, &clock)?;
                    if input_clock(claimed, &self.endpoint).as_ref() != Some(&clock) {
                        return Err("capture clock route changed during rollback".into());
                    }
                }
                if swapped
                    || get_sampling_frequency(
                        &claimed.handle,
                        clock.control_interface,
                        clock.source_id,
                    )? == rate
                {
                    Ok(())
                } else {
                    Err("duplex capture clock rollback did not verify".into())
                }
            });
        if let Err(error) = result {
            // Keep the owning ADC3 function awake when a distinct capture
            // source could not be handed back after callback retirement.
            self.rate_uncertain.store(true, Ordering::Release);
            claimed.adc3_power.disarm();
            set_last_error(Some(format!("capture clock rollback failed: {error}")));
            return false;
        }
        *self.original_rate.lock() = None;
        !self.rate_uncertain.load(Ordering::Acquire)
    }
    pub(super) fn reordered(&self) {
        self.deferred.record(crate::capture::CaptureStats {
            reordered_completions: 1,
            ..Default::default()
        });
    }
    pub(super) fn finish(&self, failure: Option<Error>) {
        let failed = failure.is_some();
        if let Some(error) = failure {
            *self.error.lock() = Some(error);
        }
        self.deferred.finish(failed);
    }
}
impl Drop for Attachment {
    fn drop(&mut self) {
        if !self.deferred.is_finished() {
            self.finish(Some(Error::Transfer(
                "duplex worker stopped before capture completed".into(),
            )));
        }
    }
}

pub(super) struct Retirement(Arc<AtomicBool>);
impl Drop for Retirement {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

pub(super) fn cleanup_claimed(
    claimed: ClaimedHandle,
    attachment: Option<&Arc<Attachment>>,
    active_interface: Option<u8>,
    keep_locked: bool,
) -> bool {
    let capture_restored = attachment.map_or(true, |attachment| attachment.restore_rate(&claimed));
    let owner_restored =
        cleanup_claimed_handle(claimed, active_interface, keep_locked && capture_restored);
    capture_restored && owner_restored
}

/// Capture timing is authorized by wholly accepted playback callbacks only.
/// Once a deadline is missed, a late callback cannot restart the same session.
struct ImplicitFeedforwardHealth {
    submitted: Option<Instant>,
    first: Option<Instant>,
    latest: Option<Instant>,
    startup: Duration,
    fresh: Duration,
    failed: bool,
}
impl ImplicitFeedforwardHealth {
    fn new() -> Self {
        Self {
            submitted: None,
            first: None,
            latest: None,
            startup: Duration::from_millis(500),
            fresh: Duration::from_millis(100),
            failed: false,
        }
    }
    fn submitted(&mut self, at: Instant, duration: Duration) {
        if self.submitted.is_some() || self.failed {
            return;
        }
        self.submitted = Some(at);
        self.startup = Duration::from_millis(500)
            .max(duration.saturating_mul(2))
            .min(Duration::from_secs(1));
        self.fresh = Duration::from_millis(100)
            .max(duration.saturating_mul(2))
            .min(Duration::from_millis(500));
    }
    fn check(&mut self, at: Instant) -> Result<(), Error> {
        if self.latest.map_or_else(
            || {
                self.submitted
                    .is_some_and(|start| at.saturating_duration_since(start) >= self.startup)
            },
            |latest| at.saturating_duration_since(latest) >= Duration::from_secs(1),
        ) {
            self.failed = true;
        }
        if self.failed {
            Err(Error::Transfer(
                "ADC3 implicit feedforward playback timing lost".into(),
            ))
        } else {
            Ok(())
        }
    }
    fn completed(&mut self, at: Instant) -> Result<(), Error> {
        self.check(at)?;
        if self.submitted.is_some_and(|start| at >= start) {
            if self
                .latest
                .is_some_and(|latest| at.saturating_duration_since(latest) >= self.fresh)
            {
                // Never admit a buffered IN completion from a stale timing gap
                // merely because a later callback has restored OUT freshness.
                self.first = Some(at);
            } else {
                self.first.get_or_insert(at);
            }
            self.latest = Some(self.latest.map_or(at, |latest| latest.max(at)));
        }
        Ok(())
    }
    fn accepts(&self, at: Instant) -> bool {
        !self.failed
            && self.first.is_some_and(|first| at >= first)
            && self
                .latest
                .is_some_and(|latest| at.saturating_duration_since(latest) < self.fresh)
    }
}

pub(super) struct InputPool {
    pub(super) slots: Vec<IsoTransferSlot>,
    feedforward: Option<capture_stream::FeedforwardPool>,
    implicit_feedforward: Option<ImplicitFeedforwardHealth>,
    rate_proof: Option<capture_rate::CaptureRateProof>,
    attachment: Arc<Attachment>,
    order: VecDeque<usize>,
    reordered: Vec<bool>,
    scratch: Vec<CapturePacket>,
    lock_delay: endpoint_lock::LockDelayGate,
    local_transfer_failure: bool,
    retiring_since: Option<Instant>,
    retired: bool,
}
impl InputPool {
    pub(super) fn new(attachment: Arc<Attachment>) -> Result<Self, String> {
        let geometry =
            IsoQueueGeometry::for_config(attachment.endpoint.service_us, &settings().config);
        let transfer_bytes =
            capture_stream::capture_queue_bytes(attachment.endpoint.packet_bytes, geometry)
                .map_err(|error| error.message())?;
        let mut slots = Vec::with_capacity(geometry.transfer_slots);
        for index in 0..geometry.transfer_slots {
            slots.push(IsoTransferSlot::new(
                index,
                geometry.packets_per_transfer,
                transfer_bytes,
            )?);
        }
        let feedforward = capture_stream::FeedforwardPool::for_endpoint(&attachment.endpoint)?;
        let implicit_feedforward = attachment
            .endpoint
            .adc3_route
            .as_ref()
            .is_some_and(|route| route.implicit_feedforward)
            .then(ImplicitFeedforwardHealth::new);
        let lock_delay = endpoint_lock::LockDelayGate::new(attachment.lock_delay);
        let rate_proof = capture_rate::CaptureRateProof::for_endpoint(
            &attachment.endpoint,
            geometry,
            attachment.lock_delay,
        );
        Ok(Self {
            slots,
            feedforward,
            implicit_feedforward,
            rate_proof,
            lock_delay,
            local_transfer_failure: false,
            retiring_since: None,
            retired: false,
            attachment,
            order: VecDeque::with_capacity(geometry.transfer_slots),
            reordered: vec![false; geometry.transfer_slots],
            scratch: vec![
                CapturePacket {
                    requested_bytes: 0,
                    actual_bytes: 0,
                    succeeded: false
                };
                geometry.packets_per_transfer
            ],
        })
    }
    pub(super) fn start(
        &mut self,
        claimed: &ClaimedHandle,
        stop: &AtomicBool,
    ) -> Result<(), Error> {
        let owner = claimed.transfer_owner();
        for slot in &mut self.slots {
            slot.retain_owner(owner.clone());
        }
        let handle = &claimed.handle;
        if let Some(pool) = self.feedforward.as_mut() {
            pool.start(claimed, stop)?;
        }
        for (index, slot) in self.slots.iter_mut().enumerate() {
            if usb_stop_requested(stop) {
                break;
            }
            slot.submit_capture(
                handle,
                self.attachment.endpoint.address,
                self.attachment.endpoint.packet_bytes,
                None,
            )
            .map_err(|e| {
                if crate::error::is_device_gone(&e) {
                    Error::DeviceLost
                } else {
                    Error::Transfer(e)
                }
            })?;
            self.order.push_back(index);
        }
        Ok(())
    }
    pub(super) fn primed(&self) -> bool {
        self.feedforward.as_ref().map_or(true, |pool| pool.primed())
            && self
                .rate_proof
                .as_ref()
                .map_or(true, |proof| proof.qualified())
    }
    pub(super) fn uses_implicit_feedforward(&self) -> bool {
        self.implicit_feedforward.is_some()
    }
    pub(super) fn note_playback_submitted(&mut self, at: Instant, transfer_duration: Duration) {
        if let Some(health) = self.implicit_feedforward.as_mut() {
            health.submitted(at, transfer_duration);
        }
    }
    pub(super) fn note_playback_completed(&mut self, at: Instant) -> Result<(), Error> {
        if let Some(health) = self.implicit_feedforward.as_mut() {
            health.completed(at)?;
        }
        Ok(())
    }
    #[cfg(test)]
    pub(super) fn test_allow_isolation(&self) {
        self.attachment.independent.store(true, Ordering::Release);
    }
    pub(super) fn isolate_failure(&mut self, error: Error) -> bool {
        self.begin_isolation(error, self.local_transfer_failure)
    }
    pub(super) fn isolate_status_failure(&mut self, control: u8, error: Error) -> bool {
        self.begin_isolation(error, control == self.attachment.endpoint.control)
    }
    fn begin_isolation(&mut self, error: Error, capture_local: bool) -> bool {
        if self.is_retiring()
            || !capture_local
            || error == Error::DeviceLost
            || !self.attachment.independent.load(Ordering::Acquire)
        {
            return false;
        }
        self.attachment
            .isolated_failure
            .store(true, Ordering::Release);
        self.attachment.finish(Some(error));
        self.retiring_since = Some(Instant::now());
        self.cancel();
        true
    }
    pub(super) fn capture_control(&self) -> u8 {
        self.attachment.endpoint.control
    }
    pub(super) fn is_retiring(&self) -> bool {
        self.retiring_since.is_some() || self.retired
    }
    pub(super) fn poll_retirement(&mut self) -> Result<(), Error> {
        let Some(since) = self.retiring_since else {
            return Ok(());
        };
        for slot in &mut self.slots {
            if slot.in_flight && slot.take_completion().is_some() {
                slot.mark_completed();
            }
        }
        if let Some(pool) = self.feedforward.as_mut() {
            for slot in &mut pool.slots {
                if slot.in_flight && slot.take_completion().is_some() {
                    slot.mark_completed();
                }
            }
        }
        let feedforward_done = self
            .feedforward
            .as_ref()
            .map_or(true, |pool| pool.slots.iter().all(|slot| !slot.in_flight));
        if self.slots.iter().all(|slot| !slot.in_flight) && feedforward_done {
            self.retired = true;
            self.retiring_since = None;
            self.attachment
                .capture_retired
                .store(true, Ordering::Release);
        } else if since.elapsed() >= Duration::from_secs(3) {
            return Err(Error::Transfer(
                "capture cancellation retirement deadline expired".into(),
            ));
        }
        Ok(())
    }
    pub(super) fn cancel(&mut self) {
        for slot in &mut self.slots {
            slot.cancel();
        }
        if let Some(pool) = self.feedforward.as_mut() {
            pool.cancel();
        }
    }
    pub(super) fn drain(&mut self, context: &Context) {
        self.cancel();
        drain_iso_transfer_slots(context, &mut self.slots);
        if let Some(pool) = self.feedforward.as_mut() {
            pool.drain(context);
        }
        if self.attachment.isolated_failure.load(Ordering::Acquire) {
            self.retired = true;
            self.retiring_since = None;
            self.attachment
                .capture_retired
                .store(true, Ordering::Release);
        }
    }
    pub(super) fn pump(
        &mut self,
        handle: &DeviceHandle<Context>,
        stop: &AtomicBool,
    ) -> Result<(), Error> {
        if self.is_retiring() || usb_stop_requested(stop) {
            return Ok(());
        }
        if let Some(pool) = self.feedforward.as_mut() {
            pool.pump(handle, stop)?;
        }
        if let Some(health) = self.implicit_feedforward.as_mut() {
            health.check(Instant::now())?;
        }
        if let Some(&head) = self.order.front() {
            for &index in self.order.iter().skip(1) {
                if !self.slots[head].completion_ready()
                    && self.slots[index].completion_ready()
                    && !self.reordered[index]
                {
                    self.reordered[index] = true;
                    self.attachment.reordered();
                }
            }
        }
        while let Some(&index) = self.order.front() {
            if usb_stop_requested(stop) {
                break;
            }
            let Some((status, completed, _)) = self.slots[index].take_completion() else {
                break;
            };
            self.order.pop_front();
            self.reordered[index] = false;
            let Some(completed) = completed else {
                self.slots[index].mark_completed();
                return Err(Error::Transfer("duplex callback timestamp missing".into()));
            };
            self.local_transfer_failure = false;
            if status != LIBUSB_TRANSFER_COMPLETED && status != LIBUSB_TRANSFER_NO_DEVICE {
                if let Ok((_, false)) = capture_stream::inspect_slot(
                    &self.slots[index],
                    LIBUSB_TRANSFER_COMPLETED,
                    &mut self.scratch,
                ) {
                    self.local_transfer_failure = self
                        .scratch
                        .iter()
                        .zip(&self.slots[index].packet_sizes)
                        .all(|(packet, &size)| {
                            packet.requested_bytes == size && packet.actual_bytes <= size
                        });
                }
            }
            let timing_allowed = self.feedforward.as_ref().map_or(true, |pool| {
                pool.accepts_capture_transfer(completed, self.slots[index].submitted_at)
            }) && self
                .implicit_feedforward
                .as_ref()
                .map_or(true, |health| health.accepts(completed));
            let result = if self.lock_delay.pending() {
                let whole_urb_allowed = timing_allowed
                    && self.slots[index].submitted_at.is_some_and(|submitted| {
                        self.feedforward
                            .as_ref()
                            .map_or(true, |pool| pool.accepts_capture(submitted))
                            && self
                                .implicit_feedforward
                                .as_ref()
                                .map_or(true, |health| health.accepts(submitted))
                    });
                let (stats, result) = capture_stream::discard_lock_delay_capture(
                    &self.slots[index],
                    status,
                    &mut self.scratch,
                    self.attachment.endpoint.format.bytes_per_frame(),
                    self.attachment.endpoint.service_us,
                    whole_urb_allowed,
                    &mut self.lock_delay,
                );
                self.attachment.deferred.record(stats);
                if let Err(error) = &result {
                    *self.attachment.error.lock() = Some(error.clone());
                }
                result
            } else if timing_allowed {
                // Only measured IN cadence can establish a no-control UAC1
                // rate. The feedforward word and declared lock delay merely
                // make this completion eligible to contribute to that proof.
                let admission = self.rate_proof.as_mut().map_or(Ok(true), |proof| {
                    proof.observe(
                        &self.attachment.endpoint,
                        &self.slots[index],
                        status,
                        completed,
                        &mut self.scratch,
                    )
                });
                match admission {
                    Ok(true) => {
                        self.attachment
                            .ingest(&self.slots[index], status, &mut self.scratch)
                    }
                    Ok(false) => self.attachment.discard_before_timing(
                        &self.slots[index],
                        status,
                        &mut self.scratch,
                    ),
                    Err(error) => Err(error),
                }
            } else {
                self.attachment
                    .discard_before_timing(&self.slots[index], status, &mut self.scratch)
            };
            self.slots[index].mark_completed();
            result?;
            if !usb_stop_requested(stop) {
                self.slots[index]
                    .submit_capture(
                        handle,
                        self.attachment.endpoint.address,
                        self.attachment.endpoint.packet_bytes,
                        None,
                    )
                    .map_err(|e| {
                        if crate::error::is_device_gone(&e) {
                            Error::DeviceLost
                        } else {
                            Error::Transfer(e)
                        }
                    })?;
                self.order.push_back(index);
            }
        }
        if !usb_stop_requested(stop) {
            if let Some(proof) = self.rate_proof.as_mut() {
                proof.check(Instant::now())?;
            }
        }
        Ok(())
    }
}

impl Drop for InputPool {
    fn drop(&mut self) {
        self.cancel();
    }
}

/// A duplex SWAP_RATES capture source: its SAM_FREQ control at the wire,
/// plus what must be proven before the one SET is sent.
trait SwapDuplexSource: clock::SwapSourceIo {
    /// The Clock Source descriptor's bmControls (UAC2 §4.7.2.1), or `None`
    /// when the endpoint's AudioControl descriptors do not carry it.
    fn controls(&self) -> Option<u8>;
    /// GET_RANGE of the source's SAM_FREQ control.
    fn read_ranges(&mut self) -> Result<Vec<SamplingFrequencySubrange>, String>;
}

/// The device steps `Attachment::configure_swap_capture_source` takes, so a
/// test can drive that call site's whole decision sequence.
trait SwapDuplexClock {
    /// The capture terminal's clock (`input_clock`).
    fn input_clock(&mut self, endpoint: &CaptureEndpoint) -> Option<ClockChoice>;
    /// `verify_uac2_clock_factors` of that clock.
    fn verify_factors(&mut self, clock: &ClockChoice) -> Result<(), String>;
    /// SAM_FREQ GET_CUR of the clock's source, raw.
    fn read_raw(&mut self, clock: &ClockChoice) -> Result<u32, String>;
    /// SAM_FREQ SET_CUR of exactly this wire value to the clock's source.
    fn write_wire(&mut self, clock: &ClockChoice, value: u32) -> Result<(), String>;
    /// SAM_FREQ GET_RANGE of the clock's source.
    fn read_ranges(
        &mut self,
        clock: &ClockChoice,
    ) -> Result<Vec<SamplingFrequencySubrange>, String>;
}

/// [`SwapDuplexClock`] over the device handle.
struct UsbSwapDuplexClock<'a> {
    claimed: &'a ClaimedHandle,
}
impl UsbSwapDuplexClock<'_> {
    fn source<'s>(&'s self, clock: &ClockChoice) -> clock::UsbSwapSource<'s> {
        clock::UsbSwapSource {
            handle: &self.claimed.handle,
            control: clock.control_interface,
            source: clock.source_id,
        }
    }
}
impl SwapDuplexClock for UsbSwapDuplexClock<'_> {
    fn input_clock(&mut self, endpoint: &CaptureEndpoint) -> Option<ClockChoice> {
        input_clock(self.claimed, endpoint)
    }
    fn verify_factors(&mut self, clock: &ClockChoice) -> Result<(), String> {
        verify_uac2_clock_factors(&self.claimed.handle, clock)
    }
    fn read_raw(&mut self, clock: &ClockChoice) -> Result<u32, String> {
        clock::SwapSourceIo::read_raw(&mut self.source(clock))
    }
    fn write_wire(&mut self, clock: &ClockChoice, value: u32) -> Result<(), String> {
        clock::SwapSourceIo::write_wire(&mut self.source(clock), value)
    }
    fn read_ranges(
        &mut self,
        clock: &ClockChoice,
    ) -> Result<Vec<SamplingFrequencySubrange>, String> {
        clock::get_uac2_sampling_frequency_ranges(
            &self.claimed.handle,
            clock.control_interface,
            clock.source_id,
        )
    }
}

/// One clock's source as a [`SwapDuplexSource`], with the bmControls its
/// descriptor carries.
struct SwapDuplexClockSource<'a, T: SwapDuplexClock> {
    usb: &'a mut T,
    clock: &'a ClockChoice,
    controls: Option<u8>,
}
impl<T: SwapDuplexClock> clock::SwapSourceIo for SwapDuplexClockSource<'_, T> {
    fn read_raw(&mut self) -> Result<u32, String> {
        self.usb.read_raw(self.clock)
    }
    fn write_wire(&mut self, value: u32) -> Result<(), String> {
        self.usb.write_wire(self.clock, value)
    }
}
impl<T: SwapDuplexClock> SwapDuplexSource for SwapDuplexClockSource<'_, T> {
    fn controls(&self) -> Option<u8> {
        self.controls
    }
    fn read_ranges(&mut self) -> Result<Vec<SamplingFrequencySubrange>, String> {
        self.usb.read_ranges(self.clock)
    }
}

/// `Attachment::configure_swap_capture_source` over [`SwapDuplexClock`]:
/// resolves the capture clock, decides whether its root is playback's
/// (`playback_clock`), proves a distinct root's factors, reads the source's
/// bmControls from the endpoint's own AudioControl descriptors and hands the
/// SET to `program_swap_duplex_source`, which records the raw original in
/// `original_rate` before it. Returns the clock.
fn configure_swap_capture_source_with(
    usb: &mut impl SwapDuplexClock,
    endpoint: &CaptureEndpoint,
    playback_clock: Option<&ClockChoice>,
    original_rate: &Mutex<Option<(ClockChoice, u32, u32, bool)>>,
) -> Result<ClockChoice, Error> {
    let clock = usb
        .input_clock(endpoint)
        .ok_or_else(|| Error::Control("capture clock disappeared".into()))?;
    let target = capture_source_rate(endpoint, Some(&clock))?;
    let shared_root = playback_clock.is_some_and(|output| {
        (output.control_interface, output.source_id) == (clock.control_interface, clock.source_id)
    });
    if !shared_root {
        usb.verify_factors(&clock).map_err(Error::Control)?;
    }
    let multiplied = clock::has_multiplier(Some(&clock));
    // The source's bmControls, from the endpoint's own AudioControl
    // descriptors (`input_clock` resolves the source in that interface).
    let controls = capture_stream::uac2_clock_source_descriptor(
        &endpoint.control_descriptors,
        clock.source_id,
    )
    .map(|source| source[5]);
    program_swap_duplex_source(
        &mut SwapDuplexClockSource {
            usb,
            clock: &clock,
            controls,
        },
        shared_root,
        target,
        endpoint.format.sample_rate(),
        multiplied,
        |original| *original_rate.lock() = Some((clock.clone(), original, target, true)),
    )?;
    Ok(clock)
}

/// The SET a duplex attachment sends a SWAP_RATES capture source
/// (`Attachment::configure_swap_capture_source`). A root shared with playback
/// is playback's and takes nothing here. Otherwise a multiplied clock and
/// `Quirk::RequireVerifiedRate` refuse before any write
/// (`capture_stream::swap_capture_gate`), as does a source that is not
/// host-programmable (bmControls SAM_FREQ D1..0 != 0b11, UAC2 §4.7.2.1;
/// Linux never writes it, clock.c:606-610) or whose GET_RANGE does not serve
/// `target` (`clock::capture_ranges_serve`, the capture route transaction's
/// proof; the non-swap capture path refuses both too). The raw original goes to
/// `record_original` before the SET (a SET that fails or times out may have
/// taken effect, and cleanup then writes it back raw), and the source takes
/// exactly one swapped SET, whatever its raw GET_CUR reads
/// (references/linux/sound/usb/clock.c:612-613, 672-677).
fn program_swap_duplex_source(
    io: &mut impl SwapDuplexSource,
    shared_root: bool,
    target: u32,
    requested: u32,
    multiplied: bool,
    record_original: impl FnOnce(u32),
) -> Result<(), Error> {
    if shared_root {
        return Ok(());
    }
    capture_stream::swap_capture_gate(requested, multiplied)?;
    if !matches!(io.controls(), Some(controls) if controls & 3 == 3) {
        return Err(Error::ClockUnverified {
            requested_hz: requested,
            reported_hz: None,
        });
    }
    let ranges = io.read_ranges().map_err(Error::Control)?;
    if !clock::capture_ranges_serve(&ranges, target) {
        return Err(Error::Unsupported {
            reason: "capture source does not support the exact requested rate".into(),
            offered: vec![],
        });
    }
    let original = io.read_raw().map_err(Error::Control)?;
    record_original(original);
    clock::program_swap_source(io, target).map_err(Error::Control)
}

/// Pair an already negotiated output with an exact capture request under the
/// one session gate. Refuse stale negotiation instead of changing a clock
/// before the capture endpoint has been selected.
pub(crate) fn open(
    expected: &crate::StreamFormat,
    request: &CaptureRequest,
    capacity: usize,
    events: EventSink,
) -> Result<(StreamHandle, CaptureHandle), Error> {
    if !api::negotiation_matches(expected) {
        return Err(Error::InvalidState(
            "duplex playback negotiation is stale; negotiate again".into(),
        ));
    }
    let mut output =
        stream_open::start_stream_with_capture(events, expected, Some((request, capacity)))?;
    let capture = output
        .capture
        .take()
        .expect("duplex start returns capture attachment");
    Ok((output, capture))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock_resolution::ClockResolution;

    /// A SWAP_RATES capture source: logs each wire value, reads back `raw`.
    struct SwapSource {
        raw: u32,
        writes: Vec<u32>,
        controls: Option<u8>,
        ranges: Result<Vec<SamplingFrequencySubrange>, String>,
    }
    impl SwapSource {
        /// A programmable source (bmControls SAM_FREQ 0b11) whose GET_RANGE
        /// serves 44.1, 48 and 96 kHz.
        fn new(raw: u32) -> Self {
            Self {
                raw,
                writes: vec![],
                controls: Some(0b0000_0111),
                ranges: Ok([44_100, 48_000, 96_000]
                    .map(|rate| SamplingFrequencySubrange {
                        min: rate,
                        max: rate,
                        res: 0,
                    })
                    .to_vec()),
            }
        }
    }
    impl clock::SwapSourceIo for SwapSource {
        fn read_raw(&mut self) -> Result<u32, String> {
            Ok(self.raw)
        }
        fn write_wire(&mut self, value: u32) -> Result<(), String> {
            self.writes.push(value);
            self.raw = value;
            Ok(())
        }
    }
    impl SwapDuplexSource for SwapSource {
        fn controls(&self) -> Option<u8> {
            self.controls
        }
        fn read_ranges(&mut self) -> Result<Vec<SamplingFrequencySubrange>, String> {
            self.ranges.clone()
        }
    }

    fn with_nai24<T>(quirks: Vec<crate::Quirk>, test: impl FnOnce() -> T) -> T {
        let context = super::super::context::SessionContext::unregistered();
        let _entered = context.enter();
        let config = crate::DacConfig {
            quirk_policy: crate::QuirkPolicy::SourceBacked,
            quirks: vec![crate::config::QuirkOverride {
                vendor_id: 0x3703,
                product_id: 0x2000,
                name_contains: None,
                quirks,
            }],
            ..crate::DacConfig::default()
        };
        crate::settings::install(crate::settings::Settings::for_device(
            config,
            &crate::DeviceInfo::new(0x3703, 0x2000, "NAI-24"),
        ));
        crate::settings::install_descriptor_identity(0x3703, 0x2000, 0x0100);
        test()
    }

    // CLK-5 duplex: a distinct capture source on a SWAP_RATES device takes
    // exactly one swapped SET (references/linux/sound/usb/clock.c:612-613),
    // also when its raw GET_CUR already reads the request; the raw original
    // is kept before the SET and handed back raw on close, with no read-back
    // compared (clock.c:672-677). A root shared with playback takes nothing.
    #[test]
    fn swap_rates_duplex_capture_sends_one_swapped_set_and_restores_raw() {
        with_nai24(vec![], || {
            assert!(clock::swap_base_rates());
            for raw in [48_000, 96_000] {
                let mut io = SwapSource::new(raw);
                let mut original = None;
                assert_eq!(
                    program_swap_duplex_source(&mut io, false, 48_000, 48_000, false, |o| {
                        original = Some(o)
                    }),
                    Ok(())
                );
                assert_eq!(original, Some(raw), "the raw original, read before the SET");
                assert_eq!(io.writes, [44_100], "one SET, the partner rate");
                assert_eq!(clock::restore_swap_source(&mut io, raw), Ok(()));
                assert_eq!(io.writes, [44_100, raw], "the original back, raw");
            }
            let mut shared = SwapSource::new(48_000);
            shared.controls = Some(0b01);
            assert_eq!(
                program_swap_duplex_source(&mut shared, true, 48_000, 48_000, false, |_| {
                    panic!("playback owns a shared root")
                }),
                Ok(())
            );
            assert!(shared.writes.is_empty());
        });
    }

    // Refusals that hold either way refuse before any write.
    #[test]
    fn swap_rates_duplex_capture_refuses_a_multiplied_clock_and_require_verified_rate() {
        with_nai24(vec![], || {
            let mut io = SwapSource::new(48_000);
            assert!(matches!(
                program_swap_duplex_source(&mut io, false, 48_000, 48_000, true, |_| {
                    panic!("nothing recorded")
                }),
                Err(Error::ClockUnverified { .. })
            ));
            assert!(io.writes.is_empty());
        });
        with_nai24(vec![crate::Quirk::RequireVerifiedRate], || {
            let mut io = SwapSource::new(48_000);
            assert!(matches!(
                program_swap_duplex_source(&mut io, false, 48_000, 48_000, false, |_| {
                    panic!("nothing recorded")
                }),
                Err(Error::ClockUnverified { .. })
            ));
            assert!(io.writes.is_empty());
        });
    }
    // A distinct source is written only when it is host-programmable
    // (bmControls SAM_FREQ D1..0 = 0b11, UAC2 §4.7.2.1; Linux never writes a
    // read-only source, references/linux/sound/usb/clock.c:606-610) and its
    // GET_RANGE serves the target rate, as the non-swap capture path and the
    // capture route transaction require: refused before the original is
    // recorded and before any SET.
    #[test]
    fn swap_rates_duplex_capture_refuses_a_read_only_or_unranged_source() {
        with_nai24(vec![], || {
            let refuse = |io: &mut SwapSource| {
                let result = program_swap_duplex_source(io, false, 48_000, 48_000, false, |_| {
                    panic!("no original recorded before a refusal")
                });
                assert!(io.writes.is_empty(), "no SET");
                result
            };
            for controls in [None, Some(0b00), Some(0b01), Some(0b10), Some(0b0000_0101)] {
                let mut io = SwapSource::new(48_000);
                io.controls = controls;
                assert!(
                    matches!(refuse(&mut io), Err(Error::ClockUnverified { .. })),
                    "bmControls {controls:?}"
                );
            }
            let mut miss = SwapSource::new(48_000);
            miss.ranges = Ok(vec![SamplingFrequencySubrange {
                min: 44_100,
                max: 44_100,
                res: 0,
            }]);
            assert!(
                matches!(refuse(&mut miss), Err(Error::Unsupported { .. })),
                "GET_RANGE misses 48 kHz"
            );
            let mut empty = SwapSource::new(48_000);
            empty.ranges = Ok(vec![]);
            assert!(
                matches!(refuse(&mut empty), Err(Error::Unsupported { .. })),
                "empty GET_RANGE"
            );
            let mut failed = SwapSource::new(48_000);
            failed.ranges = Err("stall".into());
            assert_eq!(
                refuse(&mut failed),
                Err(Error::Control("stall".into())),
                "GET_RANGE failed"
            );
        });
    }
    /// One device step `configure_swap_capture_source_with` took.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum ClockStep {
        InputClock,
        VerifyFactors,
        ReadRaw,
        Ranges,
        Write(u32),
    }
    /// The capture clock of a SWAP_RATES device as the duplex attachment
    /// reaches it: logs every step, in order; a SET is read back raw.
    struct FakeSwapClock {
        clock: Option<ClockChoice>,
        raw: u32,
        ranges: Result<Vec<SamplingFrequencySubrange>, String>,
        steps: Vec<ClockStep>,
    }
    impl FakeSwapClock {
        /// Source 10 of `uac2_capture_endpoint`, reading `raw`, whose
        /// GET_RANGE serves 44.1, 48 and 96 kHz.
        fn new(raw: u32) -> Self {
            Self {
                clock: Some(clock(0, 10)),
                raw,
                ranges: SwapSource::new(raw).ranges,
                steps: vec![],
            }
        }
        fn wrote(&self) -> bool {
            self.steps.iter().any(|s| matches!(s, ClockStep::Write(_)))
        }
    }
    impl SwapDuplexClock for FakeSwapClock {
        fn input_clock(&mut self, _: &CaptureEndpoint) -> Option<ClockChoice> {
            self.steps.push(ClockStep::InputClock);
            self.clock.clone()
        }
        fn verify_factors(&mut self, _: &ClockChoice) -> Result<(), String> {
            self.steps.push(ClockStep::VerifyFactors);
            Ok(())
        }
        fn read_raw(&mut self, _: &ClockChoice) -> Result<u32, String> {
            self.steps.push(ClockStep::ReadRaw);
            Ok(self.raw)
        }
        fn write_wire(&mut self, _: &ClockChoice, value: u32) -> Result<(), String> {
            self.steps.push(ClockStep::Write(value));
            self.raw = value;
            Ok(())
        }
        fn read_ranges(
            &mut self,
            _: &ClockChoice,
        ) -> Result<Vec<SamplingFrequencySubrange>, String> {
            self.steps.push(ClockStep::Ranges);
            self.ranges.clone()
        }
    }
    /// The 48 kHz UAC2 capture endpoint whose Clock Source 10 descriptor
    /// carries `controls` as bmControls (UAC2 §4.7.2.1).
    fn swap_endpoint(controls: u8) -> CaptureEndpoint {
        let mut endpoint = capture_stream::tests::uac2_capture_endpoint();
        let at = endpoint
            .control_descriptors
            .windows(4)
            .position(|d| d == [8, 0x24, 0x0a, 10])
            .expect("Clock Source 10");
        endpoint.control_descriptors[at + 5] = controls;
        endpoint
    }
    type Original = Mutex<Option<(ClockChoice, u32, u32, bool)>>;

    // CLK-5 duplex, at the call site (`Attachment::configure_swap_capture_source`):
    // a distinct source whose descriptor says host-programmable takes exactly
    // one swapped SET (references/linux/sound/usb/clock.c:612-613), also when
    // its raw GET_CUR already reads the request (no clock.c:654-660 skip),
    // after its factors, GET_RANGE and raw original; the original is recorded
    // raw, before the SET. A root playback owns takes no step after the clock
    // is resolved.
    #[test]
    fn the_duplex_swap_call_site_sends_one_swapped_set_after_its_proofs() {
        use ClockStep::*;
        with_nai24(vec![], || {
            let endpoint = swap_endpoint(0b0111);
            assert_eq!(endpoint.protocol, 0x20);
            assert_eq!(endpoint.format.sample_rate(), 48_000);
            for raw in [48_000, 96_000] {
                let mut usb = FakeSwapClock::new(raw);
                let original: Original = Mutex::new(None);
                assert_eq!(
                    configure_swap_capture_source_with(&mut usb, &endpoint, None, &original),
                    Ok(clock(0, 10))
                );
                assert_eq!(
                    usb.steps,
                    [
                        InputClock,
                        VerifyFactors,
                        Ranges,
                        ReadRaw,
                        Write(44_100),
                        ReadRaw
                    ],
                    "raw {raw}"
                );
                assert_eq!(*original.lock(), Some((clock(0, 10), raw, 48_000, true)));
            }
            let mut usb = FakeSwapClock::new(48_000);
            let original: Original = Mutex::new(None);
            let playback = clock(0, 10);
            assert_eq!(
                configure_swap_capture_source_with(&mut usb, &endpoint, Some(&playback), &original),
                Ok(clock(0, 10))
            );
            assert_eq!(usb.steps, [InputClock], "playback owns a shared root");
            assert_eq!(*original.lock(), None);
            // A playback clock on another source is no shared root.
            let mut usb = FakeSwapClock::new(48_000);
            let other = clock(0, 11);
            assert_eq!(
                configure_swap_capture_source_with(&mut usb, &endpoint, Some(&other), &original),
                Ok(clock(0, 10))
            );
            assert_eq!(
                usb.steps.iter().filter(|s| matches!(s, Write(_))).count(),
                1
            );
        });
    }

    // At the call site, what refuses refuses before the original is recorded
    // and before any SET: Quirk::RequireVerifiedRate and a multiplied clock
    // (`capture_stream::swap_capture_gate`), a source whose descriptor is not
    // host-programmable or is missing (bmControls SAM_FREQ D1..0 != 0b11, UAC2
    // §4.7.2.1; references/linux/sound/usb/clock.c:606-610), a GET_RANGE that
    // misses the target or is empty (Unsupported) or fails (Control), and a
    // clock that no longer resolves.
    #[test]
    fn the_duplex_swap_call_site_refuses_before_any_write() {
        use ClockStep::*;
        let refuse = |usb: &mut FakeSwapClock, endpoint: &CaptureEndpoint| {
            let original: Original = Mutex::new(None);
            let result = configure_swap_capture_source_with(usb, endpoint, None, &original);
            assert!(!usb.wrote(), "no SET: {:?}", usb.steps);
            assert_eq!(*original.lock(), None, "no original recorded");
            result
        };
        with_nai24(vec![crate::Quirk::RequireVerifiedRate], || {
            let mut usb = FakeSwapClock::new(48_000);
            assert!(matches!(
                refuse(&mut usb, &swap_endpoint(0b0111)),
                Err(Error::ClockUnverified {
                    requested_hz: 48_000,
                    reported_hz: None
                })
            ));
            assert_eq!(usb.steps, [InputClock, VerifyFactors]);
        });
        with_nai24(vec![], || {
            let endpoint = swap_endpoint(0b0111);
            let mut multiplied = FakeSwapClock::new(48_000);
            let mut choice = clock(0, 10);
            choice.path.push(crate::clock_resolution::ClockHop {
                id: 8,
                kind: crate::clock_resolution::ClockHopKind::RateMultiplier {
                    numerator: 1,
                    denominator: 1,
                },
            });
            multiplied.clock = Some(choice);
            assert!(matches!(
                refuse(&mut multiplied, &endpoint),
                Err(Error::ClockUnverified { .. })
            ));
            assert_eq!(multiplied.steps, [InputClock, VerifyFactors]);
            for controls in [0b0000, 0b0001, 0b0010, 0b0101] {
                let mut usb = FakeSwapClock::new(48_000);
                assert!(
                    matches!(
                        refuse(&mut usb, &swap_endpoint(controls)),
                        Err(Error::ClockUnverified { .. })
                    ),
                    "bmControls {controls:#06b}"
                );
                assert_eq!(usb.steps, [InputClock, VerifyFactors]);
            }
            let mut undescribed = FakeSwapClock::new(48_000);
            undescribed.clock = Some(clock(0, 11));
            assert!(matches!(
                refuse(&mut undescribed, &endpoint),
                Err(Error::ClockUnverified { .. })
            ));
            let mut miss = FakeSwapClock::new(48_000);
            miss.ranges = Ok(vec![SamplingFrequencySubrange {
                min: 44_100,
                max: 44_100,
                res: 0,
            }]);
            assert!(matches!(
                refuse(&mut miss, &endpoint),
                Err(Error::Unsupported { .. })
            ));
            assert_eq!(miss.steps, [InputClock, VerifyFactors, Ranges]);
            let mut empty = FakeSwapClock::new(48_000);
            empty.ranges = Ok(vec![]);
            assert!(matches!(
                refuse(&mut empty, &endpoint),
                Err(Error::Unsupported { .. })
            ));
            let mut failed = FakeSwapClock::new(48_000);
            failed.ranges = Err("stall".into());
            assert_eq!(
                refuse(&mut failed, &endpoint),
                Err(Error::Control("stall".into()))
            );
            let mut gone = FakeSwapClock::new(48_000);
            gone.clock = None;
            assert_eq!(
                refuse(&mut gone, &endpoint),
                Err(Error::Control("capture clock disappeared".into()))
            );
            assert_eq!(gone.steps, [InputClock]);
        });
    }
    #[test]
    fn uac1_rates_require_a_common_cadence_only_within_the_same_proven_function() {
        assert!(uac1_pair_rates(0, 0, 48_000, 48_000).is_ok());
        assert!(uac1_pair_rates(0, 0, 48_000, 44_100).is_err());
        assert!(uac1_pair_rates(0, 3, 48_000, 44_100).is_ok());
    }
    #[test]
    fn uac1_rollback_preserves_frequency_drift_and_accepts_shared_root_effects() {
        // A sibling endpoint may already have restored a common root, or may
        // have moved it to the committed target without its own SET_CUR.
        assert!(uac1_restore_owned(44_100, 48_000, 44_100));
        assert!(uac1_restore_owned(44_100, 48_000, 48_000));
        assert!(!uac1_restore_owned(44_100, 48_000, 96_000));
        assert!(!uac1_restore_owned(44_100, 48_000, 0));
        let endpoint = Uac1EndpointRate {
            interface: 1,
            address: 1,
            original: Some(44_100),
            target: 48_000,
            observed: Some(47_999),
            may_have_changed: true,
        };
        assert!(uac1_endpoint_owned(&endpoint, 47_999));
        assert!(!uac1_endpoint_owned(&endpoint, 47_998));
    }
    fn with_device<T>(
        config: crate::DacConfig,
        vendor: u16,
        product: u16,
        test: impl FnOnce() -> T,
    ) -> T {
        let context = super::super::context::SessionContext::unregistered();
        let _entered = context.enter();
        crate::settings::install(crate::settings::Settings::for_device(
            config,
            &crate::DeviceInfo::new(vendor, product, "duplex"),
        ));
        crate::settings::install_descriptor_identity(vendor, product, 0x0100);
        test()
    }
    const PROGRAMMABLE: Uac1PlaybackRateProfile = Uac1PlaybackRateProfile {
        sampling_control: Some(true),
        fixed_at_request: false,
        host_paced_at_request: false,
        ep_general: true,
    };
    const ACKED: Uac1SetEvidence = Uac1SetEvidence {
        attempted: true,
        succeeded: true,
        reported: None,
    };
    fn refused(result: Result<bool, Error>, rate: u32) -> bool {
        matches!(result, Err(Error::ClockUnverified { requested_hz, .. }) if requested_hz == rate)
    }
    // CAP-1: the MS USB Link headset (045e:083c) carries GET_SAMPLE_RATE
    // (references/linux/sound/usb/quirks.c:2511-2513), so Linux never reads
    // either endpoint rate (clock.c:495-498) and runs both directions. Under
    // the default config the pair needs no original GET_CUR and opens in the
    // playback open's unverified tier; a failed SET with no proof and a
    // different positive rate still refuse in either direction.
    #[test]
    fn a_get_sample_rate_headset_duplexes_unverified_by_default() {
        with_device(crate::DacConfig::default(), 0x045e, 0x083c, || {
            assert_eq!(
                uac1_duplex_original_rate(Err(Error::Control("omitted".into()))),
                Ok(None)
            );
            assert_eq!(uac1_duplex_original_rate(Ok(48_000)), Ok(Some(48_000)));
            assert_eq!(
                uac1_duplex_original_rate(Err(Error::DeviceLost)),
                Err(Error::DeviceLost)
            );
            let admit = |output, input| {
                uac1_duplex_admission(PROGRAMMABLE, 48_000, output, true, 48_000, input)
            };
            assert_eq!(admit(ACKED, ACKED), Ok(false));
            let zero = Uac1SetEvidence {
                reported: Some(0),
                ..ACKED
            };
            assert_eq!(admit(zero, zero), Ok(false));
            let stalled = Uac1SetEvidence {
                succeeded: false,
                ..ACKED
            };
            let other = Uac1SetEvidence {
                reported: Some(44_100),
                ..ACKED
            };
            for (output, input) in [
                (stalled, ACKED),
                (ACKED, stalled),
                (other, ACKED),
                (ACKED, other),
            ] {
                assert!(refused(admit(output, input), 48_000));
            }
            let exact = Uac1SetEvidence {
                reported: Some(48_000),
                ..ACKED
            };
            assert_eq!(admit(exact, exact), Ok(true));
            // A capture rate known only in the unverified tier stays unverified
            // when the playback side reads back exactly.
            assert_eq!(admit(exact, ACKED), Ok(false));
            // A capture endpoint without rate control needs no SET.
            let untouched = Uac1SetEvidence {
                attempted: false,
                succeeded: false,
                reported: None,
            };
            assert_eq!(
                uac1_duplex_admission(PROGRAMMABLE, 48_000, ACKED, false, 48_000, untouched),
                Ok(true)
            );
        });
    }
    // A pair with no row keeps the playback rule by default.
    #[test]
    fn an_unlisted_uac1_duplex_still_needs_readable_rates_by_default() {
        with_device(crate::DacConfig::default(), 0x1209, 0x0001, || {
            assert!(uac1_duplex_original_rate(Err(Error::Control("stall".into()))).is_err());
            assert!(refused(
                uac1_duplex_admission(PROGRAMMABLE, 48_000, ACKED, true, 48_000, ACKED),
                48_000
            ));
        });
        let relaxed = crate::DacConfig {
            require_verified_rate: false,
            ..crate::DacConfig::default()
        };
        with_device(relaxed, 0x1209, 0x0001, || {
            assert_eq!(
                uac1_duplex_original_rate(Err(Error::Control("stall".into()))),
                Ok(None)
            );
            assert_eq!(
                uac1_duplex_admission(PROGRAMMABLE, 48_000, ACKED, true, 48_000, ACKED),
                Ok(false)
            );
        });
    }
    fn clock(control_interface: u8, source_id: u8) -> ClockChoice {
        ClockChoice {
            control_interface,
            source_id,
            path: vec![],
            resolution: ClockResolution::Resolved,
        }
    }
    #[test]
    fn isolation_requires_separate_resolved_direct_control_functions() {
        use crate::clock_resolution::{ClockHop, ClockHopKind};
        let mut input = clock(2, 4);
        input.path = vec![
            ClockHop {
                id: 7,
                kind: ClockHopKind::Terminal,
            },
            ClockHop {
                id: 4,
                kind: ClockHopKind::Source,
            },
        ];
        let mut output = clock(1, 5);
        output.path = vec![
            ClockHop {
                id: 8,
                kind: ClockHopKind::Terminal,
            },
            ClockHop {
                id: 5,
                kind: ClockHopKind::Source,
            },
        ];
        assert!(independent_capture_admission(
            [true; 7],
            Some(&input),
            Some(&output),
            2
        ));
        for index in 0..7 {
            let mut conditions = [true; 7];
            conditions[index] = false;
            assert!(!independent_capture_admission(
                conditions,
                Some(&input),
                Some(&output),
                2
            ));
        }
        assert!(!independent_capture_admission(
            [true; 7],
            None,
            Some(&output),
            2
        ));
        assert!(independent_direct_clocks(&input, &output, 2));
        assert!(!independent_direct_clocks(&input, &output, 3));
        output.control_interface = 2;
        assert!(!independent_direct_clocks(&input, &output, 2));
        output.control_interface = 1;
        output.resolution = ClockResolution::FallbackFirstSource;
        assert!(!independent_direct_clocks(&input, &output, 2));
    }
    #[test]
    fn implicit_feedforward_drops_capture_until_accepted_playback_timing() {
        let at = Instant::now();
        let mut health = ImplicitFeedforwardHealth::new();
        assert!(!health.accepts(at));
        // Polling before OUT launch cannot consume the startup deadline.
        assert!(health.check(at + Duration::from_secs(30)).is_ok());
        health.submitted(at, Duration::from_millis(8));
        assert!(!health.accepts(at + Duration::from_millis(1)));
        let first = at + Duration::from_millis(8);
        health.completed(first).unwrap();
        assert!(!health.accepts(first - Duration::from_millis(1)));
        assert!(health.accepts(first));
        assert!(!health.accepts(first + Duration::from_millis(100)));
        // Out-of-order callbacks never move the freshness anchor backward.
        health.completed(at + Duration::from_millis(24)).unwrap();
        health.completed(at + Duration::from_millis(16)).unwrap();
        assert_eq!(health.latest, Some(at + Duration::from_millis(24)));
        assert!(health.accepts(at + Duration::from_millis(120)));
    }
    #[test]
    fn implicit_feedforward_recovery_drops_the_buffered_stale_gap() {
        let at = Instant::now();
        let mut health = ImplicitFeedforwardHealth::new();
        health.submitted(at, Duration::from_millis(8));
        health.completed(at + Duration::from_millis(8)).unwrap();
        assert!(health.accepts(at + Duration::from_millis(9)));
        health.completed(at + Duration::from_millis(300)).unwrap();
        assert!(!health.accepts(at + Duration::from_millis(200)));
        assert!(!health.accepts(at + Duration::from_millis(299)));
        assert!(health.accepts(at + Duration::from_millis(300)));
        // A late older callback cannot reopen the previous qualification epoch.
        health.completed(at + Duration::from_millis(16)).unwrap();
        assert!(!health.accepts(at + Duration::from_millis(200)));
        assert_eq!(health.latest, Some(at + Duration::from_millis(300)));
    }
    #[test]
    fn implicit_feedforward_startup_and_loss_are_terminal() {
        let at = Instant::now();
        let mut startup = ImplicitFeedforwardHealth::new();
        startup.submitted(at, Duration::from_millis(8));
        // Replenishing silence or a second submit cannot extend startup.
        startup.submitted(at + Duration::from_millis(400), Duration::from_millis(8));
        assert!(startup.check(at + Duration::from_millis(500)).is_err());
        assert!(startup.completed(at + Duration::from_millis(501)).is_err());
        assert!(!startup.accepts(at + Duration::from_millis(502)));
        let mut stale = ImplicitFeedforwardHealth::new();
        stale.submitted(at, Duration::from_millis(8));
        stale.completed(at + Duration::from_millis(8)).unwrap();
        assert!(stale.check(at + Duration::from_millis(1008)).is_err());
        assert!(stale.completed(at + Duration::from_millis(1009)).is_err());
        assert!(!stale.accepts(at + Duration::from_millis(1010)));
    }
    #[test]
    fn implicit_deadlines_account_for_composed_transfer_duration_with_a_bound() {
        let mut health = ImplicitFeedforwardHealth::new();
        health.submitted(Instant::now(), Duration::from_millis(300));
        assert_eq!(health.startup, Duration::from_millis(600));
        assert_eq!(health.fresh, Duration::from_millis(500));
        let mut sparse = ImplicitFeedforwardHealth::new();
        sparse.submitted(Instant::now(), Duration::from_secs(10));
        assert_eq!(sparse.startup, Duration::from_secs(1));
        assert_eq!(sparse.fresh, Duration::from_millis(500));
    }
    #[test]
    fn independently_resolved_paths_cannot_disagree_about_a_shared_selector() {
        use crate::clock_resolution::{ClockHop, ClockHopKind};
        let mut out = clock(0, 4);
        let mut input = clock(0, 5);
        out.path.push(ClockHop {
            id: 8,
            kind: ClockHopKind::Selector {
                selected_pin: 1,
                pin_count: 2,
            },
        });
        input.path.push(ClockHop {
            id: 8,
            kind: ClockHopKind::Selector {
                selected_pin: 2,
                pin_count: 2,
            },
        });
        assert!(clock_pair(Some(&out), Some(&input), 48_000, 96_000).is_err());
    }
    #[test]
    fn retirement_acknowledgment_belongs_to_the_pair() {
        let retired = Arc::new(AtomicBool::new(false));
        let guard = Retirement(retired.clone());
        assert!(!retired.load(Ordering::Acquire));
        drop(guard);
        assert!(retired.load(Ordering::Acquire));
    }
    #[test]
    fn capture_root_conversion_requires_proven_factors() {
        use crate::clock_resolution::{ClockHop, ClockHopKind};
        let mut input = clock(0, 4);
        input.path.push(ClockHop {
            id: 8,
            kind: ClockHopKind::Multiplier,
        });
        assert!(uac2_clock_ratio(Some(&input)).is_err());
        input.path[0].kind = ClockHopKind::RateMultiplier {
            numerator: 2,
            denominator: 1,
        };
        assert_eq!(
            uac2_clock_ratio(Some(&input))
                .unwrap()
                .source_rate(96_000)
                .unwrap(),
            48_000
        );
        assert!(uac2_clock_ratio(Some(&input))
            .unwrap()
            .source_rate(44_101)
            .is_none());
    }
    #[test]
    fn shared_factor_snapshots_must_agree_even_at_equal_effective_ratio() {
        use crate::clock_resolution::{ClockHop, ClockHopKind};
        let mut output = clock(0, 4);
        let mut input = clock(0, 4);
        output.path.push(ClockHop {
            id: 8,
            kind: ClockHopKind::RateMultiplier {
                numerator: 2,
                denominator: 2,
            },
        });
        input.path.push(ClockHop {
            id: 8,
            kind: ClockHopKind::RateMultiplier {
                numerator: 1,
                denominator: 1,
            },
        });
        assert!(clock_pair(Some(&output), Some(&input), 48_000, 48_000).is_err());
    }
    #[test]
    fn shared_sources_accept_different_wire_cadences_only_at_the_same_source_rate() {
        use crate::clock_resolution::{ClockHop, ClockHopKind};
        let mut output = clock(0, 4);
        output.path.push(ClockHop {
            id: 8,
            kind: ClockHopKind::RateMultiplier {
                numerator: 2,
                denominator: 1,
            },
        });
        let input = clock(0, 4);
        let output_source = uac2_clock_ratio(Some(&output))
            .unwrap()
            .source_rate(96_000)
            .unwrap();
        assert!(clock_pair(Some(&output), Some(&input), output_source, 48_000).is_ok());
        // Equal wire rates can conflict when only one path multiplies them.
        let output_source = uac2_clock_ratio(Some(&output))
            .unwrap()
            .source_rate(48_000)
            .unwrap();
        assert!(clock_pair(Some(&output), Some(&input), output_source, 48_000).is_err());
    }

    #[test]
    fn shared_clocks_refuse_different_rates_independent_sources_preserve_them() {
        let a = clock(0, 4);
        let b = clock(0, 5);
        let c = clock(2, 4);
        assert!(clock_pair(Some(&a), Some(&a), 48_000, 48_000).is_ok());
        assert!(clock_pair(Some(&a), Some(&a), 48_000, 96_000).is_err());
        assert!(clock_pair(Some(&a), Some(&b), 48_000, 96_000).is_ok());
        assert!(clock_pair(Some(&a), Some(&c), 48_000, 96_000).is_ok());
        assert!(clock_pair(None, Some(&a), 48_000, 48_000).is_err());
        let fallback = ClockChoice {
            resolution: ClockResolution::FallbackFirstSource,
            ..a.clone()
        };
        assert!(clock_pair(Some(&fallback), Some(&b), 48_000, 48_000).is_err());
    }
}
