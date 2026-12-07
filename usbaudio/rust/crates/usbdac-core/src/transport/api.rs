//! The crate-internal facade the public `Dac`/`DacStream` layer calls: it turns
//! [`StreamRequest`]s into the transport's playback formats, runs the two-phase
//! negotiate/open flow and summarises the descriptor scan as [`Capabilities`].

use super::*;
use crate::capabilities::{AltFormat, AltSetting, Capabilities, LinkSpeed, UacVersion};
use crate::error::Error;
use crate::events::EventSink;
use crate::format::{Encoding, RatePolicy, StreamFormat, StreamRequest};

/// Typical DoP carriers: DSD64, DSD128, DSD256 and DSD512 at 16 DSD bits per
/// PCM frame.
const DOP_CARRIER_RATES: [u32; 4] = [176_400, 352_800, 705_600, 1_411_200];

const MIN_NATIVE_DSD_BIT_RATE: u32 = 2_822_400;

fn valid_native_dsd_bit_rate(bit_rate: u32) -> bool {
    bit_rate >= MIN_NATIVE_DSD_BIT_RATE && bit_rate % 32 == 0
}

fn native_dsd_minimum_fits(
    capacity: usize,
    interval_us: u32,
    channels: u16,
    word_bytes: u8,
) -> bool {
    if !(1..=32).contains(&channels) || !matches!(word_bytes, 1 | 2 | 4) || interval_us == 0 {
        return false;
    }
    let wire_rate = MIN_NATIVE_DSD_BIT_RATE / (u32::from(word_bytes) * 8);
    capacity
        >= required_max_packet_bytes(
            wire_rate,
            interval_us,
            usize::from(channels) * usize::from(word_bytes),
        )
}

fn native_dsd_bit_rate(wire_rate: u32, word_bytes: u8) -> Option<u32> {
    wire_rate
        .checked_mul(8)?
        .checked_mul(u32::from(word_bytes))
        .filter(|bit_rate| valid_native_dsd_bit_rate(*bit_rate))
}

/// The transport format a request asks for.
pub(crate) fn playback_format_from_request(
    request: &StreamRequest,
) -> Result<PlaybackFormat, Error> {
    let invalid = |message: &str| Err(Error::InvalidArgument(message.to_string()));
    if request.channels == 0 || request.channels > 32 {
        return invalid("channels must be between 1 and 32");
    }
    let format = match request.encoding {
        Encoding::Pcm | Encoding::PcmU8 | Encoding::PcmFloat32 => {
            if request.sample_rate < 8_000 || request.sample_rate > 1_536_000 {
                return invalid("sample_rate must be between 8000 and 1536000 Hz");
            }
            let pcm_encoding = match request.encoding {
                Encoding::Pcm => PcmEncoding::Signed,
                Encoding::PcmU8 if request.bit_depth == 8 => PcmEncoding::Unsigned8,
                Encoding::PcmFloat32 if request.bit_depth == 32 => PcmEncoding::Float32,
                _ => return invalid("unsigned PCM requires 8 bits; IEEE float requires 32 bits"),
            };
            if pcm_encoding == PcmEncoding::Signed && !matches!(request.bit_depth, 16 | 24 | 32) {
                return invalid("signed PCM bit_depth must be 16, 24 or 32");
            }
            PlaybackFormat {
                pcm_encoding,
                sample_rate: request.sample_rate,
                bit_depth: request.bit_depth,
                channels: request.channels,
                is_dop: false,
                dsd_transport: DsdTransportMode::None,
                dsd_bit_rate: 0,
            }
        }
        Encoding::DoP => {
            if request.sample_rate < 44_100 || request.sample_rate > 1_536_000 {
                return invalid("the DoP carrier rate must be between 44100 and 1536000 Hz");
            }
            if !matches!(request.bit_depth, 24 | 32) {
                return invalid("DoP bit_depth must be 24 or 32");
            }
            PlaybackFormat {
                pcm_encoding: crate::transport::PcmEncoding::Signed,
                sample_rate: request.sample_rate,
                bit_depth: request.bit_depth,
                channels: request.channels,
                is_dop: true,
                dsd_transport: DsdTransportMode::DoP,
                dsd_bit_rate: 0,
            }
        }
        Encoding::DsdNative { bit_rate } => {
            if !valid_native_dsd_bit_rate(bit_rate) {
                return invalid("the native DSD bit_rate must be a DSD rate (at least 2822400)");
            }
            PlaybackFormat {
                pcm_encoding: crate::transport::PcmEncoding::Signed,
                // The wire rate for a 4-byte subslot; the real one follows from
                // the alternate setting that gets chosen.
                sample_rate: bit_rate / 32,
                bit_depth: 1,
                channels: request.channels,
                is_dop: false,
                dsd_transport: DsdTransportMode::Native,
                dsd_bit_rate: bit_rate,
            }
        }
    };
    Ok(sanitize_playback_format(format))
}

/// Checks the DAC takes `request` and settles the wire format.
///
/// This programs the DAC's sampling frequency (and verifies it by reading it
/// back), like a stream start does. It refuses while a stream is open.
pub(crate) struct CleanIdle {
    owner: usize,
}
pub(crate) struct AttemptFailure {
    pub(crate) error: Error,
    pub(crate) clean: Option<CleanIdle>,
}
impl CleanIdle {
    pub(crate) fn belongs_to(self, owner: usize) -> bool {
        self.owner == owner
    }
}

// One reservation covers every candidate; it is released before stream start.
pub(crate) struct CandidateReservation {
    _guard: SessionGuard,
}
pub(crate) fn reserve_candidates() -> Result<CandidateReservation, Error> {
    let gate = USB_SESSION_GATE.lock();
    if USB_SESSION_CLEAR_PENDING.load(Ordering::SeqCst) || is_usb_session_active() {
        return Err(Error::InvalidState(
            "USB session is active or closing".into(),
        ));
    }
    let guard = SessionGuard::start_locked();
    drop(gate);
    Ok(CandidateReservation { _guard: guard })
}

const MAX_RANKED_RATE_ATTEMPTS: usize = 8;
const RANKED_RATE_ATTEMPT_WINDOW: Duration = Duration::from_secs(15);

fn ranked_attempt_available(attempts: usize, elapsed: Duration) -> bool {
    attempts < MAX_RANKED_RATE_ATTEMPTS && (attempts == 0 || elapsed < RANKED_RATE_ATTEMPT_WINDOW)
}

pub(crate) fn negotiate(request: &StreamRequest) -> Result<StreamFormat, Error> {
    let requested = playback_format_from_request(request)?;
    if request.rate_policy != RatePolicy::NearestSupported || request.encoding != Encoding::Pcm {
        return negotiate_impl(request, None, false, None);
    }
    let Some(owner) = retained_usb_handle_identity() else {
        return negotiate_impl(request, None, false, None);
    };
    let _reservation = reserve_candidates()?;
    let model = SESSION_STATE
        .lock()
        .as_ref()
        .and_then(|state| state.capability_model.clone());
    let Some(model) = model else {
        return negotiate_impl(request, None, true, None);
    };
    let rates = negotiate::rates_for_format(&model, requested);
    let mut batch = negotiate::RetryBaseline::new(owner);
    let mut format = negotiate_ranked(
        request,
        rates,
        owner,
        retained_usb_handle_identity,
        model_refusal,
        |candidate| negotiate_attempt(candidate, &mut batch, owner),
    )?;
    format.request = *request;
    if let Some(state) = SESSION_STATE.lock().as_mut() {
        state.requested_playback_format = Some(requested);
    }
    Ok(format)
}

/// The refusal for a candidate the cached capability model already excludes.
///
/// ALSA never offers or tries a rate absent from its parsed format table
/// (sound/usb/pcm.c `hw_rule_rate`:844-862; format.c
/// `parse_audio_format_rates_v1` and `parse_audio_format_rates_v2v3`; BADD is
/// fixed-rate, stream.c:1076-1077). Skipping such a candidate is read-only: no
/// USB request is made, so it needs no clean certificate, and a refusal after a
/// possible mutation keeps its own terminal rule.
fn model_refusal(request: &StreamRequest) -> Option<Error> {
    let format = playback_format_from_request(request).ok()?;
    let excluded = SESSION_STATE
        .lock()
        .as_ref()
        .and_then(|state| state.capability_model.as_ref())
        .is_some_and(|model| negotiate::model_excludes(model, format));
    excluded.then(|| Error::Unsupported {
        reason: format!(
            "the DAC's capability model excludes {} Hz {}-bit {}-channel PCM; no USB request was made",
            request.sample_rate, request.bit_depth, request.channels
        ),
        offered: offered_alt_settings(),
    })
}

