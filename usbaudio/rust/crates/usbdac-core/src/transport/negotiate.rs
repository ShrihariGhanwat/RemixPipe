use super::*;

// The same gate is used by the real first setter and the ordered transaction probe.
fn guarded_layout_mutation<T>(
    strict: bool,
    check: impl FnOnce() -> Result<(), crate::Error>,
    mutate: impl FnOnce() -> Result<T, crate::Error>,
) -> Result<T, crate::Error> {
    if strict {
        check()?;
    }
    mutate()
}

// A read made before a clock write cannot establish the clock after that write.
fn negotiation_reported_rate(
    attempted: bool,
    before: Option<u32>,
    after: Option<u32>,
) -> Option<u32> {
    after.filter(|rate| *rate > 0).or_else(|| {
        (!attempted)
            .then_some(before)
            .flatten()
            .filter(|rate| *rate > 0)
    })
}

fn adaptive_rate_verified(
    attempted: bool,
    before: Option<u32>,
    after: Option<u32>,
    verified_after: bool,
    actual: u32,
) -> bool {
    (!attempted && before == Some(actual)) || (verified_after && after == Some(actual))
}

// Private per-batch certificate. Only a retained, identical idle owner may
// consume a clean refusal, and its configuration must remain the same.
pub(crate) struct RetryBaseline {
    owner: usize,
    configuration: Option<u8>,
    clean: bool,
}
impl RetryBaseline {
    pub(crate) fn new(owner: usize) -> Self {
        Self {
            owner,
            configuration: None,
            clean: false,
        }
    }
    pub(crate) fn take_clean(&mut self) -> bool {
        std::mem::take(&mut self.clean)
    }
}

fn idle_snapshot(handle: &DeviceHandle<Context>, claimed: &[u8]) -> Result<(u8, Vec<u8>), String> {
    let config = handle
        .device()
        .active_config_descriptor()
        .map_err(|e| e.to_string())?;
    if handle.active_configuration().map_err(|e| e.to_string())? != config.number() {
        return Err("active configuration changed".into());
    }
    let mut interfaces = Vec::new();
    for interface in config.interfaces() {
        if interface
            .descriptors()
            .any(|d| d.class_code() == 1 && d.sub_class_code() == 2)
        {
            if !claimed.contains(&interface.number()) {
                return Err("unowned streaming interface".into());
            }
            let mut current = [0u8; 1];
            let len = handle
                .read_control(
                    0x81,
                    0x0a,
                    0,
                    u16::from(interface.number()),
                    &mut current,
                    Duration::from_millis(500),
                )
                .map_err(|e| e.to_string())?;
            if len != 1 || current[0] != 0 {
                return Err("streaming interface is not proven idle".into());
            }
            interfaces.push(interface.number());
        }
    }
    Ok((config.number(), interfaces))
}

// A clean UAC1 exclusion requires complete standard Type-I descriptors. The
// general transport parser tolerates truncated rate lists, so it cannot alone
// certify a negative for a later hardware attempt.
fn uac1_type_i_excludes(extra: &[u8], request: PlaybackFormat) -> Option<bool> {
    let mut general = None;
    let mut type_i = None;
    let mut at = 0;
    while at < extra.len() {
        if extra.len() - at < 2 {
            return None;
        }
        let len = usize::from(extra[at]);
        if len < 2 || len > extra.len() - at {
            return None;
        }
        let d = &extra[at..at + len];
        if d[1] == USB_DT_CS_INTERFACE {
            if len < 3 {
                return None;
            }
            match d[2] {
                1 if general.replace(d).is_some() => return None,
                2 if type_i.replace(d).is_some() => return None,
                _ => {}
            }
        }
        at += len;
    }
    let general = general?;
    let type_i = type_i?;
    if general.len() != 7
        || general[3] == 0
        || type_i.len() < 8
        || type_i[3] != 1
        || type_i[4] == 0
        || !(1..=4).contains(&type_i[5])
        || type_i[6] == 0
        || u16::from(type_i[6]) > u16::from(type_i[5]) * 8
    {
        return None;
    }
    let tag = u16::from_le_bytes([general[5], general[6]]);
    // Unknown/private format tags are never evidence of incompatibility.
    if !matches!(
        tag,
        FORMAT_TAG_PCM | FORMAT_TAG_PCM8 | FORMAT_TAG_IEEE_FLOAT
    ) || (tag == FORMAT_TAG_PCM8 && (type_i[5] != 1 || type_i[6] != 8))
        || (tag == FORMAT_TAG_IEEE_FLOAT && (type_i[5] != 4 || type_i[6] != 32))
    {
        return None;
    }
    let rate = |b: &[u8]| u32::from_le_bytes([b[0], b[1], b[2], 0]);
    let count = usize::from(type_i[7]);
    let rate_supported = if count == 0 {
        if type_i.len() != 14 {
            return None;
        }
        let min = rate(&type_i[8..11]);
        let max = rate(&type_i[11..14]);
        if min == 0 || min > max {
            return None;
        }
        (min..=max).contains(&request.sample_rate)
    } else {
        if type_i.len() != 8 + count * 3 {
            return None;
        }
        let mut supported = false;
        for bytes in type_i[8..].chunks_exact(3) {
            let value = rate(bytes);
            if value == 0 {
                return None;
            }
            supported |= value == request.sample_rate;
        }
        supported
    };
    Some(
        tag != request.pcm_encoding.format_tag()
            || u16::from(type_i[4]) != request.channels
            || !alternate_carries_depth(request, type_i[5], type_i[6])
            || !rate_supported,
    )
}

/// Reuse the strict exclusion parser as a completeness witness; unlike the
/// general parser it rejects truncated, zero, duplicate and private descriptors.
pub(super) fn complete_uac1_type_i(extra: &[u8]) -> bool {
    uac1_type_i_excludes(
        extra,
        PlaybackFormat {
            pcm_encoding: PcmEncoding::Signed,
            sample_rate: 44_100,
            bit_depth: 16,
            channels: 2,
            is_dop: false,
            dsd_transport: DsdTransportMode::None,
            dsd_bit_rate: 0,
        },
    )
    .is_some()
}

// A successful, read-only RANGE exclusion on a single direct UAC2 path.
// Selectors and multipliers remain terminal because another reachable path
// may admit the requested rate, or the route could change while probing.
struct LiveRateExclusion;
fn direct_uac2_rate_exclusion(
    claimed: &ClaimedHandle,
    interface: u8,
    terminal: Option<u8>,
    rate: u32,
) -> Option<LiveRateExclusion> {
    let device = claimed.handle.device();
    let (control, graph) = owning_clock_graph(&device, &claimed.handle, interface)?;
    if !claimed.claimed_interfaces.contains(&control) {
        return None;
    }
    let terminal = terminal?;
    let plans = graph
        .enumerate_plans(terminal, |id| {
            get_clock_selector_pin(&claimed.handle, control, id)
        })
        .ok()?;
    if plans.len() != 1
        || plans[0].path.len() != 1
        || !plans[0].selectors.is_empty()
        || !matches!(plans[0].source_controls & 3, 1 | 3)
    {
        return None;
    }
    let config = device.active_config_descriptor().ok()?;
    let raw = read_active_configuration_bytes_checked(&claimed.handle, &config).ok()?;
    let mut offset = 0;
    while offset < raw.len() {
        if raw.len() - offset < 2 {
            return None;
        }
        let len = usize::from(raw[offset]);
        if len < 2 || len > raw.len() - offset {
            return None;
        }
        offset += len;
    }
    let ac = audio_control_descriptors_from_config(&raw, control);
    if !complete_uac2_direct_clock(&ac, terminal, plans[0].source_id) {
        return None;
    }
    let choice = graph.choice_for_plan(control, terminal, &plans[0]);
    if choice.resolution != crate::clock_resolution::ClockResolution::Resolved {
        return None;
    }
    let ranges =
        get_uac2_sampling_frequency_ranges(&claimed.handle, control, choice.source_id).ok()?;
    if !complete_live_range_excludes(&ranges, rate) {
        return None;
    }
    Some(LiveRateExclusion)
}

// A narrow, complete selector topology: a terminal feeds one selector whose
// every input is an explicitly described source. Unrecognized or duplicate
// entities are unknown, never evidence that a rate is absent.
fn uac2_selector_sources(bytes: &[u8], terminal: u8) -> Option<(u8, Vec<u8>)> {
    let mut entities = std::collections::HashMap::new();
    let mut at = 0;
    while at < bytes.len() {
        let len = usize::from(*bytes.get(at)?);
        if len < 3 || len > bytes.len() - at {
            return None;
        }
        let d = &bytes[at..at + len];
        at += len;
        if d[1] != USB_DT_CS_INTERFACE || d[2] == 1 {
            continue;
        }
        // A private or unknown entity may hide a conflicting clock route.
        if !matches!(d[2], 2..=12) {
            return None;
        }
        if len < 4 || d[3] == 0 || entities.insert(d[3], d).is_some() {
            return None;
        }
    }
    let t = *entities.get(&terminal)?;
    let selector = match (t[2], t.len()) {
        (2, 17) => t[7],
        (3, 12) => t[8],
        _ => return None,
    };
    let sel = *entities.get(&selector)?;
    if sel[2] != 11 || sel.len() < 8 {
        return None;
    }
    let count = usize::from(sel[4]);
    if count == 0 || sel.len() != 7 + count || !matches!(sel[5 + count] & 3, 1 | 3) {
        return None;
    }
    let sources = sel[5..5 + count].to_vec();
    for source in &sources {
        let d = *entities.get(source)?;
        if d[2] != 10 || d.len() != 8 || !matches!(d[5] & 3, 1 | 3) {
            return None;
        }
    }
    Some((selector, sources))
}

fn selector_uac2_rate_exclusion(
    claimed: &ClaimedHandle,
    interface: u8,
    terminal: Option<u8>,
    rate: u32,
) -> Option<LiveRateExclusion> {
    let device = claimed.handle.device();
    let (control, _) = owning_clock_graph(&device, &claimed.handle, interface)?;
    if !claimed.claimed_interfaces.contains(&control) {
        return None;
    }
    let config = device.active_config_descriptor().ok()?;
    let raw = read_active_configuration_bytes_checked(&claimed.handle, &config).ok()?;
    let ac = audio_control_descriptors_from_config(&raw, control);
    let (selector, sources) = uac2_selector_sources(&ac, terminal?)?;
    let pin = get_clock_selector_pin(&claimed.handle, control, selector).ok()?;
    if pin == 0 || usize::from(pin) > sources.len() {
        return None;
    }
    for source in sources {
        // UAC2 deliberately exposes MIN only for ambiguous zero-resolution
        // ranges; use the same policy as the production selector. An input
        // whose RANGE stalls leaves no certificate. That only matters for a rate
        // the model admits: the model omits a stalled input's rates
        // (`selectable_clock_ranges`), so a rate only it might carry is skipped
        // by `model_excludes` before any attempt.
        let ranges = get_uac2_sampling_frequency_ranges(&claimed.handle, control, source).ok()?;
        if !complete_live_range_excludes(&ranges, rate) {
            return None;
        }
    }
    if get_clock_selector_pin(&claimed.handle, control, selector).ok()? != pin
        || claimed.handle.active_configuration().ok()? != config.number()
        || read_active_configuration_bytes_checked(&claimed.handle, &config).ok()? != raw
    {
        return None;
    }
    Some(LiveRateExclusion)
}

// Only complete, unambiguous raw RANGE replies can certify absence.
fn complete_live_range_excludes(ranges: &[SamplingFrequencySubrange], rate: u32) -> bool {
    !ranges.is_empty()
        && !ranges.iter().any(|range| {
            range.min == 0 || range.max < range.min || (range.max > range.min && range.res == 0)
        })
        && !sampling_frequency_ranges_support_rate(ranges, rate)
}

fn complete_uac2_direct_clock(bytes: &[u8], terminal: u8, source: u8) -> bool {
    let (mut at, mut terminal_seen, mut source_seen) = (0, false, false);
    while at < bytes.len() {
        if bytes.len() - at < 3 {
            return false;
        }
        let len = usize::from(bytes[at]);
        if len < 3 || len > bytes.len() - at {
            return false;
        }
        let d = &bytes[at..at + len];
        if d[1] == USB_DT_CS_INTERFACE && len >= 4 {
            if d[3] == terminal && matches!(d[2], 2 | 3) {
                if terminal_seen || !matches!((d[2], len), (2, 17) | (3, 12)) {
                    return false;
                }
                let link = if d[2] == 2 { d[7] } else { d[8] };
                if link != source {
                    return false;
                }
                terminal_seen = true;
            }
            if d[3] == source && d[2] == 10 {
                if source_seen || len != 8 {
                    return false;
                }
                source_seen = true;
            }
        }
        at += len;
    }
    terminal_seen && source_seen
}