// Shared by the real retained-owner entry and its serialized callback probe.
// Each callback represents a complete attempt including mandatory restoration.
// `excluded` is the read-only model check; a candidate it refuses is skipped
// without an attempt and does not count against the attempt budget.
fn negotiate_ranked<T>(
    request: &StreamRequest,
    mut rates: Vec<u32>,
    owner: usize,
    mut current_owner: impl FnMut() -> Option<usize>,
    mut excluded: impl FnMut(&StreamRequest) -> Option<Error>,
    mut attempt: impl FnMut(&StreamRequest) -> Result<T, AttemptFailure>,
) -> Result<T, Error> {
    rates.push(request.sample_rate);
    negotiate::rank_sample_rates(&mut rates, request.sample_rate);
    let mut initial_error = None;
    let started = Instant::now();
    let mut attempts = 0;
    for rate in rates {
        let mut candidate = *request;
        candidate.sample_rate = rate;
        candidate.rate_policy = RatePolicy::Exact;
        if let Some(error) = excluded(&candidate) {
            initial_error.get_or_insert(error);
            continue;
        }
        if !ranked_attempt_available(attempts, started.elapsed()) {
            return Err(Error::Unsupported {
                reason: format!("ranked rate attempt limit reached after {attempts} candidates; first refusal: {}",
                    initial_error.as_ref().map(ToString::to_string).unwrap_or_else(|| "none".into())),
                offered: offered_alt_settings(),
            });
        }
        if current_owner() != Some(owner) {
            return Err(Error::InvalidState(
                "retained USB owner changed between candidates".into(),
            ));
        }
        attempts += 1;
        match attempt(&candidate) {
            Ok(result) => {
                if current_owner() != Some(owner) {
                    return Err(Error::InvalidState(
                        "retained USB owner changed during candidate".into(),
                    ));
                }
                return Ok(result);
            }
            Err(failure) => {
                if failure.clean.is_some_and(|proof| proof.belongs_to(owner)) {
                    if initial_error.is_none() {
                        initial_error = Some(failure.error);
                    }
                } else {
                    return Err(failure.error);
                }
            }
        }
    }
    Err(initial_error.unwrap_or_else(|| Error::Unsupported {
        reason: "no ranked PCM rate candidate was available".into(),
        offered: offered_alt_settings(),
    }))
}

/// Negotiate a pre-ranked, bounded set without releasing the retained owner between attempts.
pub(crate) fn negotiate_candidates(requests: &[StreamRequest]) -> Result<StreamFormat, Error> {
    negotiate_candidate_batch(requests, false).map(|result| result.0)
}

/// Source playback may additionally admit mono-to-stereo in the same owner scope.
pub(crate) fn negotiate_playback_candidates(
    requests: &[StreamRequest],
) -> Result<(StreamFormat, usize, Option<Error>, Vec<Error>), Error> {
    negotiate_candidate_batch(requests, true)
}

fn negotiate_candidate_batch(
    requests: &[StreamRequest],
    allow_mono_stereo: bool,
) -> Result<(StreamFormat, usize, Option<Error>, Vec<Error>), Error> {
    if requests.is_empty() || requests.len() > MAX_RANKED_RATE_ATTEMPTS {
        return Err(Error::InvalidArgument(
            "expected one to eight PCM candidates".into(),
        ));
    }
    let first = requests[0];
    let mut seen = Vec::new();
    for request in requests {
        playback_format_from_request(request)?;
        if (!allow_mono_stereo && request.encoding != Encoding::Pcm)
            || (allow_mono_stereo
                && !matches!(
                    request.encoding,
                    Encoding::Pcm
                        | Encoding::PcmU8
                        | Encoding::PcmFloat32
                        | Encoding::DoP
                        | Encoding::DsdNative { .. }
                ))
            || request.rate_policy != RatePolicy::Exact
            || (request.channels != first.channels
                && !(allow_mono_stereo
                    && matches!((first.channels, request.channels), (1, 2) | (2, 1))))
            || seen.contains(request)
        {
            return Err(Error::InvalidArgument(
                if allow_mono_stereo {
                    "candidates must be distinct, exact and have permitted channel counts"
                } else {
                    "candidates must be distinct exact PCM formats with matching channels"
                }
                .into(),
            ));
        }
        seen.push(*request);
    }
    let Some(owner) = retained_usb_handle_identity() else {
        // Without a retained owner there can be no clean certificate for another
        // attempt, so only one candidate is attempted; the read-only model check
        // may still skip an excluded prefix without any USB request.
        let skipped: Vec<_> = requests.iter().map_while(model_refusal).collect();
        let Some(request) = requests.get(skipped.len()) else {
            return Err(candidates_exhausted(
                allow_mono_stereo,
                skipped.len(),
                skipped.first().cloned(),
            ));
        };
        return negotiate_impl(request, None, false, None)
            .map(|format| (format, skipped.len() + 1, skipped.first().cloned(), skipped));
    };
    let _reservation = reserve_candidates()?;
    if retained_usb_handle_identity() != Some(owner) {
        return Err(Error::InvalidState(
            "retained USB owner changed before candidate reservation".into(),
        ));
    }
    let mut batch = negotiate::RetryBaseline::new(owner);
    negotiate_batch_ranked(
        requests,
        owner,
        allow_mono_stereo,
        retained_usb_handle_identity,
        model_refusal,
        |request| negotiate_attempt(request, &mut batch, owner),
    )
}

/// The playback candidate batch on a retained owner, with the real read-only
/// model check ([`model_refusal`] over the model cached in `SESSION_STATE`)
/// and `attempt` standing in for the USB attempt. Test only.
#[cfg(test)]
pub(crate) fn negotiate_playback_candidates_with<T>(
    requests: &[StreamRequest],
    mut attempt: impl FnMut(&StreamRequest) -> Result<T, Error>,
) -> Result<(T, usize, Option<Error>, Vec<Error>), Error> {
    const OWNER: usize = 1;
    negotiate_batch_ranked(
        requests,
        OWNER,
        true,
        || Some(OWNER),
        model_refusal,
        |request| {
            attempt(request).map_err(|error| AttemptFailure {
                error,
                clean: Some(CleanIdle { owner: OWNER }),
            })
        },
    )
}

fn candidates_exhausted(
    allow_mono_stereo: bool,
    attempted: usize,
    initial_error: Option<Error>,
) -> Error {
    if allow_mono_stereo {
        if let Some(error) = initial_error.clone() {
            return error;
        }
    }
    Error::Unsupported {
        reason: format!(
            "ranked PCM candidates exhausted after {attempted} attempts; first refusal: {}",
            initial_error
                .as_ref()
                .map(ToString::to_string)
                .unwrap_or_else(|| "none".into())
        ),
        offered: offered_alt_settings(),
    }
}

// The candidate loop shared by `negotiate_candidates`, source playback and the
// serialized callback probe. `attempted` counts the consumed ranked prefix,
// including candidates the model skipped, so `refusals` stays aligned with it.
fn negotiate_batch_ranked<T>(
    requests: &[StreamRequest],
    owner: usize,
    allow_mono_stereo: bool,
    mut current_owner: impl FnMut() -> Option<usize>,
    mut excluded: impl FnMut(&StreamRequest) -> Option<Error>,
    mut attempt: impl FnMut(&StreamRequest) -> Result<T, AttemptFailure>,
) -> Result<(T, usize, Option<Error>, Vec<Error>), Error> {
    let mut initial_error = None;
    let mut refusals = Vec::new();
    let started = Instant::now();
    let mut attempted = 0;
    let mut usb_attempts = 0;
    for request in requests {
        if let Some(error) = excluded(request) {
            attempted += 1;
            refusals.push(error.clone());
            initial_error.get_or_insert(error);
            continue;
        }
        if !ranked_attempt_available(usb_attempts, started.elapsed()) {
            break;
        }
        if current_owner() != Some(owner) {
            return Err(Error::InvalidState(
                "retained USB owner changed between candidates".into(),
            ));
        }
        attempted += 1;
        usb_attempts += 1;
        match attempt(request) {
            Ok(format) => return Ok((format, attempted, initial_error, refusals)),
            Err(failure) => {
                if (allow_mono_stereo && !matches!(&failure.error, Error::Unsupported { .. }))
                    || !failure.clean.is_some_and(|proof| proof.belongs_to(owner))
                {
                    return Err(failure.error);
                }
                refusals.push(failure.error.clone());
                if initial_error.is_none() {
                    initial_error = Some(failure.error);
                }
            }
        }
    }
    Err(candidates_exhausted(
        allow_mono_stereo,
        attempted,
        initial_error,
    ))
}