// The general parser accepts private and truncated descriptors. Do not use it
// as negative evidence unless the complete standard Type I pair is present.
fn complete_uac2_type_i(extra: &[u8]) -> bool {
    let mut at = 0;
    let (mut general, mut format) = (false, false);
    while at < extra.len() {
        if extra.len() - at < 2 {
            return false;
        }
        let len = usize::from(extra[at]);
        if len < 2 || len > extra.len() - at {
            return false;
        }
        let d = &extra[at..at + len];
        if d[1] == USB_DT_CS_INTERFACE {
            if len < 3 {
                return false;
            }
            match d[2] {
                1 => {
                    if general || len != 16 || d[3] == 0 || d[5] != 1 || d[10] == 0 {
                        return false;
                    }
                    // A bitmap with no bit set is PCM, as the scan reads it
                    // (DESC-1, references/linux/sound/usb/format.c:91-97).
                    let bits = super::scan::uac2_type_i_formats(u32::from_le_bytes([
                        d[6], d[7], d[8], d[9],
                    ]));
                    // PCM, PCM8 or IEEE_FLOAT mixed with any other bit is
                    // ambiguous. An alternate with none of those three bits,
                    // such as RAW_DATA alone (Topping/Thesycon native DSD),
                    // completely rules PCM out: the selector needs one of them
                    // (scan.rs select_stream_candidates), and ALSA only ever
                    // exposes such an alternate as FMTBIT_SPECIAL or, under
                    // QUIRK_FLAG_DSD_RAW, as DSD_U32_BE
                    // (references/linux/sound/usb/format.c:60-65, quirks.c:2341).
                    if bits & 0x7 != 0 && bits & !0x7 != 0 {
                        return false;
                    }
                    general = true;
                }
                2 => {
                    if format
                        || len != 6
                        || d[3] != 1
                        || !(1..=4).contains(&d[4])
                        || d[5] == 0
                        || d[5] > d[4] * 8
                    {
                        return false;
                    }
                    format = true;
                }
                _ => return false,
            }
        }
        at += len;
    }
    general && format
}

/// The PCM request a clean-refusal certificate is checked against.
///
/// DoP is PCM on the wire: DoP v1.1 §3 packs 16 DSD bits and an 8-bit marker
/// into each 24-bit PCM sample at bit_rate/16 Hz, and ALSA carries it on the
/// alternate's ordinary PCM format table (format.c:158-160 keeps `pcm_formats`
/// for a `dsd_dop` alternate; pcm.c:1399-1450 fills plain 3-byte PCM slots).
/// The selector likewise admits DoP only on a PCM alternate with the same
/// channel count and valid bits at the carrier rate (`transport_compatibility_penalty`,
/// `adc3_candidate_matches_ranges`), so a DoP request is certified as that
/// carrier. Native DSD stays uncertified: no standard descriptor field
/// declares it. UAC2 RAW_DATA is only a "special" format to ALSA (format.c:60-65)
/// and DSD layouts come from per-device quirks (quirks.c
/// `snd_usb_interface_dsd_format_quirks`), so absence is never descriptor-complete.
pub(super) fn certificate_format(format: PlaybackFormat) -> Option<PlaybackFormat> {
    match (format.is_dop, format.dsd_transport) {
        (false, DsdTransportMode::None) => Some(format),
        (true, DsdTransportMode::DoP)
            if format.pcm_encoding == PcmEncoding::Signed
                && matches!(format.bit_depth, 24 | 32) =>
        {
            Some(PlaybackFormat {
                is_dop: false,
                dsd_transport: DsdTransportMode::None,
                dsd_bit_rate: 0,
                ..format
            })
        }
        _ => None,
    }
}

/// What the standard descriptors of one OUT alternate say about a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AltShapeEvidence {
    /// Complete standard descriptors rule the request out on their own.
    Absent,
    /// A complete UAC2 Type I alternate with the requested shape; only a
    /// read-only clock RANGE can still rule the rate out.
    Uac2Rate { terminal: Option<u8> },
    /// A UAC3 alternate; only BADD's fixed rate or a direct live route can.
    Uac3,
    /// Private, unknown, incomplete or matching: never evidence of absence.
    Uncertified,
}

/// The descriptor-only part of `descriptor_shape_absent` for one OUT alternate,
/// with `format` already mapped by `certificate_format`. It reads no device.
pub(super) fn alt_shape_evidence(
    class: u8,
    subclass: u8,
    protocol: u8,
    extra: &[u8],
    format: PlaybackFormat,
) -> AltShapeEvidence {
    if class != 1 || subclass != 2 {
        return AltShapeEvidence::Uncertified;
    }
    match protocol {
        0 if uac1_type_i_excludes(extra, format) == Some(true) => AltShapeEvidence::Absent,
        0x20 if format.pcm_encoding == PcmEncoding::Signed => {
            if !complete_uac2_type_i(extra) {
                return AltShapeEvidence::Uncertified;
            }
            let Some(parsed) = scan::parse_streaming_extra(protocol, extra) else {
                return AltShapeEvidence::Uncertified;
            };
            if parsed.channels == format.channels
                && alternate_carries_depth(format, parsed.subslot_size, parsed.bit_resolution)
                && parsed.uac2_formats.is_some_and(|bits| bits & 1 != 0)
            {
                AltShapeEvidence::Uac2Rate {
                    terminal: parsed.terminal_link,
                }
            } else {
                AltShapeEvidence::Absent
            }
        }
        0x30 if format.pcm_encoding == PcmEncoding::Signed => AltShapeEvidence::Uac3,
        _ => AltShapeEvidence::Uncertified,
    }
}

/// Folds per-alternate evidence: absent only when at least one OUT alternate
/// exists and each is ruled out, by its descriptors or by `live` (the read-only
/// clock evidence that `Uac2Rate` and `Uac3` still need).
pub(super) fn shape_absent<'a, A: 'a>(
    alternates: impl IntoIterator<Item = (&'a A, u8, u8, u8, &'a [u8])>,
    format: PlaybackFormat,
    mut live: impl FnMut(&A, AltShapeEvidence, PlaybackFormat) -> bool,
) -> bool {
    let Some(format) = certificate_format(format) else {
        return false;
    };
    let mut seen = false;
    for (alt, class, subclass, protocol, extra) in alternates {
        seen = true;
        match alt_shape_evidence(class, subclass, protocol, extra, format) {
            AltShapeEvidence::Absent => {}
            AltShapeEvidence::Uncertified => return false,
            evidence => {
                if !live(alt, evidence, format) {
                    return false;
                }
            }
        }
    }
    seen
}

// Only complete descriptor or fresh read-only clock incompatibility mints a clean refusal;
// generic SelectError::NoMatch can also represent failed I/O or power changes.
fn descriptor_shape_absent(claimed: &ClaimedHandle, format: PlaybackFormat, speed: Speed) -> bool {
    if certificate_format(format).is_none() {
        return false;
    }
    // DESC2-5: the certificate reads the raw UAC1 tables, so it proves nothing
    // on a device whose tables Linux corrects (`Uac1RateCorrection`).
    if claimed
        .handle
        .device()
        .device_descriptor()
        .map_or(true, |descriptor| {
            super::rate_filters::uac1_rate_corrections_possible(
                settings().config.quirk_policy == crate::quirk::QuirkPolicy::SourceBacked,
                (descriptor.vendor_id(), descriptor.product_id()),
            )
        })
    {
        return false;
    }
    let Ok(config) = claimed.handle.device().active_config_descriptor() else {
        return false;
    };
    if !matches!(
        vendor_pcm::discover(&claimed.handle, &config, speed),
        Ok(None)
    ) {
        return false;
    }
    let alternates: Vec<_> = config
        .interfaces()
        .flat_map(|i| i.descriptors())
        .filter(|d| {
            d.setting_number() != 0
                && d.endpoint_descriptors()
                    .any(|ep| ep.direction() == Direction::Out)
        })
        .collect();
    shape_absent(
        alternates.iter().map(|alt| {
            (
                alt,
                alt.class_code(),
                alt.sub_class_code(),
                alt.protocol_code(),
                alt.extra(),
            )
        }),
        format,
        |alt, evidence, format| match evidence {
            AltShapeEvidence::Uac2Rate { terminal } => {
                direct_uac2_rate_exclusion(
                    claimed,
                    alt.interface_number(),
                    terminal,
                    format.sample_rate,
                )
                .is_some()
                    || selector_uac2_rate_exclusion(
                        claimed,
                        alt.interface_number(),
                        terminal,
                        format.sample_rate,
                    )
                    .is_some()
            }
            AltShapeEvidence::Uac3 => {
                let badd_excludes = format.sample_rate != 48_000
                    && read_active_configuration_bytes_checked(&claimed.handle, &config)
                        .ok()
                        .is_some_and(|raw| {
                            adc3::badd_only_fixed_rate_witness(&config, &raw, speed) == 1
                        });
                badd_excludes
                    || adc3::adc3_direct_rate_excludes(claimed, &config, alt, speed, format)
            }
            AltShapeEvidence::Absent | AltShapeEvidence::Uncertified => false,
        },
    )
}

/// Programs and verifies the DAC clock for `requested_format` and settles on the
/// format the DAC will actually run (which differs only when the exact rate is
/// not available). Runs with the alternate setting at 0 and leaves it there.
///
/// Also returns which clock the rate was programmed on and how it was reached
/// (`None` when the DAC has no clock entities).
#[allow(unused_assignments)]
pub(super) fn negotiate_playback_format(
    requested_format: PlaybackFormat,
    rate_policy: crate::RatePolicy,
    mut retry: Option<&mut RetryBaseline>,
    constraint: Option<&crate::pcm_layout::PcmChannelConstraint>,
) -> Result<(PlaybackFormat, Option<ClockChoice>), crate::Error> {
    use crate::Error;
    if constraint.is_none() {
        clear_adc3_negotiation();
        if let Some(state) = SESSION_STATE.lock().as_mut() {
            state.negotiated_uac2_alternate = None;
        }
    }
    let device = {
        let guard = SESSION_STATE.lock();
        let Some(state) = guard.as_ref() else {
            return if constraint.is_some() {
                Err(Error::InvalidState(
                    "constrained PCM owner is unavailable".into(),
                ))
            } else {
                Ok((requested_format, None))
            };
        };
        state.device.clone()
    };

    let claimed_handle = if constraint.is_some() {
        take_retained_usb_handle(&device, None)
    } else {
        open_claimed_usb_handle(&device)
    }
    .map_err(Error::Claim)?;
    let strict_owner = constraint.map(|_| Arc::clone(&claimed_handle.handle));
    let lock_requested = current_lock_requested_for_fd(device.fd);
    let mut cleanup_interface: Option<u8> = None;
    let mut clock_choice: Option<ClockChoice> = None;
    let mut uac2_alternate = None;
    let mut snapshot = None;
    let mut clean_descriptor = false;
    let mut clean_clock = None;
    let mut prior_cleanup_started = false;
    let mut strict_candidate = None;
    let mut strict_map = None;
    let mut strict_dsd_raw = None;
    if let Some(batch) = retry.as_deref_mut() {
        batch.clean = false;
    }
    let negotiated = (|| {
        let usb_device = claimed_handle.handle.device();
        let speed = resolve_device_speed(&usb_device);
        // Do not disturb a previous route when the present configuration has
        // no eligible named layout. Recheck after prior-route restoration.
        let preview = constraint
            .map(|constraint| {
                scan::preview_named_layout(&claimed_handle, requested_format, speed, constraint)
            })
            .transpose()?;
        if constraint.is_some() {
            let mut guard = SESSION_STATE.lock();
            let state = guard
                .as_mut()
                .ok_or_else(|| Error::InvalidState("no DAC is open".into()))?;
            state.requested_playback_format = Some(requested_format);
            state.playback_format = Some(requested_format);
            state.clock_status = None;
            state.clock_control_attempted = false;
            state.clock_control_succeeded = false;
            state.clock_verification_passed = false;
            state.dac_mode = DacMode::FullControl;
            state.direct_mode_refusal_reason = None;
        }
        prior_cleanup_started = true;
        if constraint.is_some() {
            clear_adc3_negotiation();
            if let Some(state) = SESSION_STATE.lock().as_mut() {
                state.negotiated_uac2_alternate = None;
            }
        }
        // SessionGuard excludes transfers; restore the preceding negotiation's
        // selector state before discovering this request's candidates.
        restore_requested_clock_route(&claimed_handle).map_err(Error::Transfer)?;
        if let Some(batch) = retry.as_deref_mut() {
            if claimed_handle.handle.as_raw() as usize == batch.owner && lock_requested {
                if let Ok(value) =
                    idle_snapshot(&claimed_handle.handle, &claimed_handle.claimed_interfaces)
                {
                    if batch.configuration.is_none() || batch.configuration == Some(value.0) {
                        batch.configuration = Some(value.0);
                        snapshot = Some(value);
                    }
                }
            }
        }
        if snapshot.is_some()
            && rate_policy == crate::RatePolicy::Exact
            && descriptor_shape_absent(&claimed_handle, requested_format, speed)
        {
            clean_descriptor = true;
            return Err(Error::Unsupported {
                reason: if requested_format.is_dop {
                    "no standard output descriptor carries the requested DoP PCM carrier"
                } else {
                    "no standard output descriptor carries the requested PCM format"
                }
                .into(),
                offered: offered_alt_settings(),
            });
        }
        let capability_model = if constraint.is_some() {
            None
        } else {
            let model = build_usb_capability_model(
                &usb_device,
                &claimed_handle.handle,
                speed,
                &claimed_handle.claimed_interfaces,
            )
            .ok();
            set_capability_model(model.clone());
            model
        };

        let (candidate, requested_format) = if let Some(constraint) = constraint {
            let prior = &preview.as_ref().expect("strict preview")[0];
            let fresh =
                scan::preview_named_layout(&claimed_handle, requested_format, speed, constraint)?;
            let selected = &fresh[0];
            if !uac2_live_alternate::same_strict_transport(&prior.0, &selected.0)
                || prior.1 != selected.1
            {
                return Err(Error::InvalidState(
                    "layout changed after prior-route cleanup".into(),
                ));
            }
            (selected.0.clone(), requested_format)
        } else {
            match select_owned_stream_candidate(&claimed_handle, requested_format, speed) {
                Ok(candidate) => (candidate, requested_format),
                Err(first) => {
                    if !matches!(first, SelectError::NoMatch(_))
                        || rate_policy != crate::RatePolicy::NearestSupported
                        || requested_format.dsd_transport == DsdTransportMode::Native
                        || requested_format.is_dop
                    {
                        set_last_error(Some(first.message().to_string()));
                        set_direct_mode_refusal_reason(Some(first.message().to_string()));
                        return Err(first.into_error(offered_alt_settings()));
                    }
                    let mut rates = capability_model
                        .as_ref()
                        .map(|model| rates_for_format(model, requested_format))
                        .unwrap_or_default();
                    rank_sample_rates(&mut rates, requested_format.sample_rate);
                    let mut replacement = None;
                    for rate in rates {
                        let target = PlaybackFormat {
                            sample_rate: rate,
                            ..requested_format
                        };
                        match select_owned_stream_candidate(&claimed_handle, target, speed) {
                            Ok(candidate) => {
                                replacement = Some((candidate, target));
                                break;
                            }
                            Err(SelectError::NoMatch(_)) => continue,
                            Err(error) => return Err(error.into_error(offered_alt_settings())),
                        }
                    }
                    replacement.ok_or_else(|| first.into_error(offered_alt_settings()))?
                }
            }
        };
        if constraint.is_some() {
            strict_candidate = Some(candidate.clone());
            strict_map = Some(preview.as_ref().expect("strict preview")[0].1.clone());
            if requested_format.dsd_transport == DsdTransportMode::Native {
                strict_dsd_raw = Some(
                    playback_map::strict_native_dsd_maps(
                        &usb_device,
                        &claimed_handle.handle,
                        &candidate,
                    )
                    .map_err(Error::Control)?
                    .1,
                );
            }
        }

        // Vendor pairs have no AudioControl clock. Negotiation stays read-only;
        // programmable DJM rates await stream setup and observed IN cadence.
        if let Some(profile) = vendor_pcm::for_candidate(&claimed_handle.handle, &candidate)
            .map_err(Error::Transfer)?
        {
            if requested_format.dsd_transport != DsdTransportMode::None
                || !profile.supports_rate(requested_format.sample_rate)
            {
                return Err(Error::Unsupported {
                    reason: "vendor PCM requires a supported native PCM rate".into(),
                    offered: offered_alt_settings(),
                });
            }
            set_effective_playback_format(requested_format);
            set_dac_mode(if profile.rate_control {
                DacMode::FullControl
            } else {
                DacMode::FixedClock
            });
            set_clock_status(None);
            set_clock_verification(
                false,
                false,
                !profile.rate_control,
                (!profile.rate_control).then_some(requested_format.sample_rate),
            );
            return Ok(requested_format);
        }

        // Clock controls and packet pacing use transport words, not source bytes.
        let requested_format = PlaybackFormat {
            sample_rate: native_wire_rate(requested_format, candidate.subslot_size).ok_or_else(
                || Error::Unsupported {
                    reason: "native DSD rate is not a whole wire word cadence".into(),
                    offered: offered_alt_settings(),
                },
            )?,
            ..requested_format
        };

        let original_clock = if snapshot.is_some()
            && !candidate.is_uac1
            && candidate.implicit_feedback.is_none()
            && !requested_format.is_dop
            && requested_format.dsd_transport == DsdTransportMode::None
            && !settings().has(crate::Quirk::SetInterfaceFirst)
        {
            candidate_audio_control_clock_choice(&usb_device, &claimed_handle.handle, &candidate)
                .ok()
                .flatten()
                .and_then(|(clock, choice)| {
                    if has_multiplier(Some(&choice))
                        || choice.path.iter().any(|hop| {
                            matches!(
                                hop.kind,
                                crate::clock_resolution::ClockHopKind::Selector { .. }
                            )
                        })
                    {
                        return None;
                    }
                    let rate =
                        get_wire_frequency(&claimed_handle.handle, clock, Some(&choice)).ok()?;
                    (rate > 0).then_some((clock, choice, rate))
                })
        } else {
            None
        };

        if let Err(error) = claimed_handle.ensure_interface_claimed(candidate.interface_number) {
            set_last_error(Some(error.clone()));
            set_direct_mode_refusal_reason(Some(error.clone()));
            return Err(Error::Claim(error));
        }

        guarded_layout_mutation(
            constraint.is_some(),
            || {
                let constraint = constraint.expect("strict constraint");
                let fresh = scan::preview_named_layout(
                    &claimed_handle,
                    requested_format,
                    speed,
                    constraint,
                )?;
                let prior = &preview.as_ref().expect("strict preview")[0];
                if strict_dsd_raw.as_ref().is_some_and(|raw| {
                    playback_map::strict_native_dsd_maps(
                        &usb_device,
                        &claimed_handle.handle,
                        &candidate,
                    )
                    .map_or(true, |(_, current)| &current != raw)
                }) || !fresh.iter().any(|(next, map, _)| {
                    uac2_live_alternate::same_strict_transport(next, &candidate) && *map == prior.1
                }) {
                    return Err(Error::InvalidState(
                        "layout changed before clock mutation".into(),
                    ));
                }
                Ok(())
            },
            || {
                claimed_handle
                    .set_alternate_setting(candidate.interface_number, 0)
                    .map_err(|error| {
                        let msg = format!(
                            "Failed to reset USB interface {} to alt 0 before negotiation: {}",
                            candidate.interface_number, error
                        );
                        set_last_error(Some(msg.clone()));
                        set_direct_mode_refusal_reason(Some(msg.clone()));
                        Error::Transfer(msg)
                    })
            },
        )?;
        cleanup_interface = Some(candidate.interface_number);
        thread::sleep(Duration::from_millis(100));
        apply_itf_mode(&claimed_handle, &candidate, requested_format.dsd_transport)
            .map_err(Error::Transfer)?;

        if constraint.is_none()
            && !candidate.is_uac1
            && adc3_route_for_candidate(&usb_device, &claimed_handle.handle, &candidate)
                .map_err(Error::Transfer)?
                .is_some()
        {
            let route =
                negotiate_adc3_clock(&claimed_handle, &candidate, requested_format.sample_rate)
                    .map_err(Error::Transfer)?;
            clock_choice = route.choice.clone();
            set_clock_status(route.choice.as_ref().map(|_| ClockStatus {
                reported_sample_rate: None,
            }));
            // The route was admitted through the shared gate; report it
            // verified only on an exact read now (honest reporting).
            let verified = super::adc3::adc3_rate_verified(
                &claimed_handle.handle,
                &route,
                requested_format.sample_rate,
            );
            remember_adc3_route(route);
            set_effective_playback_format(requested_format);
            set_dac_mode(DacMode::FixedClock);
            set_clock_verification(
                true,
                true,
                verified,
                verified.then_some(requested_format.sample_rate),
            );
            return Ok(requested_format);
        }
        // UAC1 owns endpoint rate controls, even in a configuration that also
        // contains UAC2 functions. Never bind another function's clock leaf.
        let clock = if candidate.is_uac1 {
            None
        } else {
            select_requested_clock_route(&claimed_handle, &candidate, requested_format.sample_rate)
                .map_err(Error::Transfer)?;
            candidate_audio_control_clock_choice(&usb_device, &claimed_handle.handle, &candidate)
                .map_err(Error::Transfer)?
                .map(|(clock, choice)| {
                    clock_choice = Some(choice);
                    clock
                })
        };

        let mut effective_format = requested_format;
        let mut dac_mode = DacMode::FullControl;
        let mut clock_attempted = false;
        let mut clock_succeeded = false;
        let mut rate_verified = false;
        let mut reported_rate = None;
        let mut last_message = None;

        if let Some(clock) = clock {
            if let Err(error) = claimed_handle.ensure_interface_claimed(clock.interface_number) {
                set_last_error(Some(error.clone()));
                set_direct_mode_refusal_reason(Some(error.clone()));
                return Err(Error::Claim(error));
            }
            set_clock_status(Some(ClockStatus {
                reported_sample_rate: None,
            }));
            // Raw multiplier hops must never degrade to the generic fixed-clock fallback.
            uac2_clock_ratio(clock_choice.as_ref()).map_err(Error::Transfer)?;
            if let Some(choice) = clock_choice.as_ref() {
                verify_uac2_clock_factors(&claimed_handle.handle, choice)
                    .map_err(Error::Transfer)?;
            }
            let current_rate =
                get_wire_frequency(&claimed_handle.handle, clock, clock_choice.as_ref()).ok();
            let supported_ranges =
                get_wire_frequency_ranges(&claimed_handle.handle, clock, clock_choice.as_ref())
                    .ok();

            if supported_ranges.as_ref().is_some_and(|ranges| {
                sampling_frequency_ranges_support_rate(ranges, requested_format.sample_rate)
            }) || supported_ranges.is_none()
            {
                log::info!(
                    "[USB] NEGOTIATION: usbClaimed={}, alt={}, endpoint=0x{:02x}, rate={}Hz",
                    claimed_handle
                        .claimed_interfaces
                        .contains(&candidate.interface_number),
                    candidate.alt_setting,
                    candidate.endpoint_address,
                    requested_format.sample_rate,
                );
                if settings().has(crate::Quirk::SetInterfaceFirst)
                    && candidate.implicit_feedback.is_none()
                    && requested_format.dsd_transport == DsdTransportMode::None
                {
                    claimed_handle
                        .set_alternate_setting(candidate.interface_number, candidate.alt_setting)
                        .map_err(|error| {
                            Error::Transfer(format!(
                                "interface-first negotiation activation failed: {error}"
                            ))
                        })?;
                }
                let clock_outcome = apply_wire_frequency(
                    &claimed_handle.handle,
                    clock,
                    clock_choice.as_ref(),
                    requested_format.sample_rate,
                    settings().settle_delay_ms(),
                );
                clock_attempted = true;
                clock_succeeded = clock_outcome.set_cur_succeeded || clock_outcome.clock_ok;
                rate_verified = clock_outcome.rate_verified;
                reported_rate = negotiation_reported_rate(
                    true,
                    current_rate,
                    clock_outcome.reported_sample_rate,
                );
                last_message = clock_outcome.message.clone();
                log::info!(
                    "[USB] NEGOTIATION CLOCK: confirmed={}Hz, clockOk={}, rateVerified={}, clockId={}, iface={}",
                    clock_outcome.reported_sample_rate.unwrap_or(0),
                    clock_outcome.clock_ok,
                    clock_outcome.rate_verified,
                    clock.clock_id,
                    clock.interface_number,
                );
                if has_pass_through_multiplier(clock_choice.as_ref()) {
                    // CLK-7: the source took the rate 1:1 through a multiplier
                    // with no ratio controls, as Linux passes it
                    // (references/linux/sound/usb/clock.c:434-439). No
                    // read-back proves the wire rate: the open's gate admits
                    // it rate-unverified only under require_verified_rate =
                    // false, and never takes a fixed-clock fallback.
                    if let Some(refusal) =
                        programmed_clock_refusal(&clock_outcome, requested_format.sample_rate)
                    {
                        return Err(refusal);
                    }
                    let gate = super::stream_open::rate_gate(
                        &super::stream_open::ClockEvidence {
                            is_uac1: false,
                            clock_present: true,
                            attempted: clock_outcome.write_attempted
                                || clock_outcome.set_cur_succeeded,
                            succeeded: clock_outcome.set_cur_succeeded,
                            verified: false,
                            reported: clock_outcome.reported_sample_rate,
                            requested: requested_format.sample_rate,
                            post_alt_mismatch: false,
                            multiplied: true,
                            pass_through: true,
                            dsd: requested_format.dsd_transport != DsdTransportMode::None,
                        },
                        false,
                    );
                    if gate != super::stream_open::ClockGate::Unverified {
                        return Err(Error::ClockUnverified {
                            requested_hz: requested_format.sample_rate,
                            reported_hz: clock_outcome
                                .reported_sample_rate
                                .filter(|rate| *rate > 0),
                        });
                    }
                    dac_mode = DacMode::FullControl;
                    set_effective_playback_format(requested_format);
                    set_dac_mode(dac_mode);
                    set_clock_verification(
                        true,
                        clock_outcome.set_cur_succeeded,
                        false,
                        clock_outcome.reported_sample_rate.filter(|rate| *rate > 0),
                    );
                    return Ok(requested_format);
                }
                let unusable_after_set = clock_outcome.set_cur_succeeded
                    && clock_outcome
                        .reported_sample_rate
                        .map_or(true, |rate| rate == 0)
                    && !clock_outcome.known_mismatch;
                let allow_unverified = settings().allow_unusable_clock_readback(
                    candidate.is_uac1,
                    true,
                    clock_outcome.set_cur_succeeded,
                    clock_outcome.reported_sample_rate,
                    has_multiplier(clock_choice.as_ref()),
                    requested_format.dsd_transport != DsdTransportMode::None,
                );
                if unusable_after_set && !allow_unverified {
                    return Err(Error::ClockUnverified {
                        requested_hz: requested_format.sample_rate,
                        reported_hz: None,
                    });
                }
                if let Some(refusal) =
                    programmed_clock_refusal(&clock_outcome, requested_format.sample_rate)
                {
                    return Err(refusal);
                }
                if allow_unverified && constraint.is_none() {
                    dac_mode = DacMode::FullControl;
                    set_effective_playback_format(requested_format);
                    set_dac_mode(dac_mode);
                    set_clock_verification(
                        true,
                        true,
                        false,
                        clock_outcome.reported_sample_rate.filter(|rate| *rate > 0),
                    );
                    return Ok(requested_format);
                }
                if clock_outcome.rate_verified
                    && clock_outcome.reported_sample_rate == Some(requested_format.sample_rate)
                {
                    if let Some(choice) = clock_choice.as_ref().filter(|choice| {
                        choice.resolution == crate::clock_resolution::ClockResolution::Resolved
                    }) {
                        uac2_alternate =
                            match super::uac2_live_alternate::select_uac2_live_alternate(
                                &claimed_handle,
                                &candidate,
                                requested_format,
                                choice,
                                constraint,
                            ) {
                                Ok(alternate) => alternate,
                                Err(error) => {
                                    // Multiplied routes already own a complete source
                                    // snapshot in the clock planner's outer rollback.
                                    let restore = if clock_outcome.set_cur_succeeded
                                        && !has_multiplier(Some(choice))
                                    {
                                        restore_uac2_rate_after_alternate_failure(
                                            &claimed_handle,
                                            &candidate,
                                            clock,
                                            choice,
                                            current_rate,
                                            requested_format.sample_rate,
                                        )
                                    } else {
                                        Ok(())
                                    };
                                    let eligible = matches!(
                                        error,
                                        super::uac2_live_alternate::LiveAlternateError::Unavailable
                                    ) && clock_outcome.write_attempted
                                        && clock_outcome.set_cur_succeeded
                                        && !clock_outcome.uncertain_write_seen
                                        && !requested_clock_route_active()
                                        && original_clock.as_ref().is_some_and(
                                            |(original, route, rate)| {
                                                original.clock_id == clock.clock_id
                                                    && original.interface_number
                                                        == clock.interface_number
                                                    && route == choice
                                                    && Some(*rate) == current_rate
                                            },
                                        );
                                    if eligible && restore.is_ok() {
                                        if let Some((_, route, rate)) = original_clock.clone() {
                                            clean_clock =
                                                Some((candidate.clone(), clock, route, rate));
                                        }
                                    }
                                    return Err(Error::Transfer(match restore {
                                        Ok(()) => error.to_string(),
                                        Err(restore_error) => format!("{error}; UAC2 source rate restoration uncertain: {restore_error}"),
                                    }));
                                }
                            };
                    }
                    dac_mode = DacMode::FullControl;
                    set_effective_playback_format(requested_format);
                    set_dac_mode(dac_mode);
                    set_clock_verification(
                        clock_attempted,
                        clock_succeeded,
                        rate_verified,
                        reported_rate,
                    );
                    if let Some(message) = last_message {
                        dev_eprintln!("USB direct: {}", message);
                    }
                    return Ok(requested_format);
                }
            } else {
                last_message = supported_ranges.as_ref().map(|ranges| {
                    format!(
                        "Requested {} Hz is not supported by clock {} on interface {}; supported rates: {}",
                        requested_format.sample_rate,
                        clock.clock_id,
                        clock.interface_number,
                        format_sampling_frequency_ranges(ranges),
                    )
                });
            }

            // CLK-7: with an unknown ratio no current rate proves the wire
            // cadence, so a pass-through route has no fixed-clock fallback.
            if has_pass_through_multiplier(clock_choice.as_ref())
                || has_multiplier(clock_choice.as_ref()) && current_rate.is_none()
            {
                return Err(Error::ClockUnverified {
                    requested_hz: requested_format.sample_rate,
                    reported_hz: reported_rate,
                });
            }
            if requested_format.dsd_transport == DsdTransportMode::Native {
                return Err(Error::Unsupported {
                    reason: "native DSD requires its exact wire clock rate".into(),
                    offered: offered_alt_settings(),
                });
            }
            if constraint.is_some() {
                return Err(Error::ClockUnverified {
                    requested_hz: requested_format.sample_rate,
                    reported_hz: reported_rate,
                });
            }
            let adaptive_rate = if has_multiplier(clock_choice.as_ref()) {
                // A multiplied route can fall back only to its proven current
                // wire cadence; RANGE alone does not establish a running rate.
                current_rate.filter(|rate| {
                    select_stream_candidate(
                        &usb_device,
                        &claimed_handle.handle,
                        PlaybackFormat {
                            sample_rate: *rate,
                            ..requested_format
                        },
                        speed,
                        &claimed_handle.claimed_interfaces,
                    )
                    .is_ok()
                })
            } else {
                choose_adaptive_sample_rate(
                    requested_format.sample_rate,
                    current_rate,
                    supported_ranges.as_deref(),
                    capability_model.as_ref(),
                    &usb_device,
                    &claimed_handle.handle,
                    speed,
                    requested_format,
                    &claimed_handle.claimed_interfaces,
                )?
            };
            if let Some(actual_rate) = adaptive_rate {
                effective_format.sample_rate = actual_rate;
                dac_mode = if actual_rate == requested_format.sample_rate {
                    DacMode::FixedClock
                } else {
                    DacMode::AdaptiveStreaming
                };
                rate_verified = adaptive_rate_verified(
                    clock_attempted,
                    current_rate,
                    reported_rate,
                    rate_verified,
                    actual_rate,
                );
                reported_rate =
                    negotiation_reported_rate(clock_attempted, current_rate, reported_rate);
            } else {
                if has_multiplier(clock_choice.as_ref()) {
                    return Err(Error::ClockUnverified {
                        requested_hz: requested_format.sample_rate,
                        reported_hz: reported_rate,
                    });
                }
                let message = last_message.unwrap_or_else(|| {
                    format!(
                        "Unable to verify DAC rate for requested {} Hz during negotiation; continuing with direct USB at the requested stream rate",
                        requested_format.sample_rate
                    )
                });
                reported_rate =
                    negotiation_reported_rate(clock_attempted, current_rate, reported_rate);
                last_message = Some(message);
            }
        } else if candidate.is_uac1 {
            // UAC1 rate control belongs to the active streaming endpoint.
            // Negotiation neither writes it nor claims a live rate readback.
            dac_mode = DacMode::FixedClock;
            set_clock_status(Some(ClockStatus {
                reported_sample_rate: None,
            }));
            last_message = Some(format!(
                "UAC 1.0 device: endpoint 0x{:02x} rate evidence awaits streaming alternate activation",
                candidate.endpoint_address,
            ));
        } else if constraint.is_some() {
            return Err(Error::ClockUnverified {
                requested_hz: requested_format.sample_rate,
                reported_hz: None,
            });
        } else if let Some(actual_rate) = choose_adaptive_sample_rate(
            requested_format.sample_rate,
            None,
            None,
            capability_model.as_ref(),
            &usb_device,
            &claimed_handle.handle,
            speed,
            requested_format,
            &claimed_handle.claimed_interfaces,
        )? {
            effective_format.sample_rate = actual_rate;
            dac_mode = if actual_rate == requested_format.sample_rate {
                DacMode::FixedClock
            } else {
                DacMode::AdaptiveStreaming
            };
            let inferred_message = if actual_rate == requested_format.sample_rate {
                format!(
                    "USB direct: no clock control entity; using fixed clock {} Hz",
                    actual_rate
                )
            } else {
                format!(
                    "USB direct: SET_CUR unavailable or unsupported; using adaptive mode at {} Hz for requested {} Hz",
                    actual_rate, requested_format.sample_rate
                )
            };
            dev_eprintln!("{}", inferred_message);
            last_message = Some(inferred_message);
        } else {
            let message = format!(
                "Unable to determine a usable fixed clock rate for requested {} Hz during negotiation; continuing direct USB with assumed stream rate",
                requested_format.sample_rate
            );
            last_message = Some(message);
        }

        // A changed effective rate must satisfy the same pairing and capacity
        // proof. In particular an implicit clock cannot silently degrade to the
        // playback path's unverified fixed-clock fallback.
        if candidate.implicit_feedback.is_some() {
            if !rate_verified
                || clock_choice.as_ref().map_or(true, |choice| {
                    choice.resolution != crate::clock_resolution::ClockResolution::Resolved
                })
            {
                return Err(Error::ImplicitFeedbackUnsupported);
            }
            let selected = if let Some(constraint) = constraint {
                scan::preview_named_layout(&claimed_handle, effective_format, speed, constraint)?
                    .into_iter()
                    .map(|(candidate, _, _)| candidate)
                    .find(|next| uac2_live_alternate::same_strict_transport(next, &candidate))
                    .ok_or_else(|| {
                        Error::InvalidState("implicit layout candidate changed".into())
                    })?
            } else {
                select_stream_candidate(
                    &usb_device,
                    &claimed_handle.handle,
                    effective_format,
                    speed,
                    &claimed_handle.claimed_interfaces,
                )
                .map_err(|e| e.into_error(offered_alt_settings()))?
            };
            if selected.implicit_feedback != candidate.implicit_feedback {
                return Err(Error::ImplicitFeedbackUnsupported);
            }
        }
        set_effective_playback_format(effective_format);
        set_dac_mode(dac_mode);
        set_clock_verification(
            clock_attempted,
            clock_succeeded,
            rate_verified,
            reported_rate,
        );
        if let Some(message) = last_message {
            dev_eprintln!("USB direct: {}", message);
        }
        Ok(effective_format)
    })();

    let negotiated = if negotiated.is_ok() && constraint.is_some() {
        let final_candidate = uac2_alternate
            .as_ref()
            .map(|alt| &alt.candidate)
            .or(strict_candidate.as_ref());
        match (final_candidate, constraint) {
            (Some(pin), Some(constraint)) => {
                match scan::preview_named_layout(
                    &claimed_handle,
                    requested_format,
                    resolve_device_speed(&claimed_handle.handle.device()),
                    constraint,
                )
                .and_then(|candidates| {
                    candidates
                        .into_iter()
                        .find(|(candidate, _, _)| {
                            uac2_live_alternate::same_strict_transport(candidate, pin)
                        })
                        .map(|(_, map, _)| map)
                        .ok_or_else(|| Error::InvalidState("final layout candidate changed".into()))
                }) {
                    Ok(map)
                        if strict_dsd_raw.as_ref().map_or(true, |raw| {
                            playback_map::strict_native_dsd_maps(
                                &claimed_handle.handle.device(),
                                &claimed_handle.handle,
                                pin,
                            )
                            .is_ok_and(|(_, current)| &current == raw)
                        }) && uac2_alternate
                            .as_ref()
                            .and_then(|alt| alt.layout_map.as_ref())
                            .or(strict_map.as_ref())
                            == Some(&map) =>
                    {
                        strict_map = Some(map);
                        negotiated
                    }
                    Ok(_) => Err(Error::InvalidState("final layout map changed".into())),
                    Err(error) => Err(error),
                }
            }
            _ => Err(Error::InvalidState("final layout candidate missing".into())),
        }
    } else {
        negotiated
    };
    let restoration_error = if negotiated.is_err() && prior_cleanup_started {
        restore_requested_clock_route(&claimed_handle).err()
    } else {
        None
    };
    let cleanup_ok = if constraint.is_some() && !prior_cleanup_started {
        // Preview did not acquire mutable leases. Return the exact owner as-is;
        // even an old active-interface record must not trigger a new reset.
        *IDLE_LOCK.lock() = Some(claimed_handle.into_idle_lock());
        true
    } else {
        cleanup_claimed_handle(claimed_handle, cleanup_interface, lock_requested)
    };
    if !cleanup_ok || (negotiated.is_err() && prior_cleanup_started) {
        clear_adc3_negotiation();
        if let Some(state) = SESSION_STATE.lock().as_mut() {
            state.requested_playback_format = None;
            state.playback_format = None;
            state.clock_status = None;
            state.clock_control_attempted = false;
            state.clock_control_succeeded = false;
            state.clock_verification_passed = false;
            state.negotiated_uac2_alternate = None;
            state.negotiated_layout_candidate = None;
            state.negotiated_layout_map = None;
            state.negotiated_dsd_raw_map = None;
            state.negotiated_layout_owner = None;
        }
    }
    if negotiated.is_err() && restoration_error.is_none() && cleanup_ok {
        if let (Some(batch), Some(expected)) = (retry, snapshot.as_ref()) {
            let idle = IDLE_LOCK.lock();
            if let Some(retained) = idle
                .as_ref()
                .filter(|idle| idle.handle.as_raw() as usize == batch.owner)
            {
                let unchanged = idle_snapshot(&retained.handle, &retained.claimed_interfaces)
                    .is_ok_and(|actual| &actual == expected);
                let clock_restored =
                    clean_clock
                        .as_ref()
                        .is_some_and(|(candidate, clock, choice, rate)| {
                            let config = retained.handle.device().active_config_descriptor().ok();
                            config
                                .as_ref()
                                .and_then(|config| {
                                    strict_implicit_clock(
                                        config,
                                        &retained.handle,
                                        choice.control_interface,
                                        candidate.terminal_link,
                                    )
                                })
                                .as_ref()
                                == Some(choice)
                                && get_wire_frequency(&retained.handle, *clock, Some(choice)).ok()
                                    == Some(*rate)
                                && uac2_source_controls(
                                    &retained.handle,
                                    clock.interface_number,
                                    clock.clock_id,
                                )
                                .is_some_and(|controls| {
                                    crate::clock_resolution::clock_validity(controls, || {
                                        get_clock_validity(
                                            &retained.handle,
                                            clock.interface_number,
                                            clock.clock_id,
                                        )
                                    })
                                    .is_ok()
                                })
                        });
                batch.clean = unchanged && (clean_descriptor || clock_restored);
            }
        }
    }
    if restoration_error.is_some() || !cleanup_ok {
        return Err(Error::Transfer(format!(
            "USB negotiation could not restore a PCM-safe idle state: original={:?}; route restoration={:?}; cleanup_ok={cleanup_ok}",
            negotiated.as_ref().err(), restoration_error,
        )));
    }
    if negotiated.is_ok() {
        if let Some(state) = SESSION_STATE.lock().as_mut() {
            state.negotiated_layout_candidate = uac2_alternate
                .as_ref()
                .map(|alt| alt.candidate.clone())
                .or(strict_candidate);
            state.negotiated_layout_map = strict_map;
            state.negotiated_dsd_raw_map = strict_dsd_raw;
            state.negotiated_layout_owner = strict_owner;
            state.negotiated_uac2_alternate = uac2_alternate;
        }
    }
    negotiated.map(|format| (format, clock_choice))
}