pub(crate) fn negotiate_attempt(
    request: &StreamRequest,
    batch: &mut negotiate::RetryBaseline,
    owner: usize,
) -> Result<StreamFormat, AttemptFailure> {
    let result = negotiate_impl(request, Some(batch), true, None);
    result.map_err(|error| AttemptFailure {
        clean: batch.take_clean().then_some(CleanIdle { owner }),
        error,
    })
}

fn negotiate_impl(
    request: &StreamRequest,
    retry: Option<&mut negotiate::RetryBaseline>,
    reserved: bool,
    constraint: Option<&crate::pcm_layout::PcmChannelConstraint>,
) -> Result<StreamFormat, Error> {
    let requested = playback_format_from_request(request)?;
    let session_gate = USB_SESSION_GATE.lock();
    if USB_SESSION_CLEAR_PENDING.load(Ordering::SeqCst) {
        return Err(Error::InvalidState("the DAC is being closed".to_string()));
    }
    if !reserved && is_usb_session_active() {
        return Err(Error::InvalidState(
            "a stream is open; close it before negotiating another format".to_string(),
        ));
    }
    let device = {
        let mut guard = SESSION_STATE.lock();
        let Some(state) = guard.as_mut() else {
            return Err(Error::InvalidState("no DAC is open".to_string()));
        };
        state.device.clone()
    };
    let _session = (!reserved).then(SessionGuard::start_locked);
    drop(session_gate);

    if constraint.is_none() {
        let mut guard = SESSION_STATE.lock();
        let state = guard
            .as_mut()
            .ok_or_else(|| Error::InvalidState("no DAC is open".into()))?;
        state.requested_playback_format = Some(requested);
        state.playback_format = Some(requested);
        state.clock_status = None;
        state.clock_control_attempted = false;
        state.clock_control_succeeded = false;
        state.clock_verification_passed = false;
        state.dac_mode = DacMode::FullControl;
        state.direct_mode_refusal_reason = None;
    }

    let (effective, clock) =
        negotiate_playback_format(requested, request.rate_policy, retry, constraint)?;
    let effective = SESSION_STATE
        .lock()
        .as_ref()
        .and_then(|state| state.playback_format)
        .filter(|format| format.sample_rate > 0)
        .unwrap_or(effective);
    if request.rate_policy == RatePolicy::Exact
        && !matches!(request.encoding, Encoding::DsdNative { .. })
        && effective.sample_rate != requested.sample_rate
    {
        return Err(Error::Unsupported {
            reason: format!(
                "the DAC cannot run {} Hz exactly (closest it would run: {} Hz); use RatePolicy::NearestSupported to accept it",
                requested.sample_rate, effective.sample_rate
            ),
            offered: offered_alt_settings(),
        });
    }

    let lock_requested = current_lock_requested_for_fd(device.fd);
    let owner = SESSION_STATE
        .lock()
        .as_ref()
        .and_then(|state| state.negotiated_layout_owner.clone());
    let handle = if constraint.is_some() {
        take_retained_usb_handle(
            &device,
            Some(
                owner
                    .as_ref()
                    .ok_or_else(|| Error::InvalidState("constrained PCM owner missing".into()))?,
            ),
        )
    } else {
        open_claimed_usb_handle(&device)
    }
    .map_err(Error::Claim)?;
    let usb_device = handle.handle.device();
    let speed = resolve_device_speed(&usb_device);
    // Keep any selectively woken ADC3 domain owned until its HC map is read.
    let selected = if let Some(constraint) = constraint {
        scan::preview_named_layout(&handle, effective, speed, constraint).and_then(|candidates| {
            let (pin, expected_map) = SESSION_STATE
                .lock()
                .as_ref()
                .and_then(|s| {
                    Some((
                        s.negotiated_layout_candidate.clone()?,
                        s.negotiated_layout_map.clone()?,
                    ))
                })
                .ok_or_else(|| {
                    Error::InvalidState("negotiated layout candidate or map missing".into())
                })?;
            candidates
                .into_iter()
                .find(|(candidate, map, _)| {
                    uac2_live_alternate::same_strict_transport(candidate, &pin)
                        && *map == expected_map
                })
                .map(|(candidate, map, _)| (candidate, map))
                .ok_or_else(|| {
                    Error::InvalidState("negotiated layout candidate disappeared".into())
                })
        })
    } else {
        select_owned_stream_candidate(&handle, effective, speed)
            .map_err(|error| error.into_error(offered_alt_settings()))
            .and_then(|candidate| {
                let map = playback_map::for_candidate(&usb_device, &handle.handle, &candidate)
                    .map_err(Error::Control)?;
                Ok((candidate, map))
            })
    };
    let selected = selected.and_then(|(candidate, map)| {
        if constraint.is_some() && effective.dsd_transport == DsdTransportMode::Native {
            let (_, raw) =
                playback_map::strict_native_dsd_maps(&usb_device, &handle.handle, &candidate)
                    .map_err(Error::Control)?;
            if SESSION_STATE
                .lock()
                .as_ref()
                .and_then(|state| state.negotiated_dsd_raw_map.as_ref())
                .map_or(true, |pinned| *pinned != raw)
            {
                return Err(Error::InvalidState("native DSD HC cluster changed".into()));
            }
        }
        Ok((candidate, map))
    });
    let restored = cleanup_claimed_handle(handle, None, lock_requested);
    if !restored {
        return Err(Error::Control(
            "playback descriptor probe could not restore USB ownership/power".into(),
        ));
    }
    let (candidate, channel_map) = selected?;

    let native = effective.dsd_transport == DsdTransportMode::Native;
    Ok(StreamFormat {
        request: *request,
        encoding: request.encoding,
        sample_rate: native_wire_rate(effective, candidate.subslot_size).ok_or_else(|| {
            Error::InvalidState("selected transport has no exact wire rate".into())
        })?,
        channels: candidate.channels,
        channel_map,
        valid_bits: if native { 1 } else { candidate.bit_resolution },
        subslot_bytes: candidate.subslot_size,
        interface_number: candidate.interface_number,
        alt_setting: candidate.alt_setting,
        endpoint_address: candidate.endpoint_address,
        sync_type: sync_kind(candidate.sync_type),
        explicit_feedback: candidate.feedback_endpoint.is_some(),
        link_speed: link_speed_of(candidate.usb_speed),
        service_interval_us: candidate.service_interval_us,
        // The candidate was admitted, so it has a pacing.
        pacing: candidate.implicit_feedback.as_ref().map_or_else(
            || {
                admitted_pacing(
                    candidate.sync_type,
                    candidate.feedback_endpoint.map(|feedback| feedback.address),
                )
            },
            |source| crate::Pacing::ImplicitFeedback {
                interface_number: source.interface_number,
                alt_setting: source.alt_setting,
                endpoint: source.address,
            },
        ),
        clock,
        native_dsd_signature: if native {
            candidate.native_dsd.map(|p| p.signature())
        } else {
            None
        },
    })
}

pub(crate) fn negotiate_pcm_layout(
    request: &StreamRequest,
    constraint: &crate::pcm_layout::PcmChannelConstraint,
) -> Result<StreamFormat, Error> {
    negotiate_impl(request, None, false, Some(constraint))
}

pub(crate) fn validate_named_pcm_candidates(
    requests: &[StreamRequest],
    constraint: &crate::pcm_layout::PcmChannelConstraint,
) -> Result<(), Error> {
    if requests.is_empty() || requests.len() > MAX_RANKED_RATE_ATTEMPTS {
        return Err(Error::InvalidArgument(
            "expected one to eight named PCM candidates".into(),
        ));
    }
    let mut seen = Vec::new();
    for request in requests {
        constraint.validate_request(request)?;
        playback_format_from_request(request)?;
        if seen.contains(request) {
            return Err(Error::InvalidArgument(
                "duplicate named PCM candidate".into(),
            ));
        }
        seen.push(*request);
    }
    Ok(())
}