/// Roll back only a source whose pre-write cadence and current route are proven.
/// Never write through a changed selector route or invent a missing old rate.
fn restore_uac2_rate_after_alternate_failure(
    claimed: &ClaimedHandle,
    candidate: &IsoStreamCandidate,
    clock: AudioControlClock,
    choice: &ClockChoice,
    previous_rate: Option<u32>,
    attempted_rate: u32,
) -> Result<(), String> {
    let previous_rate = previous_rate
        .filter(|rate| *rate != 0)
        .ok_or("pre-write source rate was not proven; preserving current state")?;
    let device = claimed.handle.device();
    let config = device
        .active_config_descriptor()
        .map_err(|error| error.to_string())?;
    if config.number() != candidate.configuration_number {
        return Err("live configuration changed; preserving current state".into());
    }
    let live_choice = || {
        strict_implicit_clock(
            &config,
            &claimed.handle,
            choice.control_interface,
            candidate.terminal_link,
        )
    };
    if live_choice().as_ref() != Some(choice) {
        return Err("live clock choice changed; preserving current state".into());
    }
    let live_rate = get_wire_frequency(&claimed.handle, clock, Some(choice))?;
    if live_choice().as_ref() != Some(choice) {
        return Err("live clock choice changed during rate proof; preserving current state".into());
    }
    if live_rate == previous_rate {
        return Ok(());
    }
    if live_rate != attempted_rate {
        return Err(format!(
            "live source rate changed externally to {live_rate} Hz; preserving current state"
        ));
    }
    let restored = apply_wire_frequency(
        &claimed.handle,
        clock,
        Some(choice),
        previous_rate,
        settings().settle_delay_ms(),
    );
    if !restored.clock_ok
        || restored.uncertain_write_seen
        || !restored.rate_verified
        || restored.reported_sample_rate != Some(previous_rate)
    {
        return Err(restored.message.unwrap_or_else(|| {
            format!("could not verify restored source rate {previous_rate} Hz")
        }));
    }
    Ok(())
}

pub(super) fn choose_adaptive_sample_rate(
    requested_sample_rate: u32,
    current_rate: Option<u32>,
    supported_ranges: Option<&[SamplingFrequencySubrange]>,
    capability_model: Option<&CapabilityModel>,
    device: &Device<Context>,
    handle: &DeviceHandle<Context>,
    speed: Speed,
    requested_format: PlaybackFormat,
    claimed_interfaces: &[u8],
) -> Result<Option<u32>, crate::Error> {
    if requested_format.dsd_transport == DsdTransportMode::Native {
        return Ok(current_rate.filter(|rate| *rate == requested_sample_rate));
    }
    let has_rate_evidence = current_rate.is_some()
        || supported_ranges.is_some_and(|ranges| !ranges.is_empty())
        || capability_model
            .is_some_and(|capabilities| !capabilities.supported_sample_rates.is_empty());

    if !has_rate_evidence {
        return Ok(None);
    }

    let mut candidates = Vec::new();
    if let Some(current_rate) = current_rate {
        candidates.push(current_rate);
    }
    if let Some(ranges) = supported_ranges {
        candidates.extend(candidate_rates_from_supported_ranges(
            ranges,
            requested_sample_rate,
        ));
    }
    if let Some(capability_model) = capability_model {
        candidates.extend(capability_model.supported_sample_rates.iter().copied());
    }
    candidates.sort_unstable();
    candidates.dedup();

    let mut ordered_candidates = Vec::new();
    if let Some(current_rate) = current_rate {
        ordered_candidates.push(current_rate);
    }
    ordered_candidates.extend(preferred_adaptive_sample_rates(requested_sample_rate));
    if let Some(ranges) = supported_ranges {
        ordered_candidates.extend(candidate_rates_from_supported_ranges(
            ranges,
            requested_sample_rate,
        ));
    }
    ordered_candidates.extend(candidates);
    rank_sample_rates(&mut ordered_candidates, requested_sample_rate);

    for candidate_rate in ordered_candidates {
        let candidate_format = PlaybackFormat {
            sample_rate: candidate_rate,
            ..requested_format
        };
        if select_stream_candidate(device, handle, candidate_format, speed, claimed_interfaces)
            .is_ok()
        {
            return Ok(Some(candidate_rate));
        }
    }

    Ok(None)
}

fn rate_family(rate: u32) -> u8 {
    if rate > 0 && rate % 11025 == 0 {
        1
    } else if rate > 0 && rate % 8000 == 0 {
        2
    } else {
        0
    }
}

#[doc(hidden)]
pub fn rank_sample_rates(rates: &mut Vec<u32>, requested: u32) {
    rates.retain(|rate| *rate > 0);
    rates.sort_unstable_by_key(|&rate| {
        let class = if rate == requested {
            0
        } else if rate < requested && requested % rate == 0 {
            1
        } else if rate < requested
            && rate_family(rate) != 0
            && rate_family(rate) == rate_family(requested)
        {
            2
        } else if rate < requested {
            3
        } else {
            4
        };
        (
            class,
            if rate <= requested {
                u32::MAX - rate
            } else {
                rate
            },
        )
    });
    rates.dedup();
}

pub(super) fn rates_for_format(model: &CapabilityModel, format: PlaybackFormat) -> Vec<u32> {
    use crate::capabilities::AltFormat;
    let expected = match format.pcm_encoding {
        PcmEncoding::Unsigned8 => AltFormat::PcmU8,
        PcmEncoding::Float32 => AltFormat::PcmFloat32,
        _ => AltFormat::Pcm,
    };
    let mut rates = Vec::new();
    for alt in &model.alt_settings {
        if alt.format != expected
            || alt.channels != format.channels
            || !model_alternate_carries_depth(alt, format)
        {
            continue;
        }
        rates.extend(alt.sample_rates.iter().copied());
        let ranges: Vec<_> = alt
            .rate_ranges
            .iter()
            .map(|r| SamplingFrequencySubrange {
                min: r.min_hz,
                max: r.max_hz,
                res: r.step_hz,
            })
            .collect();
        rates.extend(candidate_rates_from_supported_ranges(
            &ranges,
            format.sample_rate,
        ));
    }
    rates
}

/// Whether a cached model alternate carries the request's depth, by the rule
/// the transport's selector applies ([`alternate_carries_depth`]): signed PCM
/// on the container (`capabilities::pcm_request_depth`; ALSA picks the format
/// from bSubslotSize alone, `references/linux/sound/usb/format.c:104-130`
/// `parse_audio_format_i_type`; Frmts20 §2.3.1.3), DoP, PCM8 and float on the
/// exact resolution. Without it a 3/20 alternate the selector admits for a
/// 24-bit request is refused here first (DESC2-1).
fn model_alternate_carries_depth(
    alt: &crate::capabilities::AltSetting,
    format: PlaybackFormat,
) -> bool {
    alternate_carries_depth(format, alt.subslot_bytes, alt.valid_bits)
}