/// Negotiate a bounded ordered named set under one retained owner and reservation.
pub(crate) fn negotiate_pcm_layout_candidates(
    requests: &[StreamRequest],
    constraint: &crate::pcm_layout::PcmChannelConstraint,
) -> Result<StreamFormat, Error> {
    validate_named_pcm_candidates(requests, constraint)?;
    let owner = retained_usb_handle_identity()
        .ok_or_else(|| Error::InvalidState("named PCM owner unavailable".into()))?;
    let _reservation = reserve_candidates()?;
    let mut batch = negotiate::RetryBaseline::new(owner);
    let started = Instant::now();
    let mut first = None;
    for (attempt, request) in requests.iter().enumerate() {
        if !ranked_attempt_available(attempt, started.elapsed()) {
            break;
        }
        if retained_usb_handle_identity() != Some(owner) {
            return Err(Error::InvalidState(
                "named PCM owner changed between candidates".into(),
            ));
        }
        match negotiate_impl(request, Some(&mut batch), true, Some(constraint)) {
            Ok(format) => return Ok(format),
            Err(error) => {
                let clean = batch.take_clean();
                if !matches!(&error, Error::Unsupported { .. }) || !clean {
                    return Err(error);
                }
                if first.is_none() {
                    first = Some(error);
                }
            }
        }
    }
    Err(first.unwrap_or_else(|| Error::Unsupported {
        reason: "no named PCM candidate was available".into(),
        offered: offered_alt_settings(),
    }))
}

pub(crate) fn open_pcm_layout(
    format: &StreamFormat,
    constraint: &crate::pcm_layout::PcmChannelConstraint,
    events: EventSink,
) -> Result<StreamHandle, Error> {
    if !negotiation_matches(format) {
        return Err(Error::InvalidState(
            "layout negotiation changed; negotiate again".into(),
        ));
    }
    stream_open::start_stream_layout(events, format, constraint)
}

/// Whether the session already holds the negotiation of `format`.
pub(super) fn negotiation_matches(format: &StreamFormat) -> bool {
    let Ok(requested) = playback_format_from_request(&format.request) else {
        return false;
    };
    let guard = SESSION_STATE.lock();
    let Some(state) = guard.as_ref() else {
        return false;
    };
    let Some(effective) = state.playback_format else {
        return false;
    };
    let native = matches!(format.encoding, Encoding::DsdNative { .. });
    state.requested_playback_format == Some(requested)
        && effective.channels == requested.channels
        && effective.dsd_transport == requested.dsd_transport
        && effective.dsd_bit_rate == requested.dsd_bit_rate
        && (native || effective.sample_rate == format.sample_rate)
        && (native
            || effective.bit_depth == format.valid_bits
            || (format.encoding == Encoding::Pcm
                && crate::capabilities::pcm_request_depth(format.subslot_bytes, format.valid_bits)
                    == Some(effective.bit_depth)))
}

/// Opens the stream for a negotiated format.
pub(crate) fn open_stream(format: &StreamFormat, events: EventSink) -> Result<StreamHandle, Error> {
    if !negotiation_matches(format) {
        // Something else was negotiated since (or this format never was):
        // settle it again and make sure it is still the same wire layout.
        let again = negotiate(&format.request)?;
        let same = again.interface_number == format.interface_number
            && again.alt_setting == format.alt_setting
            && again.sample_rate == format.sample_rate
            && again.subslot_bytes == format.subslot_bytes
            && again.valid_bits == format.valid_bits
            && again.endpoint_address == format.endpoint_address
            && again.pacing == format.pacing
            && again.native_dsd_signature == format.native_dsd_signature
            && again.channel_map == format.channel_map;
        if !same {
            return Err(Error::InvalidState(
                "the DAC no longer offers that format; negotiate again".to_string(),
            ));
        }
    }
    start_stream(events, format)
}

pub(crate) fn volume_route_signature() -> Option<HardwareVolumeRoute> {
    SESSION_STATE
        .lock()
        .as_ref()
        .and_then(|state| state.hardware_volume_control.clone())
}

/// The exact libusb owner retained after a normal lock-requested stream retires.
pub(crate) fn retained_usb_handle_identity() -> Option<usize> {
    IDLE_LOCK
        .lock()
        .as_ref()
        .map(|lock| lock.handle.as_raw() as usize)
}

/// Asks the device directly whether it still answers, and how its clock
/// stands, with short timeouts (see [`crate::DeviceProbe`]). Refused while a
/// stream is open: the stream owns the interfaces then.
pub(crate) fn probe(format: Option<&StreamFormat>) -> Result<crate::DeviceProbe, Error> {
    use crate::ProbeOutcome;
    let _session_gate = USB_SESSION_GATE.lock();
    if is_usb_session_active() {
        return Err(Error::InvalidState(
            "a stream is open; close it before probing the device".to_string(),
        ));
    }
    let device = {
        let guard = SESSION_STATE.lock();
        let Some(state) = guard.as_ref() else {
            return Err(Error::InvalidState("no DAC is open".to_string()));
        };
        state.device.clone()
    };
    let lock_requested = current_lock_requested_for_fd(device.fd);
    let claimed = open_claimed_usb_handle(&device).map_err(Error::Claim)?;
    let handle = &claimed.handle;
    let timeout = Duration::from_millis(300);
    let device_status = ProbeOutcome::time(|| {
        let mut data = [0u8; 2];
        match handle.read_control(0x80, 0x00, 0, 0, &mut data, timeout) {
            Ok(2) => Ok(u16::from_le_bytes(data)),
            Ok(count) => Err(format!("GET_STATUS returned {count} bytes, expected 2")),
            Err(error) => Err(error.to_string()),
        }
    });
    let device_descriptor = ProbeOutcome::time(|| {
        let mut data = [0u8; 18];
        match handle.read_control(0x80, 0x06, 0x0100, 0, &mut data, timeout) {
            Ok(count) => Ok(data[..count].to_vec()),
            Err(error) => Err(error.to_string()),
        }
    });
    let (sample_rate_hz, clock_valid) = match format {
        Some(format) => match &format.clock {
            Some(clock) => (
                Some(ProbeOutcome::time(|| {
                    clock::get_sampling_frequency(handle, clock.control_interface, clock.source_id)
                })),
                Some(ProbeOutcome::time(|| {
                    clock::get_clock_validity(handle, clock.control_interface, clock.source_id)
                })),
            ),
            None => (
                Some(ProbeOutcome::time(|| {
                    clock::get_uac1_sampling_frequency(
                        handle,
                        format.interface_number,
                        format.endpoint_address,
                    )
                })),
                None,
            ),
        },
        None => (None, None),
    };
    let _ = cleanup_claimed_handle(claimed, None, lock_requested);
    Ok(crate::DeviceProbe {
        device_status,
        device_descriptor,
        sample_rate_hz,
        clock_valid,
    })
}