/// The cached capability model already rules out this PCM candidate.
///
/// ALSA builds one format table per alternate at probe time and never offers or
/// tries a rate that table lacks: `hw_rule_rate` (sound/usb/pcm.c:844-862) only
/// widens the rate interval from the parsed formats, which come from the Type-I
/// rate list (format.c `parse_audio_format_rates_v1`) or the clock RANGE
/// (`parse_audio_format_rates_v2v3`, shared by UAC2 and UAC3), and a BADD
/// alternate is fixed at 48 kHz (stream.c:1076-1077). The model is that table,
/// so excluding a candidate here is a read-only decision: no USB request is made
/// and no clean certificate is needed. Only explicit rate evidence excludes; an
/// unknown encoding, an empty or malformed rate list, a UAC1 list without the
/// strict Type-I witness, or a vendor profile leaves the candidate to negotiation.
pub(super) fn model_excludes(model: &CapabilityModel, format: PlaybackFormat) -> bool {
    use crate::capabilities::AltFormat;
    if format.is_dop || format.dsd_transport != DsdTransportMode::None {
        return false;
    }
    let expected = match format.pcm_encoding {
        PcmEncoding::Unsigned8 => AltFormat::PcmU8,
        PcmEncoding::Float32 => AltFormat::PcmFloat32,
        PcmEncoding::Signed => AltFormat::Pcm,
    };
    // An opaque encoding on the same channel count may still carry PCM.
    if model.alt_settings.iter().any(|alt| {
        alt.channels == format.channels
            && alt.format == AltFormat::Other
            && !model.native_only_aliases.contains(&(
                alt.interface_number,
                alt.alt_setting,
                alt.endpoint_address,
            ))
    }) {
        return false;
    }
    let mut matching = model
        .alt_settings
        .iter()
        .filter(|alt| {
            alt.format == expected
                && alt.channels == format.channels
                && model_alternate_carries_depth(alt, format)
        })
        .peekable();
    if matching.peek().is_none() {
        // No alternate has this shape; only a complete snapshot proves that.
        return model.exclusion_snapshot_complete;
    }
    let rate = format.sample_rate;
    !matching.any(|alt| {
        let evidence = match alt.uac_version {
            crate::UacVersion::V2 | crate::UacVersion::V3 => true,
            crate::UacVersion::V1 => model.complete_uac1_rate_alternates.contains(&(
                alt.interface_number,
                alt.alt_setting,
                alt.endpoint_address,
            )),
            crate::UacVersion::Unknown => false,
        };
        if !evidence
            || alt.rate_ranges.is_empty()
            || alt
                .rate_ranges
                .iter()
                .any(|r| r.min_hz == 0 || r.min_hz > r.max_hz)
        {
            return true;
        }
        alt.sample_rates.contains(&rate)
            || alt.rate_ranges.iter().any(|r| {
                // A zero-resolution triplet contributes its minimum only, as
                // ALSA's parse_uac2_sample_rate_range loop does (format.c:448-478).
                if r.step_hz == 0 {
                    rate == r.min_hz
                } else {
                    (r.min_hz..=r.max_hz).contains(&rate) && (rate - r.min_hz) % r.step_hz == 0
                }
            })
    })
}

pub(super) fn preferred_adaptive_sample_rates(requested_sample_rate: u32) -> Vec<u32> {
    let mut preferred = Vec::new();
    for rate in [
        requested_sample_rate,
        48_000,
        96_000,
        192_000,
        384_000,
        44_100,
        88_200,
        176_400,
        352_800,
    ] {
        if !preferred.contains(&rate) {
            preferred.push(rate);
        }
    }
    preferred
}

pub(super) fn candidate_rates_from_supported_ranges(
    ranges: &[SamplingFrequencySubrange],
    requested_sample_rate: u32,
) -> Vec<u32> {
    let mut candidates = Vec::new();
    let preferred = preferred_adaptive_sample_rates(requested_sample_rate);

    for range in ranges {
        if range.min > range.max {
            continue;
        }
        if range.res == 0 {
            if range.min == range.max {
                candidates.push(range.min);
            }
            continue;
        }
        if range.min == range.max {
            candidates.push(range.min);
            continue;
        }

        for rate in preferred.iter().copied().chain(
            (1..=requested_sample_rate)
                .take_while(|v| v.saturating_mul(*v) <= requested_sample_rate)
                .filter(|v| requested_sample_rate % *v == 0)
                .flat_map(|v| [v, requested_sample_rate / v]),
        ) {
            if sampling_frequency_ranges_support_rate(std::slice::from_ref(range), rate) {
                candidates.push(rate);
            }
        }

        let family_unit = match rate_family(requested_sample_rate) {
            1 => 11_025,
            2 => 8_000,
            _ => 0,
        };
        if let Some(family_index) = range
            .max
            .min(requested_sample_rate.saturating_sub(1))
            .checked_div(family_unit)
        {
            let mut rate = family_index * family_unit;
            while rate >= range.min && rate > 0 {
                if sampling_frequency_ranges_support_rate(std::slice::from_ref(range), rate) {
                    candidates.push(rate);
                    break;
                }
                rate = rate.saturating_sub(family_unit);
            }
        }
        let steps = requested_sample_rate.saturating_sub(range.min) / range.res;
        for index in [steps, steps.saturating_add(1)] {
            if let Some(rate) = range.min.checked_add(index.saturating_mul(range.res)) {
                if rate <= range.max {
                    candidates.push(rate);
                }
            }
        }
        candidates.push(range.min);
        let last = range.min + ((range.max - range.min) / range.res) * range.res;
        if last != range.min {
            candidates.push(last);
        }
    }

    candidates.sort_unstable();
    candidates.dedup();
    candidates
}

pub(super) fn sanitize_playback_format(playback_format: PlaybackFormat) -> PlaybackFormat {
    let bit_depth = if playback_format.is_dop {
        match playback_format.bit_depth {
            24 | 32 => playback_format.bit_depth,
            _ => 24,
        }
    } else if playback_format.dsd_transport == DsdTransportMode::Native {
        playback_format.bit_depth
    } else if playback_format.pcm_encoding == PcmEncoding::Unsigned8 {
        8
    } else if playback_format.pcm_encoding == PcmEncoding::Float32 {
        32
    } else {
        match playback_format.bit_depth {
            16 | 24 | 32 => playback_format.bit_depth,
            _ => 16,
        }
    };
    PlaybackFormat {
        pcm_encoding: playback_format.pcm_encoding,
        sample_rate: playback_format.sample_rate.max(8_000),
        bit_depth,
        channels: playback_format.channels.max(1),
        is_dop: playback_format.is_dop,
        dsd_transport: playback_format.dsd_transport,
        dsd_bit_rate: playback_format.dsd_bit_rate,
    }
}

/// Ranks an alternate that drops low bits of the request behind every
/// alternate that keeps them all.
const TRUNCATING_ALTERNATE_PENALTY: u32 = 8;

/// Whether a PCM alternate of this subslot and bit resolution carries the
/// request's depth. Signed PCM matches on the container
/// ([`crate::capabilities::pcm_request_depth`], Frmts20 §2.3.1.3 and
/// `references/linux/sound/usb/format.c:104-130`): a 20-bit alternate in a 3-
/// or 4-byte subslot carries a 24-bit request. A DoP carrier, PCM8 and float
/// still need the exact resolution: DoP loses DSD bits in a narrower
/// alternate, and the other two have one defined resolution each.
pub(super) fn alternate_carries_depth(
    playback_format: PlaybackFormat,
    subslot_size: u8,
    bit_resolution: u8,
) -> bool {
    if playback_format.pcm_encoding == PcmEncoding::Signed
        && !playback_format.is_dop
        && playback_format.dsd_transport == DsdTransportMode::None
    {
        crate::capabilities::pcm_request_depth(subslot_size, bit_resolution)
            == Some(playback_format.bit_depth)
    } else {
        bit_resolution == playback_format.bit_depth
    }
}

pub(super) fn transport_compatibility_penalty(
    stream_format: &StreamingInterfaceFormat,
    playback_format: PlaybackFormat,
) -> u32 {
    let is_native_dsd = playback_format.dsd_transport == DsdTransportMode::Native;
    let fmt_ok = if is_native_dsd {
        stream_format.native_dsd.is_some()
    } else {
        stream_format.format_tag == playback_format.pcm_encoding.format_tag()
            || stream_format.uac2_formats.is_some_and(|bits| {
                bits & (1 << (playback_format.pcm_encoding.format_tag() - 1)) != 0
            })
    };
    if !fmt_ok
        || (!is_native_dsd
            && ambiguous_type_i_pcm(
                stream_format.uac2_formats,
                stream_format.subslot_size,
                stream_format.bit_resolution,
            ))
    {
        return u32::MAX;
    }
    if stream_format.subslot_size == 0 || stream_format.channels == 0 {
        return u32::MAX;
    }
    if stream_format.channels != playback_format.channels {
        return u32::MAX;
    }
    if !is_native_dsd {
        if (playback_format.pcm_encoding == PcmEncoding::Unsigned8
            && stream_format.subslot_size != 1)
            || (playback_format.pcm_encoding == PcmEncoding::Float32
                && stream_format.subslot_size != 4)
        {
            return u32::MAX;
        }
        let Some(min_subslot_size) = bytes_per_sample(playback_format.bit_depth) else {
            return u32::MAX;
        };
        if !alternate_carries_depth(
            playback_format,
            stream_format.subslot_size,
            stream_format.bit_resolution,
        ) {
            return u32::MAX;
        }
        if stream_format.subslot_size < min_subslot_size as u8 {
            return u32::MAX;
        }

        let container_bits = u32::from(stream_format.subslot_size) * 8;
        if u32::from(stream_format.bit_resolution) > container_bits {
            return u32::MAX;
        }

        // An alternate that keeps every requested bit always ranks ahead of
        // one that drops low bits (`pcm_request_depth`); the subslot
        // difference is at most 2.
        let truncation = if stream_format.bit_resolution < playback_format.bit_depth {
            TRUNCATING_ALTERNATE_PENALTY
        } else {
            0
        };
        u32::from(stream_format.subslot_size) - min_subslot_size as u32 + truncation
    } else {
        let container_bits = u32::from(stream_format.subslot_size) * 8;
        if u32::from(stream_format.bit_resolution) > container_bits {
            return u32::MAX;
        }
        0
    }
}

pub(super) fn transport_compatibility_penalty_for_candidate(
    candidate: &IsoStreamCandidate,
    playback_format: PlaybackFormat,
) -> u32 {
    transport_compatibility_penalty(
        &StreamingInterfaceFormat {
            format_tag: candidate.format_tag,
            uac2_formats: candidate.uac2_formats,
            native_dsd: candidate.native_dsd,
            channels: candidate.channels,
            subslot_size: candidate.subslot_size,
            bit_resolution: candidate.bit_resolution,
            terminal_link: candidate.terminal_link,
            is_uac1: candidate.is_uac1,
            sample_rate_ranges: vec![],
        },
        playback_format,
    )
}

/// A stereo 16-bit PCM model alternate for the exclusion tests.
#[cfg(test)]
pub(super) fn test_model_alt(
    uac_version: crate::UacVersion,
    ranges: &[(u32, u32, u32)],
) -> crate::capabilities::AltSetting {
    use crate::capabilities::{AltFormat, AltSetting, EndpointUsage, Pacing, RateRange, SyncKind};
    let rate_ranges: Vec<_> = ranges
        .iter()
        .map(|&(min_hz, max_hz, step_hz)| RateRange {
            min_hz,
            max_hz,
            step_hz,
        })
        .collect();
    AltSetting {
        interface_number: 1,
        alt_setting: 1,
        endpoint_address: 1,
        format: AltFormat::Pcm,
        channels: 2,
        subslot_bytes: 2,
        valid_bits: 16,
        sample_rates: rate_ranges
            .iter()
            .filter(|r| r.min_hz == r.max_hz)
            .map(|r| r.min_hz)
            .collect(),
        rate_ranges,
        sync_type: SyncKind::Asynchronous,
        feedback_endpoint: Some(0x81),
        max_packet_bytes: 196,
        service_interval_us: 1000,
        uac_version,
        endpoint_interval: 4,
        usage: EndpointUsage::Data,
        refresh: 0,
        synch_address: 0x81,
        pacing: Some(Pacing::Adaptive),
    }
}