/// The DAC's capabilities, from the descriptor scan done at open.
pub(crate) fn capabilities() -> Result<Capabilities, Error> {
    let guard = SESSION_STATE.lock();
    let Some(state) = guard.as_ref() else {
        return Err(Error::InvalidState("no DAC is open".to_string()));
    };
    let Some(model) = state.capability_model.as_ref() else {
        return Err(Error::InvalidState(
            "the DAC has not been scanned".to_string(),
        ));
    };
    let alts = &model.alt_settings;
    let pcm: Vec<&AltSetting> = alts
        .iter()
        .filter(|alt| alt.format == AltFormat::Pcm)
        .collect();
    let dsd: Vec<&AltSetting> = alts
        .iter()
        .filter(|alt| alt.format == AltFormat::Dsd && alt.pacing.is_some())
        .collect();

    let mut pcm_sample_rates: Vec<u32> = pcm
        .iter()
        .flat_map(|alt| alt.sample_rates.iter().copied())
        .collect();
    pcm_sample_rates.sort_unstable();
    pcm_sample_rates.dedup();
    let mut pcm_bit_depths: Vec<u8> = pcm.iter().map(|alt| alt.valid_bits).collect();
    pcm_bit_depths.sort_unstable();
    pcm_bit_depths.dedup();
    let mut channel_counts: Vec<u16> = alts.iter().map(|alt| alt.channels).collect();
    channel_counts.sort_unstable();
    channel_counts.dedup();

    let supports = |alt: &AltSetting, rate: u32| {
        let ranges: Vec<SamplingFrequencySubrange> = alt
            .rate_ranges
            .iter()
            .map(|range| SamplingFrequencySubrange {
                min: range.min_hz,
                max: range.max_hz,
                res: range.step_hz,
            })
            .collect();
        sampling_frequency_ranges_support_rate(&ranges, rate)
    };
    let dop_max_carrier = alts
        .iter()
        .filter(|alt| matches!(alt.format, AltFormat::Pcm | AltFormat::Dop))
        .filter(|alt| alt.valid_bits >= 24 && alt.pacing.is_some())
        .flat_map(|alt| {
            DOP_CARRIER_RATES.iter().copied().filter(move |rate| {
                supports(alt, *rate)
                    && alt.max_packet_bytes
                        >= required_max_packet_bytes(
                            *rate,
                            alt.service_interval_us,
                            usize::from(alt.channels) * usize::from(alt.subslot_bytes),
                        )
                    && (alt.format != AltFormat::Dop
                        || playback_designs_dop_capacity(
                            alt.max_packet_bytes,
                            alt.service_interval_us,
                            *rate,
                        ))
            })
        })
        .max();
    let mut native_dsd_bit_rates: Vec<u32> = dsd
        .iter()
        .flat_map(|alt| {
            alt.sample_rates
                .iter()
                .filter_map(move |rate| native_dsd_bit_rate(*rate, alt.subslot_bytes))
        })
        .collect();
    native_dsd_bit_rates.sort_unstable();
    native_dsd_bit_rates.dedup();

    let uac_version = if alts.iter().any(|alt| alt.uac_version == UacVersion::V3) {
        UacVersion::V3
    } else if alts.iter().any(|alt| alt.uac_version == UacVersion::V2) {
        UacVersion::V2
    } else if alts.iter().any(|alt| alt.uac_version == UacVersion::V1) {
        UacVersion::V1
    } else {
        UacVersion::Unknown
    };
    let route = state.hardware_volume_control.as_ref();
    let control = route.map(HardwareVolumeRoute::primary);
    Ok(Capabilities {
        exclusion_snapshot_complete: model.exclusion_snapshot_complete,
        native_only_aliases: model.native_only_aliases.clone(),
        complete_uac1_rate_alternates: model.complete_uac1_rate_alternates.clone(),
        uac_version,
        link_speed: model.link_speed.unwrap_or(LinkSpeed::Unknown),
        alt_settings: alts.clone(),
        pcm_sample_rates,
        pcm_bit_depths,
        channel_counts,
        supports_pcm: !pcm.is_empty(),
        supports_dop: dop_max_carrier.is_some(),
        dop_max_dsd_bit_rate: dop_max_carrier.map(|carrier| carrier * 16),
        supports_native_dsd: !native_dsd_bit_rates.is_empty()
            || dsd.iter().any(|alt| {
                alt.uac_version != UacVersion::V3
                    && alt.rate_ranges.is_empty()
                    && alt.sample_rates.is_empty()
                    && native_dsd_minimum_fits(
                        alt.max_packet_bytes,
                        alt.service_interval_us,
                        alt.channels,
                        alt.subslot_bytes,
                    )
            }),
        native_dsd_bit_rates,
        has_explicit_feedback: alts.iter().any(|alt| alt.feedback_endpoint.is_some()),
        // The range on the primary unit's own scale, never below what every
        // unit of the route can follow: the same as `hardware_volume_range`.
        volume: route.map(super::volume_hw::volume_range_of),
        has_hardware_volume: control.is_some(),
        has_mute: route.is_some_and(HardwareVolumeRoute::has_mute),
    })
}

/// Opens the DAC: checks the host's claims, scans the descriptors, takes the
/// idle handle and finds the hardware volume control.
pub(crate) fn open_device(fd: RawFd, info: &crate::capabilities::DeviceInfo) -> Result<(), Error> {
    if !cfg!(any(target_os = "linux", target_os = "android")) {
        return Err(Error::PlatformUnsupported);
    }
    let device = UsbDevice::try_new(
        fd,
        info.vendor_id,
        info.product_id,
        info.product_name.clone(),
        info.device_name.clone(),
        info.claimed_interfaces.clone(),
    )
    .map_err(Error::Claim)?;
    validate_registration_handoff(
        &device,
        info.configuration_id,
        &info.unavailable_feedback_interfaces,
    )
    .map_err(Error::Claim)?;
    register_device(device)?;
    discover_idle_volume_control();
    Ok(())
}

#[cfg(target_os = "macos")]
pub(crate) fn register_darwin_device(
    device: UsbDevice,
    info: &crate::DeviceInfo,
) -> Result<(), Error> {
    validate_registration_handoff(
        &device,
        info.configuration_id,
        &info.unavailable_feedback_interfaces,
    )
    .map_err(Error::Claim)?;
    register_device(device)?;
    discover_idle_volume_control();
    Ok(())
}

/// Register both directions through the native capture proof, preserving playback startup.
pub(crate) fn open_duplex_device(fd: RawFd, info: &crate::DeviceInfo) -> Result<(), Error> {
    if !cfg!(any(target_os = "linux", target_os = "android")) {
        return Err(Error::PlatformUnsupported);
    }
    if !info.unavailable_feedback_interfaces.is_empty() {
        return Err(Error::Claim(
            "duplex requires a complete combined claim plan".into(),
        ));
    }
    let device = UsbDevice::try_new(
        fd,
        info.vendor_id,
        info.product_id,
        info.product_name.clone(),
        info.device_name.clone(),
        info.claimed_interfaces.clone(),
    )
    .map_err(Error::Claim)?;
    super::session::register_duplex_device(device, info.configuration_id)?;
    discover_idle_volume_control();
    Ok(())
}

/// Capture is explicit: validate IN claims without broadening playback's
/// optional implicit-feedback claim policy or requiring an OUT alternate.
pub(crate) fn open_capture_device(fd: RawFd, info: &crate::DeviceInfo) -> Result<(), Error> {
    if !cfg!(any(target_os = "linux", target_os = "android")) {
        return Err(Error::PlatformUnsupported);
    }
    let device = UsbDevice::try_new(
        fd,
        info.vendor_id,
        info.product_id,
        info.product_name.clone(),
        info.device_name.clone(),
        info.claimed_interfaces.clone(),
    )
    .map_err(Error::Claim)?;
    if !info.unavailable_feedback_interfaces.is_empty() {
        return Err(Error::Claim(
            "capture registration does not accept playback feedback claim metadata".into(),
        ));
    }
    register_capture_device(device, info.configuration_id)
}

/// Descriptor-only vendor profile proof before any host claims.
pub(crate) fn vendor_pcm_preflight(
    fd: RawFd,
    info: &crate::DeviceInfo,
) -> Result<Option<(u8, u8)>, Error> {
    vendor_pcm_claims_preflight(fd, info).map(|profile| {
        profile.and_then(|(configuration, interfaces)| {
            (interfaces.len() == 1).then(|| (configuration, interfaces[0]))
        })
    })
}

pub(crate) fn vendor_pcm_claims_preflight(
    fd: RawFd,
    info: &crate::DeviceInfo,
) -> Result<Option<(u8, Vec<u8>)>, Error> {
    if !cfg!(any(target_os = "linux", target_os = "android")) {
        return Err(Error::PlatformUnsupported);
    }
    let device = UsbDevice::try_new(
        fd,
        info.vendor_id,
        info.product_id,
        info.product_name.clone(),
        info.device_name.clone(),
        Vec::new(),
    )
    .map_err(Error::Claim)?;
    let wrapped = wrap_android_usb_handle(&device).map_err(Error::Claim)?;
    let usb = wrapped.handle.device();
    let identity = usb
        .device_descriptor()
        .map_err(|e| Error::Claim(e.to_string()))?;
    if identity.vendor_id() != info.vendor_id || identity.product_id() != info.product_id {
        return Err(Error::Claim(
            "USB identity changed before vendor PCM preflight".into(),
        ));
    }
    let config = usb
        .active_config_descriptor()
        .map_err(|e| Error::Claim(e.to_string()))?;
    if info
        .configuration_id
        .is_some_and(|id| id != config.number())
    {
        return Err(Error::Claim(
            "USB configuration changed before vendor PCM preflight".into(),
        ));
    }
    vendor_pcm::discover(&wrapped.handle, &config, resolve_device_speed(&usb))
        .map(|profile| profile.map(|p| (config.number(), p.claimed_interfaces())))
        .map_err(Error::Claim)
}

pub(crate) fn capture_preflight_device(
    fd: RawFd,
    info: &crate::DeviceInfo,
) -> Result<crate::CaptureFunctionPreflight, Error> {
    if !cfg!(any(target_os = "linux", target_os = "android")) {
        return Err(Error::PlatformUnsupported);
    }
    let device = UsbDevice::try_new(
        fd,
        info.vendor_id,
        info.product_id,
        info.product_name.clone(),
        info.device_name.clone(),
        Vec::new(),
    )
    .map_err(Error::Claim)?;
    capture_stream::capture_function_preflight(&device).map_err(|reason| Error::Unsupported {
        reason,
        offered: vec![],
    })
}

/// Closes the DAC: settles the original volume level as `action` says, stops the
/// session and waits for the output thread.
pub(crate) fn close_device(action: u32, timeout: Duration) -> bool {
    set_original_volume_action(action);
    clear_device();
    wait_for_session_stop(timeout)
}

pub(crate) const ORIGINAL_VOLUME_ACTION_KEEP: u32 = ORIGINAL_VOLUME_KEEP;
pub(crate) const ORIGINAL_VOLUME_ACTION_RESTORE: u32 = ORIGINAL_VOLUME_RESTORE;
pub(crate) const ORIGINAL_VOLUME_ACTION_FORGET: u32 = ORIGINAL_VOLUME_FORGET;

/// Read-only descriptor and clock-route preflight; never activates capture.
pub(crate) fn feedback_preflight(
    fd: RawFd,
    info: &crate::DeviceInfo,
) -> Result<(u8, Vec<u8>), Error> {
    let device = UsbDevice::try_new(
        fd,
        info.vendor_id,
        info.product_id,
        info.product_name.clone(),
        info.device_name.clone(),
        info.claimed_interfaces.clone(),
    )
    .map_err(Error::Claim)?;
    preflight_implicit_feedback_interfaces(&device).map_err(Error::Claim)
}

pub(crate) fn await_usb_retirement(timeout: Duration) -> bool {
    wait_for_session_stop(timeout) && !super::session::session_registered()
}

/// Exercise the production PCM shape, rate and packet predicates against a synthetic alternate.
/// Values: request rate/channels/depth/format, alternate channels/depth/slot/format,
/// interval/capacity/pacing, discrete-rate flag, range min/max/step. Format: 0 signed, 1 u8, 2 float.
#[doc(hidden)]
pub fn pcm_admission_probe(v: &[u32]) -> bool {
    if v.len() != 15
        || v[0] == 0
        || v[1] == 0
        || v[1] > 32
        || v[4] > u16::MAX as u32
        || v[2] > u8::MAX as u32
        || v[5] > u8::MAX as u32
        || v[6] == 0
        || v[6] > 4
        || v[5] == 0
        || v[5] > v[6] * 8
        || v[8] == 0
        || v[9] == 0
        || v[10] == 0
        || (v[3] == 1 && (v[2] != 8 || v[6] != 1))
        || (v[3] == 2 && (v[2] != 32 || v[6] != 4))
    {
        return false;
    }
    let encoding = match v[3] {
        0 => PcmEncoding::Signed,
        1 => PcmEncoding::Unsigned8,
        2 => PcmEncoding::Float32,
        _ => return false,
    };
    let tag = match v[7] {
        0 => FORMAT_TAG_PCM,
        1 => FORMAT_TAG_PCM8,
        2 => FORMAT_TAG_IEEE_FLOAT,
        _ => return false,
    };
    let format = PlaybackFormat {
        pcm_encoding: encoding,
        sample_rate: v[0],
        bit_depth: v[2] as u8,
        channels: v[1] as u16,
        is_dop: false,
        dsd_transport: DsdTransportMode::None,
        dsd_bit_rate: 0,
    };
    let candidate = IsoStreamCandidate {
        configuration_number: 1,
        interface_number: 1,
        alt_setting: 1,
        endpoint_address: 1,
        endpoint_interval: 1,
        service_interval_us: v[8],
        usb_speed: Speed::High,
        max_packet_bytes: v[9] as usize,
        sync_type: SyncType::Adaptive,
        usage_type: UsageType::Data,
        format_tag: tag,
        uac2_formats: None,
        native_dsd: None,
        channels: v[4] as u16,
        subslot_size: v[6] as u8,
        bit_resolution: v[5] as u8,
        sample_rates: vec![],
        refresh: 0,
        synch_address: 0,
        feedback_endpoint: None,
        implicit_feedback: None,
        terminal_link: None,
        is_uac1: false,
        pcm_big_endian: false,
    };
    let range = SamplingFrequencySubrange {
        min: v[12],
        max: v[13],
        res: v[14],
    };
    validate_transport_against_playback_format(&candidate, format).is_ok()
        && (v[11] != 0 || sampling_frequency_ranges_support_rate(&[range], v[0]))
        && candidate.max_packet_bytes
            >= required_max_packet_bytes(v[0], v[8], v[4] as usize * v[6] as usize)
}

#[cfg(test)]
mod dsd_summary_tests {
    use super::*;

    // Serialized coordinator probe: this exercises the production retry loop,
    // not libusb, a physical device, or the separate QEMU acceptance gate.
    #[test]
    fn retained_owner_ranked_callback_probe() {
        use std::cell::{Cell, RefCell};
        let owner = 0x1234;
        let unavailable = || Error::Unsupported {
            reason: "rate excluded".into(),
            offered: vec![],
        };
        for (requested, supported, expected) in [
            (192_000, vec![48_000, 96_000], 96_000),
            (44_100, vec![48_000], 48_000),
        ] {
            let request =
                StreamRequest::pcm(requested, 2, 16).with_rate_policy(RatePolicy::NearestSupported);
            let calls = RefCell::new(Vec::new());
            let result = negotiate_ranked(
                &request,
                supported.clone(),
                owner,
                || Some(owner),
                |_| None,
                |candidate| {
                    assert_eq!(candidate.rate_policy, RatePolicy::Exact);
                    calls.borrow_mut().push(candidate.sample_rate);
                    if supported.contains(&candidate.sample_rate) {
                        Ok((candidate.sample_rate, owner)) // clock result belongs to retained owner
                    } else {
                        Err(AttemptFailure {
                            error: unavailable(),
                            clean: Some(CleanIdle { owner }),
                        })
                    }
                },
            )
            .unwrap();
            assert_eq!(result, (expected, owner));
            assert_eq!(*calls.borrow(), vec![requested, expected]);
        }

        let request =
            StreamRequest::pcm(192_000, 2, 16).with_rate_policy(RatePolicy::NearestSupported);
        let calls = Cell::new(0);
        let wrong_proof = negotiate_ranked::<()>(
            &request,
            vec![96_000],
            owner,
            || Some(owner),
            |_| None,
            |_| {
                calls.set(calls.get() + 1);
                Err(AttemptFailure {
                    error: unavailable(),
                    clean: Some(CleanIdle { owner: owner + 1 }),
                })
            },
        );
        assert!(matches!(wrong_proof, Err(Error::Unsupported { .. })));
        assert_eq!(calls.get(), 1);

        // An ordinary mismatch without a certificate, uncertain restoration,
        // failed claim and disconnect must all terminate without a retry.
        for error in [
            unavailable(),
            Error::Transfer("restore uncertain".into()),
            Error::Claim("claim".into()),
            Error::DeviceLost,
        ] {
            let calls = Cell::new(0);
            let result = negotiate_ranked::<()>(
                &request,
                vec![96_000],
                owner,
                || Some(owner),
                |_| None,
                |_| {
                    calls.set(calls.get() + 1);
                    Err(AttemptFailure {
                        error: error.clone(),
                        clean: None,
                    })
                },
            );
            assert_eq!(result, Err(error));
            assert_eq!(calls.get(), 1);
        }

        let reads = Cell::new(0);
        let calls = Cell::new(0);
        let result = negotiate_ranked::<()>(
            &request,
            vec![96_000],
            owner,
            || {
                let n = reads.get();
                reads.set(n + 1);
                if n == 0 {
                    Some(owner)
                } else {
                    Some(owner + 1)
                }
            },
            |_| None,
            |_| {
                calls.set(calls.get() + 1);
                Err(AttemptFailure {
                    error: unavailable(),
                    clean: Some(CleanIdle { owner }),
                })
            },
        );
        assert!(matches!(result, Err(Error::InvalidState(_))));
        assert_eq!(calls.get(), 1);

        let result = negotiate_ranked::<()>(
            &request,
            vec![96_000],
            owner,
            || Some(owner + 1),
            |_| None,
            |_| unreachable!(),
        );
        assert!(matches!(result, Err(Error::InvalidState(_))));
        let reads = Cell::new(0);
        let result = negotiate_ranked(
            &request,
            vec![96_000],
            owner,
            || {
                let n = reads.get();
                reads.set(n + 1);
                if n == 0 {
                    Some(owner)
                } else {
                    None
                }
            },
            |_| None,
            |_| Ok((96_000, owner)),
        );
        assert!(matches!(result, Err(Error::InvalidState(_))));
    }