#[cfg(test)]
mod evidence_tests {
    use super::uac1_type_i_excludes;
    use super::{
        adaptive_rate_verified, candidate_rates_from_supported_ranges, model_excludes,
        negotiation_reported_rate, rank_sample_rates, rates_for_format, test_model_alt,
    };
    use crate::transport::types::SamplingFrequencySubrange;

    #[test]
    fn strict_first_setter_requires_current_plan() {
        use std::cell::RefCell;
        let trace = RefCell::new(Vec::new());
        let result = super::guarded_layout_mutation(
            true,
            || {
                trace.borrow_mut().push("revalidate");
                Err(crate::Error::InvalidState("changed map".into()))
            },
            || {
                trace.borrow_mut().push("set_alt_zero");
                Ok(())
            },
        );
        assert!(matches!(result, Err(crate::Error::InvalidState(_))));
        assert_eq!(*trace.borrow(), ["revalidate"]);
        trace.borrow_mut().clear();
        super::guarded_layout_mutation(
            true,
            || {
                trace.borrow_mut().push("revalidate");
                Ok(())
            },
            || {
                trace.borrow_mut().push("set_alt_zero");
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(*trace.borrow(), ["revalidate", "set_alt_zero"]);
    }

    #[test]
    fn uac1_clean_exclusion_requires_complete_standard_rate_and_encoding() {
        use crate::transport::types::{DsdTransportMode, PcmEncoding, PlaybackFormat};
        let descriptor = [
            7, 0x24, 1, 1, 0, 1, 0, 11, 0x24, 2, 1, 2, 2, 16, 1, 0x80, 0xbb, 0,
        ];
        let request = PlaybackFormat {
            pcm_encoding: PcmEncoding::Signed,
            sample_rate: 44_100,
            bit_depth: 16,
            channels: 2,
            is_dop: false,
            dsd_transport: DsdTransportMode::None,
            dsd_bit_rate: 0,
        };
        assert_eq!(uac1_type_i_excludes(&descriptor, request), Some(true));
        assert_eq!(
            uac1_type_i_excludes(
                &descriptor,
                PlaybackFormat {
                    sample_rate: 48_000,
                    ..request
                }
            ),
            Some(false)
        );
        assert_eq!(
            uac1_type_i_excludes(
                &descriptor,
                PlaybackFormat {
                    pcm_encoding: PcmEncoding::Float32,
                    bit_depth: 32,
                    sample_rate: 48_000,
                    ..request
                }
            ),
            Some(true)
        );
        let mut truncated = descriptor.to_vec();
        truncated[14] = 2;
        assert_eq!(uac1_type_i_excludes(&truncated, request), None);
        let mut zero_rate = descriptor;
        zero_rate[15..18].fill(0);
        assert_eq!(uac1_type_i_excludes(&zero_rate, request), None);
        let mut unknown_tag = descriptor;
        unknown_tag[5] = 0xff;
        assert_eq!(uac1_type_i_excludes(&unknown_tag, request), None);
    }

    #[test]
    fn uac1_rate_witness_rejects_truncated_and_unknown_lists() {
        let complete = [
            7, 0x24, 1, 1, 0, 1, 0, 14, 0x24, 2, 1, 2, 2, 16, 2, 0x44, 0xac, 0, 0x80, 0xbb, 0,
        ];
        assert!(super::complete_uac1_type_i(&complete));
        assert!(!super::complete_uac1_type_i(
            &complete[..complete.len() - 1]
        ));
        let mut zero = complete;
        zero[15..18].fill(0);
        assert!(!super::complete_uac1_type_i(&zero));
        let mut private = complete;
        private[5] = 0xff;
        assert!(!super::complete_uac1_type_i(&private));
    }
    #[test]
    fn uac2_exclusion_requires_complete_standard_type_i() {
        let descriptor = [
            16, 0x24, 1, 1, 0, 1, 1, 0, 0, 0, 2, 0, 0, 0, 0, 0, 6, 0x24, 2, 1, 2, 16,
        ];
        assert!(super::complete_uac2_type_i(&descriptor));
        assert!(!super::complete_uac2_type_i(&descriptor[..21]));
        let mut private = descriptor;
        private[9] = 0x80;
        assert!(!super::complete_uac2_type_i(&private));
        // RAW_DATA alone (D10 Balanced alt 3) is complete: it rules PCM out.
        let mut raw = descriptor;
        raw[6] = 0;
        raw[9] = 0x80;
        assert!(super::complete_uac2_type_i(&raw));
        let mut bad_format = descriptor;
        bad_format[21] = 24;
        assert!(!super::complete_uac2_type_i(&bad_format));
    }

    // DESC-1: a bmFormats with no bit set is PCM, as Linux reads it
    // (references/linux/sound/usb/format.c:91-97, scan::uac2_type_i_formats),
    // so the alternate is complete standard Type I shape evidence too.
    // RAW_DATA (D31) stays non-PCM (format.c:60-66): alone it is complete
    // evidence that rules PCM out (the Topping D10 rule from main), never PCM.
    #[test]
    fn uac2_type_i_with_no_format_bit_is_complete_pcm_evidence() {
        let mut no_bit = [
            16, 0x24, 1, 1, 0, 1, 1, 0, 0, 0, 2, 0, 0, 0, 0, 0, 6, 0x24, 2, 1, 2, 16,
        ];
        no_bit[6] = 0;
        assert!(super::complete_uac2_type_i(&no_bit));
        use crate::transport::types::{DsdTransportMode, PcmEncoding, PlaybackFormat};
        let request = PlaybackFormat {
            pcm_encoding: PcmEncoding::Signed,
            sample_rate: 48_000,
            bit_depth: 16,
            channels: 2,
            is_dop: false,
            dsd_transport: DsdTransportMode::None,
            dsd_bit_rate: 0,
        };
        assert!(matches!(
            super::alt_shape_evidence(1, 2, 0x20, &no_bit, request),
            super::AltShapeEvidence::Uac2Rate { .. }
        ));
        let mut raw_data = no_bit;
        raw_data[9] = 0x80;
        assert!(super::complete_uac2_type_i(&raw_data));
        assert_eq!(
            super::alt_shape_evidence(1, 2, 0x20, &raw_data, request),
            super::AltShapeEvidence::Absent
        );
    }

    #[test]
    fn complete_direct_uac2_route_requires_successful_unambiguous_range_exclusion() {
        let stream = [
            16, 0x24, 1, 1, 0, 1, 1, 0, 0, 0, 2, 0, 0, 0, 0, 0, 6, 0x24, 2, 1, 2, 16,
        ];
        let control = [
            17, 0x24, 2, 1, 1, 1, 0, 5, 0, 0, 0, 0, 0, 0, 0, 0, 0, 8, 0x24, 10, 5, 0, 1, 0, 0,
        ];
        let mut range = vec![2, 0];
        for rate in [48_000u32, 96_000] {
            range.extend_from_slice(&rate.to_le_bytes());
            range.extend_from_slice(&rate.to_le_bytes());
            range.extend_from_slice(&0u32.to_le_bytes());
        }
        assert!(super::complete_uac2_type_i(&stream));
        assert!(super::complete_uac2_direct_clock(&control, 1, 5));
        let parsed = super::parse_sampling_frequency_ranges(&range).unwrap();
        assert!(super::complete_live_range_excludes(&parsed, 192_000));
        assert!(!super::complete_live_range_excludes(&parsed, 96_000));
        assert!(super::parse_sampling_frequency_ranges(&range[..range.len() - 1]).is_err());
        assert!(!super::complete_live_range_excludes(&[], 192_000));
        let ambiguous = [SamplingFrequencySubrange {
            min: 48_000,
            max: 96_000,
            res: 0,
        }];
        assert!(!super::complete_live_range_excludes(&ambiguous, 192_000));
        let mut bad_link = control;
        bad_link[7] = 6;
        assert!(!super::complete_uac2_direct_clock(&bad_link, 1, 5));
    }

    #[test]
    fn selector_exclusion_requires_complete_sources_and_unambiguous_entities() {
        let descriptors = [
            17, 0x24, 2, 1, 1, 1, 0, 40, 0, 0, 0, 0, 0, 0, 0, 0, 0, 9, 0x24, 11, 40, 2, 16, 17, 3,
            0, 8, 0x24, 10, 16, 0, 1, 0, 0, 8, 0x24, 10, 17, 0, 1, 0, 0,
        ];
        assert_eq!(
            super::uac2_selector_sources(&descriptors, 1),
            Some((40, vec![16, 17]))
        );
        assert_eq!(
            super::uac2_selector_sources(&descriptors[..descriptors.len() - 8], 1),
            None
        );
        let mut duplicate = descriptors.to_vec();
        duplicate.extend_from_slice(&descriptors[26..34]);
        assert_eq!(super::uac2_selector_sources(&duplicate, 1), None);
        let mut unknown = descriptors;
        unknown[23] = 18;
        assert_eq!(super::uac2_selector_sources(&unknown, 1), None);
    }

    #[test]
    fn adaptive_rates_follow_downsampling_order() {
        let mut rates = vec![44_100, 192_000, 48_000, 96_000, 48_000];
        rank_sample_rates(&mut rates, 192_000);
        assert_eq!(rates, vec![192_000, 96_000, 48_000, 44_100]);
        let ranges = [SamplingFrequencySubrange {
            min: 40_000,
            max: 100_000,
            res: 1000,
        }];
        let mut rates = candidate_rates_from_supported_ranges(&ranges, 72_400);
        rank_sample_rates(&mut rates, 72_400);
        assert_eq!(rates[0], 72_000);
        assert!(rates.contains(&73_000));
        assert!(
            rates.iter().position(|&r| r == 73_000).unwrap()
                > rates.iter().position(|&r| r == 48_000).unwrap()
        );
    }

    #[test]
    fn requested_rate_examples_and_continuous_ceiling_rank_correctly() {
        for (source, rates, expected) in [
            (192_000, vec![44_100, 48_000, 88_200, 96_000], 96_000),
            (176_400, vec![44_100, 48_000, 88_200, 96_000], 88_200),
            (44_100, vec![48_000], 48_000),
        ] {
            let mut rates = rates;
            rank_sample_rates(&mut rates, source);
            assert_eq!(rates[0], expected);
        }
        let ranges = [SamplingFrequencySubrange {
            min: 8_000,
            max: 96_000,
            res: 1,
        }];
        let mut rates = candidate_rates_from_supported_ranges(&ranges, 192_000);
        rank_sample_rates(&mut rates, 192_000);
        assert_eq!(rates[0], 96_000);
    }

    #[test]
    fn zero_resolution_is_only_a_single_fixed_rate() {
        let ranges = [
            SamplingFrequencySubrange {
                min: 44_100,
                max: 44_100,
                res: 0,
            },
            SamplingFrequencySubrange {
                min: 48_000,
                max: 96_000,
                res: 0,
            },
        ];
        assert_eq!(
            candidate_rates_from_supported_ranges(&ranges, 88_200),
            vec![44_100]
        );
    }

    #[test]
    fn stepped_range_includes_aligned_ceiling_and_highest_family_rate() {
        let ranges = [SamplingFrequencySubrange {
            min: 8_000,
            max: 95_777,
            res: 1000,
        }];
        let mut rates = candidate_rates_from_supported_ranges(&ranges, 192_000);
        rank_sample_rates(&mut rates, 192_000);
        assert_eq!(rates[0], 64_000); // highest exact divisor beats non-divisor 95 kHz
        assert!(rates.contains(&95_000));
        assert!(rates.contains(&88_000)); // highest in-range 8 kHz-family cadence
    }

    #[test]
    fn production_candidate_planner_filters_alternates_and_ranks_their_ranges() {
        use crate::capabilities::{
            AltFormat, AltSetting, EndpointUsage, Pacing, RateRange, SyncKind, UacVersion,
        };
        use crate::transport::types::{
            CapabilityModel, DsdTransportMode, PcmEncoding, PlaybackFormat,
        };
        let alt = AltSetting {
            interface_number: 1,
            alt_setting: 1,
            endpoint_address: 1,
            format: AltFormat::Pcm,
            channels: 2,
            subslot_bytes: 2,
            valid_bits: 16,
            rate_ranges: vec![RateRange {
                min_hz: 8_000,
                max_hz: 96_000,
                step_hz: 1,
            }],
            sample_rates: vec![44_100, 48_000, 96_000],
            sync_type: SyncKind::Adaptive,
            feedback_endpoint: None,
            max_packet_bytes: 1024,
            service_interval_us: 125,
            uac_version: UacVersion::V2,
            endpoint_interval: 1,
            usage: EndpointUsage::Data,
            refresh: 0,
            synch_address: 0,
            pacing: Some(Pacing::Adaptive),
        };
        let mut wrong_channels = alt.clone();
        wrong_channels.channels = 1;
        wrong_channels.sample_rates = vec![192_000];
        wrong_channels.rate_ranges.clear();
        let model = CapabilityModel {
            alt_settings: vec![alt, wrong_channels],
            ..Default::default()
        };
        let format = PlaybackFormat {
            pcm_encoding: PcmEncoding::Signed,
            sample_rate: 192_000,
            bit_depth: 16,
            channels: 2,
            is_dop: false,
            dsd_transport: DsdTransportMode::None,
            dsd_bit_rate: 0,
        };
        let mut candidates = rates_for_format(&model, format);
        rank_sample_rates(&mut candidates, format.sample_rate);
        assert_eq!(candidates[0], 96_000);
        assert!(!candidates.contains(&192_000));
    }

    // ALSA never offers a rate its parsed format table lacks (pcm.c:844-862);
    // the model excludes only on explicit rate evidence.
    #[test]
    fn cached_model_excludes_only_with_explicit_rate_evidence() {
        use crate::capabilities::AltFormat;
        use crate::transport::types::{
            CapabilityModel, DsdTransportMode, PcmEncoding, PlaybackFormat,
        };
        use crate::UacVersion;
        let pcm = |sample_rate| PlaybackFormat {
            pcm_encoding: PcmEncoding::Signed,
            sample_rate,
            bit_depth: 16,
            channels: 2,
            is_dop: false,
            dsd_transport: DsdTransportMode::None,
            dsd_bit_rate: 0,
        };
        let model = |alts: Vec<_>| CapabilityModel {
            alt_settings: alts,
            ..Default::default()
        };
        // Full UAC3 clock RANGE {48 kHz} (format.c parse_audio_format_rates_v2v3)
        // and BADD's fixed 48 kHz (stream.c:1076-1077).
        let uac3 = model(vec![test_model_alt(UacVersion::V3, &[(48_000, 48_000, 0)])]);
        assert!(model_excludes(&uac3, pcm(44_100)));
        assert!(!model_excludes(&uac3, pcm(48_000)));
        // Zero-resolution triplets contribute their minimum (format.c:448-478).
        let zero = model(vec![test_model_alt(UacVersion::V2, &[(44_100, 96_000, 0)])]);
        assert!(model_excludes(&zero, pcm(96_000)));
        assert!(!model_excludes(&zero, pcm(44_100)));
        let stepped = model(vec![test_model_alt(
            UacVersion::V2,
            &[(8_000, 96_000, 8_000)],
        )]);
        assert!(model_excludes(&stepped, pcm(44_100)));
        assert!(!model_excludes(&stepped, pcm(88_000)));
        // Any matching alternate that admits the rate keeps it.
        let two = model(vec![
            test_model_alt(UacVersion::V2, &[(48_000, 48_000, 0)]),
            test_model_alt(UacVersion::V3, &[(44_100, 44_100, 0)]),
        ]);
        assert!(!model_excludes(&two, pcm(44_100)));
        // Unknown evidence never excludes.
        let uac1 = model(vec![test_model_alt(UacVersion::V1, &[(48_000, 48_000, 0)])]);
        assert!(!model_excludes(&uac1, pcm(44_100)));
        let mut witnessed = uac1.clone();
        witnessed.complete_uac1_rate_alternates = vec![(1, 1, 1)];
        assert!(model_excludes(&witnessed, pcm(44_100)));
        let vendor = model(vec![test_model_alt(
            UacVersion::Unknown,
            &[(48_000, 48_000, 0)],
        )]);
        assert!(!model_excludes(&vendor, pcm(44_100)));
        let empty = model(vec![test_model_alt(UacVersion::V3, &[])]);
        assert!(!model_excludes(&empty, pcm(44_100)));
        let malformed = model(vec![test_model_alt(UacVersion::V2, &[(96_000, 48_000, 1)])]);
        assert!(!model_excludes(&malformed, pcm(44_100)));
        let mut opaque = uac3.clone();
        let mut other = test_model_alt(UacVersion::V3, &[(48_000, 48_000, 0)]);
        other.format = AltFormat::Other;
        other.alt_setting = 2;
        opaque.alt_settings.push(other);
        assert!(!model_excludes(&opaque, pcm(44_100)));
        // A missing shape excludes only in a complete descriptor snapshot.
        let mono = PlaybackFormat {
            channels: 1,
            ..pcm(48_000)
        };
        assert!(!model_excludes(&uac3, mono));
        let mut complete = uac3.clone();
        complete.exclusion_snapshot_complete = true;
        assert!(model_excludes(&complete, mono));
        // DoP and native DSD are not PCM candidates of this model.
        let dop = PlaybackFormat {
            is_dop: true,
            dsd_transport: DsdTransportMode::DoP,
            bit_depth: 24,
            ..pcm(176_400)
        };
        assert!(!model_excludes(&complete, dop));
    }

    // DESC2-1: a signed-PCM alternate matches the depth it carries
    // (capabilities::pcm_request_depth; format.c:104-130 sizes the format from
    // bSubslotSize alone; Frmts20 §2.3.1.3), as alternate_carries_depth does.
    // PCM8 and float keep the exact resolution.
    #[test]
    fn cached_model_matches_a_signed_alternate_by_the_depth_it_carries() {
        use crate::capabilities::AltFormat;
        use crate::transport::types::{
            CapabilityModel, DsdTransportMode, PcmEncoding, PlaybackFormat,
        };
        use crate::UacVersion;
        let format = |pcm_encoding, bit_depth, sample_rate| PlaybackFormat {
            pcm_encoding,
            sample_rate,
            bit_depth,
            channels: 2,
            is_dop: false,
            dsd_transport: DsdTransportMode::None,
            dsd_bit_rate: 0,
        };
        let alt = |format, subslot_bytes, valid_bits| {
            let mut alt = test_model_alt(UacVersion::V2, &[(48_000, 48_000, 0)]);
            alt.format = format;
            alt.subslot_bytes = subslot_bytes;
            alt.valid_bits = valid_bits;
            alt
        };
        let model = |alts| CapabilityModel {
            alt_settings: alts,
            exclusion_snapshot_complete: true,
            ..Default::default()
        };
        for (subslot, bits, carried) in [(3, 20, 24), (4, 20, 24), (4, 28, 32), (2, 12, 16)] {
            let only = model(vec![alt(AltFormat::Pcm, subslot, bits)]);
            let request = format(PcmEncoding::Signed, carried, 48_000);
            assert!(!model_excludes(&only, request), "{subslot}/{bits}");
            let other_rate = PlaybackFormat {
                sample_rate: 44_100,
                ..request
            };
            assert!(model_excludes(&only, other_rate));
            for other in [16, 24, 32].into_iter().filter(|depth| *depth != carried) {
                let other = format(PcmEncoding::Signed, other, 48_000);
                assert!(model_excludes(&only, other), "{subslot}/{bits} {other:?}");
            }
            // NearestSupported lists the alternate's rates for the carried depth.
            let mut rates = rates_for_format(&only, other_rate);
            rank_sample_rates(&mut rates, other_rate.sample_rate);
            assert_eq!(rates, vec![48_000]);
        }
        // PCM8 and float match their one resolution exactly.
        let float = model(vec![alt(AltFormat::PcmFloat32, 4, 32)]);
        assert!(!model_excludes(
            &float,
            format(PcmEncoding::Float32, 32, 48_000)
        ));
        assert!(model_excludes(
            &float,
            format(PcmEncoding::Float32, 24, 48_000)
        ));
        assert!(rates_for_format(&float, format(PcmEncoding::Float32, 24, 48_000)).is_empty());
        let mut u8_alt = alt(AltFormat::PcmU8, 1, 8);
        let u8_request = format(PcmEncoding::Unsigned8, 8, 48_000);
        assert!(!model_excludes(&model(vec![u8_alt.clone()]), u8_request));
        u8_alt.valid_bits = 7;
        assert!(model_excludes(&model(vec![u8_alt]), u8_request));
    }

    #[test]
    fn attempted_set_never_reports_a_stale_or_synthetic_rate() {
        assert_eq!(negotiation_reported_rate(true, Some(48_000), None), None);
        assert_eq!(negotiation_reported_rate(true, Some(48_000), Some(0)), None);
        assert_eq!(
            negotiation_reported_rate(true, Some(48_000), Some(44_100)),
            Some(44_100)
        );
        assert_eq!(
            negotiation_reported_rate(false, Some(48_000), None),
            Some(48_000)
        );
        assert_eq!(negotiation_reported_rate(false, None, None), None);
        assert!(!adaptive_rate_verified(
            true,
            Some(48_000),
            None,
            false,
            48_000
        ));
        assert!(!adaptive_rate_verified(
            true,
            Some(48_000),
            Some(48_000),
            false,
            48_000
        ));
        assert!(adaptive_rate_verified(
            true,
            Some(48_000),
            Some(44_100),
            true,
            44_100
        ));
        assert!(adaptive_rate_verified(
            false,
            Some(48_000),
            None,
            false,
            48_000
        ));
    }
}

#[cfg(test)]
mod raw_data_shape_tests {
    use super::{alt_shape_evidence, shape_absent, AltShapeEvidence};
    use crate::transport::types::{DsdTransportMode, PcmEncoding, PlaybackFormat};

    // Topping D10 Balanced (152a:8750) interface 1 class-specific bytes, as
    // captured by the macOS validator: alt 1 is 32-bit PCM, alt 2 24-bit PCM
    // and alt 3 the RAW_DATA (bmFormats 0x80000000) native DSD alternate.
    const D10_ALT1: [u8; 22] = [
        0x10, 0x24, 1, 2, 0, 1, 1, 0, 0, 0, 2, 0, 0, 0, 0, 0x0b, 6, 0x24, 2, 1, 4, 32,
    ];
    const D10_ALT2: [u8; 22] = [
        0x10, 0x24, 1, 2, 0, 1, 1, 0, 0, 0, 2, 0, 0, 0, 0, 0x0b, 6, 0x24, 2, 1, 4, 24,
    ];
    const D10_ALT3: [u8; 22] = [
        0x10, 0x24, 1, 2, 0, 1, 0, 0, 0, 0x80, 2, 0, 0, 0, 0, 0x0b, 6, 0x24, 2, 1, 4, 32,
    ];

    fn pcm(sample_rate: u32, bit_depth: u8) -> PlaybackFormat {
        PlaybackFormat {
            pcm_encoding: PcmEncoding::Signed,
            sample_rate,
            bit_depth,
            channels: 2,
            is_dop: false,
            dsd_transport: DsdTransportMode::None,
            dsd_bit_rate: 0,
        }
    }

    fn d10() -> [(&'static (), u8, u8, u8, &'static [u8]); 3] {
        [
            (&(), 1, 2, 0x20, &D10_ALT1),
            (&(), 1, 2, 0x20, &D10_ALT2),
            (&(), 1, 2, 0x20, &D10_ALT3),
        ]
    }

    #[test]
    fn raw_data_only_alternate_is_absent_for_pcm() {
        let request = pcm(44_100, 16);
        assert_eq!(
            alt_shape_evidence(1, 2, 0x20, &D10_ALT3, request),
            AltShapeEvidence::Absent
        );
        // No alternate carries 16-bit stereo, so the refusal is certified
        // clean and the ranked fallback may continue.
        assert!(shape_absent(d10(), request, |_, _, _| true));
        // 32-bit stereo is carried by alt 1, whose rate only a live read can
        // rule out; alt 3 never stands in for it.
        assert!(matches!(
            alt_shape_evidence(1, 2, 0x20, &D10_ALT1, pcm(44_100, 32)),
            AltShapeEvidence::Uac2Rate { .. }
        ));
        assert!(!shape_absent(d10(), pcm(44_100, 32), |_, _, _| false));
    }

    #[test]
    fn pcm_mixed_with_raw_data_stays_uncertified() {
        let mut mixed = D10_ALT3;
        mixed[6] = 1;
        assert_eq!(
            alt_shape_evidence(1, 2, 0x20, &mixed, pcm(44_100, 16)),
            AltShapeEvidence::Uncertified
        );
    }
}