    // M3 / N1 root cause: ALSA never offers or tries a rate absent from the
    // parsed format table (pcm.c hw_rule_rate:844-862; BADD fixed at 48 kHz,
    // stream.c:1076-1077), so a model-excluded candidate is skipped without an
    // attempt and needs no clean certificate.
    #[test]
    fn model_excluded_candidates_are_skipped_without_an_attempt() {
        use crate::transport::negotiate::{model_excludes, test_model_alt};
        use crate::transport::types::CapabilityModel;
        use crate::UacVersion;
        use std::cell::{Cell, RefCell};
        let owner = 0x1234;
        // The real predicate over a cached Full UAC3 model without a certifiable
        // clock route (clock RANGE {48 kHz}); BADD's fixed-rate model is the same.
        let model = CapabilityModel {
            alt_settings: vec![test_model_alt(UacVersion::V3, &[(48_000, 48_000, 0)])],
            ..Default::default()
        };
        let excluded = |candidate: &StreamRequest| {
            let format = playback_format_from_request(candidate).unwrap();
            model_excludes(&model, format).then(|| Error::Unsupported {
                reason: "model excludes".into(),
                offered: vec![],
            })
        };
        // A live refusal of this route carries no certificate.
        let uncertified = |rate: u32| AttemptFailure {
            error: Error::Unsupported {
                reason: format!("no isochronous OUT endpoint can carry {rate} Hz"),
                offered: vec![],
            },
            clean: None,
        };
        let request =
            StreamRequest::pcm(44_100, 2, 16).with_rate_policy(RatePolicy::NearestSupported);
        let calls = RefCell::new(Vec::new());
        let result = negotiate_ranked(
            &request,
            vec![48_000],
            owner,
            || Some(owner),
            excluded,
            |candidate| {
                assert_eq!(candidate.rate_policy, RatePolicy::Exact);
                calls.borrow_mut().push(candidate.sample_rate);
                if candidate.sample_rate == 48_000 {
                    Ok(candidate.sample_rate)
                } else {
                    Err(uncertified(candidate.sample_rate))
                }
            },
        );
        assert_eq!(result, Ok(48_000));
        assert_eq!(*calls.borrow(), vec![48_000]);

        // The playback batch (resolve_playback -> negotiate_candidates) skips the
        // exact 44.1 kHz source the same way and reports an aligned refusal.
        let exact = StreamRequest::pcm(44_100, 2, 16);
        let fallback = StreamRequest::pcm(48_000, 2, 16);
        for allow_mono_stereo in [false, true] {
            calls.borrow_mut().clear();
            let (rate, attempted, first, refusals) = negotiate_batch_ranked(
                &[exact, fallback],
                owner,
                allow_mono_stereo,
                || Some(owner),
                excluded,
                |candidate| {
                    calls.borrow_mut().push(candidate.sample_rate);
                    if candidate.sample_rate == 48_000 {
                        Ok(candidate.sample_rate)
                    } else {
                        Err(uncertified(candidate.sample_rate))
                    }
                },
            )
            .unwrap();
            assert_eq!(rate, 48_000);
            assert_eq!(*calls.borrow(), vec![48_000]);
            assert_eq!((attempted, refusals.len()), (2, 1));
            assert!(matches!(first, Some(Error::Unsupported { .. })));
        }

        // Every candidate excluded: no attempt and an Unsupported refusal.
        let none = Cell::new(0);
        let result = negotiate_ranked::<()>(
            &StreamRequest::pcm(44_100, 2, 16).with_rate_policy(RatePolicy::NearestSupported),
            vec![],
            owner,
            || Some(owner),
            excluded,
            |_| {
                none.set(none.get() + 1);
                Ok(())
            },
        );
        assert!(matches!(result, Err(Error::Unsupported { .. })));
        let batch = negotiate_batch_ranked::<()>(
            &[exact],
            owner,
            false,
            || Some(owner),
            excluded,
            |_| {
                none.set(none.get() + 1);
                Ok(())
            },
        );
        assert!(matches!(batch, Err(Error::Unsupported { .. })));
        assert_eq!(none.get(), 0);

        // The skip changes nothing after a possible mutation: an uncertain
        // restoration on the first attempted candidate stays terminal, and an
        // owner change stays InvalidState.
        let calls = Cell::new(0);
        let result = negotiate_ranked::<u32>(
            &StreamRequest::pcm(44_100, 2, 16).with_rate_policy(RatePolicy::NearestSupported),
            vec![48_000, 96_000],
            owner,
            || Some(owner),
            |candidate| (candidate.sample_rate == 44_100).then_some(Error::DeviceLost),
            |_| {
                calls.set(calls.get() + 1);
                Err(AttemptFailure {
                    error: Error::Transfer("restore uncertain".into()),
                    clean: None,
                })
            },
        );
        assert_eq!(result, Err(Error::Transfer("restore uncertain".into())));
        assert_eq!(calls.get(), 1);
        let calls = Cell::new(0);
        let batch = negotiate_batch_ranked::<u32>(
            &[exact, fallback, StreamRequest::pcm(96_000, 2, 16)],
            owner,
            false,
            || Some(owner),
            excluded,
            |_| {
                calls.set(calls.get() + 1);
                Err(AttemptFailure {
                    error: Error::Transfer("restore uncertain".into()),
                    clean: None,
                })
            },
        );
        assert_eq!(batch, Err(Error::Transfer("restore uncertain".into())));
        assert_eq!(calls.get(), 1);
        let reads = Cell::new(0);
        let owner_read = || {
            reads.set(reads.get() + 1);
            Some(owner + 1)
        };
        let result = negotiate_ranked::<u32>(
            &StreamRequest::pcm(44_100, 2, 16).with_rate_policy(RatePolicy::NearestSupported),
            vec![48_000],
            owner,
            owner_read,
            excluded,
            |_| unreachable!(),
        );
        assert!(matches!(result, Err(Error::InvalidState(_))));
        let batch = negotiate_batch_ranked::<u32>(
            &[exact, fallback],
            owner,
            true,
            owner_read,
            excluded,
            |_| unreachable!(),
        );
        assert!(matches!(batch, Err(Error::InvalidState(_))));
        assert_eq!(reads.get(), 2);
    }

    // The batch keeps its certificate rule for attempted candidates.
    #[test]
    fn batch_advances_only_after_a_same_owner_clean_refusal() {
        use std::cell::Cell;
        let owner = 0x1234;
        let requests = [
            StreamRequest::pcm(96_000, 2, 16),
            StreamRequest::pcm(48_000, 2, 16),
        ];
        let unavailable = || Error::Unsupported {
            reason: "rate excluded".into(),
            offered: vec![],
        };
        let (rate, attempted, first, refusals) = negotiate_batch_ranked(
            &requests,
            owner,
            false,
            || Some(owner),
            |_| None,
            |candidate| {
                if candidate.sample_rate == 48_000 {
                    Ok(candidate.sample_rate)
                } else {
                    Err(AttemptFailure {
                        error: unavailable(),
                        clean: Some(CleanIdle { owner }),
                    })
                }
            },
        )
        .unwrap();
        assert_eq!((rate, attempted, refusals.len()), (48_000, 2, 1));
        assert_eq!(first, Some(unavailable()));
        for clean in [None, Some(CleanIdle { owner: owner + 1 })] {
            let calls = Cell::new(0);
            let mut clean = Some(clean);
            let result = negotiate_batch_ranked::<()>(
                &requests,
                owner,
                false,
                || Some(owner),
                |_| None,
                |_| {
                    calls.set(calls.get() + 1);
                    Err(AttemptFailure {
                        error: unavailable(),
                        clean: clean.take().flatten(),
                    })
                },
            );
            assert_eq!(result, Err(unavailable()));
            assert_eq!(calls.get(), 1);
        }
    }

    // H2: a DoP request is carried on a PCM alternate at its carrier rate and
    // depth (DoP v1.1 §3; ALSA keeps a DoP alternate's PCM format table,
    // format.c:158-160, and fills it as 3-byte PCM slots, pcm.c:1399-1450).
    // The certificate therefore treats it as that PCM request: a refusal the
    // descriptors prove before any mutation is clean and the batch advances.
    #[test]
    fn dop_refusal_is_certified_like_its_pcm_carrier() {
        use crate::transport::negotiate::{shape_absent, AltShapeEvidence};
        use std::cell::{Cell, RefCell};
        let owner = 0x1234;
        // UAC2 §4.9.2 AS_GENERAL (PCM, `channels`) and Frmts20 §2.3.1.6 Type I.
        let uac2 = |channels: u8, subslot: u8, bits: u8| {
            let mut extra = vec![16, 0x24, 1, 3, 0, 1, 1, 0, 0, 0, channels, 3, 0, 0, 0, 0];
            extra.extend([6, 0x24, 2, 1, subslot, bits]);
            extra
        };
        // UAC1 AS_GENERAL (PCM) and a discrete Type I list of 44.1/48/96 kHz.
        let uac1_stereo_24 = {
            let mut extra = vec![7, 0x24, 1, 1, 1, 1, 0];
            extra.extend([17, 0x24, 2, 1, 2, 3, 24, 3]);
            for rate in [44_100u32, 48_000, 96_000] {
                extra.extend(&rate.to_le_bytes()[..3]);
            }
            extra
        };
        // The descriptor certificate plus the attempt's fate when it does not
        // hold: `Ok` for the candidate the DAC runs, otherwise a refusal after
        // a possible mutation, which carries no certificate.
        let batch = |alternates: Vec<(u8, Vec<u8>)>,
                     requests: &[StreamRequest],
                     runs: StreamRequest,
                     live: bool| {
            let calls = RefCell::new(Vec::new());
            let result = negotiate_batch_ranked(
                requests,
                owner,
                true,
                || Some(owner),
                |_| None,
                |request| {
                    calls.borrow_mut().push(*request);
                    let format = playback_format_from_request(request).unwrap();
                    let certified = shape_absent(
                        alternates
                            .iter()
                            .map(|(protocol, extra)| (&(), 1, 2, *protocol, extra.as_slice())),
                        format,
                        |_, evidence, _| {
                            assert!(matches!(
                                evidence,
                                AltShapeEvidence::Uac2Rate { .. } | AltShapeEvidence::Uac3
                            ));
                            live
                        },
                    );
                    if certified {
                        Err(AttemptFailure {
                            error: Error::Unsupported {
                                reason: "no standard output descriptor carries it".into(),
                                offered: vec![],
                            },
                            clean: Some(CleanIdle { owner }),
                        })
                    } else if *request == runs {
                        Ok(request.bit_depth)
                    } else {
                        Err(AttemptFailure {
                            error: Error::Transfer("restore uncertain".into()),
                            clean: None,
                        })
                    }
                },
            );
            (result, calls.into_inner())
        };
        let dop64 = |channels| StreamRequest::dop(2_822_400, channels);
        let dop64_32 = StreamRequest {
            bit_depth: 32,
            ..dop64(2)
        };

        // Mono DoP on a 24-bit stereo-only DAC advances to the stereo carrier.
        let (result, calls) = batch(
            vec![(0x20, uac2(2, 3, 24))],
            &[dop64(1), dop64(2)],
            dop64(2),
            false,
        );
        let (depth, attempted, first, refusals) = result.unwrap();
        assert_eq!((depth, attempted, refusals.len()), (24, 2, 1));
        assert!(matches!(first, Some(Error::Unsupported { .. })));
        assert_eq!(calls, vec![dop64(1), dop64(2)]);

        // 24-bit DoP on a 32-bit-only DAC advances to the 32-bit carrier.
        let (result, calls) = batch(
            vec![(0x20, uac2(2, 4, 32))],
            &[dop64(2), dop64_32],
            dop64_32,
            false,
        );
        assert_eq!(result.unwrap().0, 32);
        assert_eq!(calls, vec![dop64(2), dop64_32]);

        // A complete UAC1 rate list without the 176.4 kHz carrier rate
        // excludes it without a clock read.
        let (result, calls) = batch(
            vec![(0, uac1_stereo_24)],
            &[dop64(2), dop64_32],
            dop64_32,
            false,
        );
        assert!(matches!(result, Err(Error::Unsupported { .. })));
        assert_eq!(calls, vec![dop64(2), dop64_32]);

        // The advertised shape is present, so only live clock evidence could
        // certify the refusal. Without it the attempt may have mutated the DAC
        // and its refusal stays terminal, as for PCM.
        let (result, calls) = batch(
            vec![(0x20, uac2(2, 3, 24))],
            &[dop64(2), dop64_32],
            dop64_32,
            false,
        );
        assert_eq!(result, Err(Error::Transfer("restore uncertain".into())));
        assert_eq!(calls, vec![dop64(2)]);
        // A read-only RANGE exclusion certifies it exactly as for PCM.
        let (result, calls) = batch(
            vec![(0x20, uac2(2, 3, 24))],
            &[dop64(2), dop64_32],
            dop64_32,
            true,
        );
        assert!(matches!(result, Err(Error::Unsupported { .. })));
        assert_eq!(calls, vec![dop64(2), dop64_32]);

        // Native DSD has no descriptor-complete rule and is never certified.
        let native =
            playback_format_from_request(&StreamRequest::dsd_native(2_822_400, 1)).unwrap();
        let reads = Cell::new(0);
        assert!(!shape_absent(
            [(&(), 1, 2, 0x20, uac2(2, 3, 24).as_slice())],
            native,
            |_, _, _| {
                reads.set(reads.get() + 1);
                true
            }
        ));
        assert_eq!(reads.get(), 0);
    }

    #[test]
    fn ranked_pcm_entry_rejects_unbounded_duplicate_and_non_exact_requests() {
        let exact = crate::StreamRequest::pcm(48_000, 2, 16);
        assert!(negotiate_candidates(&[]).is_err());
        assert!(negotiate_candidates(&[exact, exact]).is_err());
        assert!(negotiate_candidates(&[exact; 9]).is_err());
        assert!(negotiate_candidates(&[exact, crate::StreamRequest::pcm(48_000, 1, 24)]).is_err());
        assert!(negotiate_candidates(&[
            exact.with_rate_policy(crate::RatePolicy::NearestSupported)
        ])
        .is_err());
    }

    #[test]
    fn ranked_candidate_budget_never_interrupts_the_first_attempt() {
        assert!(ranked_attempt_available(0, Duration::from_secs(60)));
        assert!(ranked_attempt_available(7, Duration::from_secs(14)));
        assert!(!ranked_attempt_available(8, Duration::from_secs(1)));
        assert!(!ranked_attempt_available(1, Duration::from_secs(15)));
    }

    #[test]
    fn native_summary_rates_are_valid_requests_without_overflow() {
        assert_eq!(native_dsd_bit_rate(352_800, 1), Some(2_822_400));
        assert_eq!(native_dsd_bit_rate(88_200, 4), Some(2_822_400));
        assert_eq!(native_dsd_bit_rate(u32::MAX, 4), None);
        assert_eq!(native_dsd_bit_rate(352_801, 1), None);
        assert_eq!(native_dsd_bit_rate(44_100, 4), None);
        assert_eq!(native_dsd_bit_rate(352_800, 0), None);
    }

    #[test]
    fn unknown_clock_native_support_still_requires_minimum_packet_capacity() {
        assert!(native_dsd_minimum_fits(706, 1000, 2, 1));
        assert!(!native_dsd_minimum_fits(705, 1000, 2, 1));
        // The resolved word width changes whole-frame packet rounding.
        assert!(!native_dsd_minimum_fits(710, 1000, 2, 4));
        assert!(native_dsd_minimum_fits(712, 1000, 2, 4));
        assert!(!native_dsd_minimum_fits(1023, 0, 2, 1));
        assert!(!native_dsd_minimum_fits(1023, 1000, 2, 0));
    }
}
