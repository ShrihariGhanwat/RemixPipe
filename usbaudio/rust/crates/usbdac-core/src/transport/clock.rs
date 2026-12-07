use super::*;
use crate::clock_resolution::{ClockHopKind, RateRatio};

/// Audio 2.0 5.2.5.3: GET_CUR numerator/denominator are positive u16.
/// No multiplier SET exists: the standard declares both controls read-only.
fn read_uac2_multiplier(
    handle: &DeviceHandle<Context>,
    control: u8,
    entity: u8,
) -> Result<(u16, u16), String> {
    read_multiplier_factors(|selector, bytes| {
        itf_timed_read_control(
            handle,
            USB_DIR_IN | USB_TYPE_CLASS | USB_RECIP_INTERFACE,
            UAC2_REQUEST_GET_CUR,
            u16::from(selector) << 8,
            (u16::from(entity) << 8) | u16::from(control),
            bytes,
            Duration::from_millis(500),
        )
        .map_err(|e| format!("multiplier {entity} GET_CUR {selector}: {e}"))
    })
}
fn read_multiplier_factors(
    mut read: impl FnMut(u8, &mut [u8]) -> Result<usize, String>,
) -> Result<(u16, u16), String> {
    let mut factors = [0u16; 2];
    for (index, factor) in factors.iter_mut().enumerate() {
        let mut bytes = [0; 2];
        let n = read(index as u8 + 1, &mut bytes)?;
        if n != 2 {
            return Err(format!("multiplier control returned {n} bytes, expected 2"));
        }
        *factor = u16::from_le_bytes(bytes);
        if *factor == 0 {
            return Err("multiplier factor is zero".into());
        }
    }
    Ok((factors[0], factors[1]))
}
pub(super) fn prove_uac2_clock_choice(
    handle: &DeviceHandle<Context>,
    graph: &ClockGraph,
    choice: &ClockChoice,
) -> Result<ClockChoice, String> {
    if has_multiplier(Some(choice)) && !graph.multiplier_choice_source_exact(choice) {
        return Err("multiplier path has no exact readable source".into());
    }
    let mut proven = choice.clone();
    for hop in &mut proven.path {
        if is_multiplier_hop(hop.kind) {
            if !graph.multiplier_readable(hop.id) && graph.multiplier_pass_through(hop.id) {
                // CLK-7: no factor controls (UAC2 §4.7.2.3, uac2_audio20.txt:2622-2626),
                // so no ratio to read. Linux passes the rate through
                // (references/linux/sound/usb/clock.c:434-439); the rate is
                // programmed 1:1 on the source and never verified.
                hop.kind = ClockHopKind::PassThroughMultiplier;
                continue;
            }
            if !graph.multiplier_readable(hop.id) {
                return Err(format!(
                    "multiplier {} has no exact read-only controls",
                    hop.id
                ));
            }
            let (numerator, denominator) =
                read_uac2_multiplier(handle, choice.control_interface, hop.id)?;
            if let ClockHopKind::RateMultiplier {
                numerator: n,
                denominator: d,
            } = hop.kind
            {
                if (n, d) != (numerator, denominator) {
                    return Err("multiplier raw factors drifted".into());
                }
            }
            hop.kind = ClockHopKind::RateMultiplier {
                numerator,
                denominator,
            };
        }
    }
    uac2_clock_ratio(Some(&proven))?;
    Ok(proven)
}
pub(super) fn uac2_clock_ratio(choice: Option<&ClockChoice>) -> Result<RateRatio, String> {
    let mut factors = Vec::new();
    if let Some(choice) = choice {
        for hop in &choice.path {
            match hop.kind {
                ClockHopKind::Multiplier => return Err("unproved clock multiplier cadence".into()),
                ClockHopKind::RateMultiplier {
                    numerator,
                    denominator,
                } => factors.push((numerator, denominator)),
                // CLK-7: a pass-through is taken as 1:1, as Linux takes it
                // (clock.c:434-439), only to program the source; a choice
                // with one is never rate-verified (`has_pass_through_multiplier`).
                _ => {}
            }
        }
    }
    RateRatio::from_factors(&factors)
}

/// The choice's path passes through a Clock Multiplier whose ratio cannot be
/// read (CLK-7, `ClockHopKind::PassThroughMultiplier`): its rate is
/// programmed as if 1:1 and is never verified, whatever the read-back says.
pub(super) fn has_pass_through_multiplier(choice: Option<&ClockChoice>) -> bool {
    choice.is_some_and(|c| {
        c.path
            .iter()
            .any(|h| matches!(h.kind, ClockHopKind::PassThroughMultiplier))
    })
}
pub(super) fn verify_uac2_clock_factors(
    handle: &DeviceHandle<Context>,
    choice: &ClockChoice,
) -> Result<(), String> {
    uac2_clock_ratio(Some(choice))?;
    for hop in &choice.path {
        if let ClockHopKind::RateMultiplier {
            numerator,
            denominator,
        } = hop.kind
        {
            if read_uac2_multiplier(handle, choice.control_interface, hop.id)?
                != (numerator, denominator)
            {
                return Err(format!("multiplier {} raw factors drifted", hop.id));
            }
        }
    }
    Ok(())
}
fn verify_active_uac2_choice(
    handle: &DeviceHandle<Context>,
    clock: AudioControlClock,
    choice: &ClockChoice,
) -> Result<(), String> {
    if choice.control_interface != clock.interface_number || choice.source_id != clock.clock_id {
        return Err("clock choice source/interface changed".into());
    }
    verify_uac2_clock_factors(handle, choice)?;
    for hop in &choice.path {
        if let ClockHopKind::Selector {
            selected_pin,
            pin_count,
        } = hop.kind
        {
            if pin_count > 1
                && get_clock_selector_pin(handle, choice.control_interface, hop.id)? != selected_pin
            {
                return Err(format!(
                    "clock selector {} drifted from selected route",
                    hop.id
                ));
            }
        }
    }
    Ok(())
}
/// A Clock Multiplier hop, whether or not its ratio was read back.
fn is_multiplier_hop(kind: ClockHopKind) -> bool {
    matches!(
        kind,
        ClockHopKind::Multiplier
            | ClockHopKind::RateMultiplier { .. }
            | ClockHopKind::PassThroughMultiplier
    )
}
/// The choice's path passes through at least one Clock Multiplier.
pub(super) fn has_multiplier(choice: Option<&ClockChoice>) -> bool {
    choice.is_some_and(|c| c.path.iter().any(|h| is_multiplier_hop(h.kind)))
}
fn project_wire_ranges(
    ratio: RateRatio,
    ranges: Vec<SamplingFrequencySubrange>,
) -> Vec<SamplingFrequencySubrange> {
    ranges
        .into_iter()
        .filter_map(|r| {
            ratio
                .project_range(r.min, r.max, r.res)
                .map(|(min, max, res)| SamplingFrequencySubrange { min, max, res })
        })
        .collect()
}
pub(super) fn get_wire_frequency(
    handle: &DeviceHandle<Context>,
    clock: AudioControlClock,
    choice: Option<&ClockChoice>,
) -> Result<u32, String> {
    if !has_multiplier(choice) {
        return get_sampling_frequency(handle, clock.interface_number, clock.clock_id);
    }
    let ratio = uac2_clock_ratio(choice)?;
    if let Some(c) = choice {
        verify_active_uac2_choice(handle, clock, c)?;
    }
    let source = get_sampling_frequency(handle, clock.interface_number, clock.clock_id)?;
    if let Some(c) = choice {
        verify_active_uac2_choice(handle, clock, c)?;
    }
    ratio
        .wire_rate(source)
        .ok_or_else(|| "source rate does not map to exact positive wire Hz".into())
}
pub(super) fn get_wire_frequency_ranges(
    handle: &DeviceHandle<Context>,
    clock: AudioControlClock,
    choice: Option<&ClockChoice>,
) -> Result<Vec<SamplingFrequencySubrange>, String> {
    if !has_multiplier(choice) {
        return get_uac2_sampling_frequency_ranges(handle, clock.interface_number, clock.clock_id);
    }
    let ratio = uac2_clock_ratio(choice)?;
    if let Some(c) = choice {
        verify_active_uac2_choice(handle, clock, c)?;
    }
    let ranges =
        get_uac2_sampling_frequency_ranges(handle, clock.interface_number, clock.clock_id)?;
    if let Some(c) = choice {
        verify_active_uac2_choice(handle, clock, c)?;
    }
    Ok(project_wire_ranges(ratio, ranges))
}
pub(super) fn apply_wire_frequency(
    handle: &DeviceHandle<Context>,
    clock: AudioControlClock,
    choice: Option<&ClockChoice>,
    wire_rate: u32,
    settle_delay_ms: u64,
) -> ClockApplyOutcome {
    if !has_multiplier(choice) {
        return apply_sampling_frequency(
            handle,
            clock.interface_number,
            clock.clock_id,
            wire_rate,
            settle_delay_ms,
            terminal_links_source_directly(choice),
        );
    }
    if has_pass_through_multiplier(choice) {
        // CLK-7: the source is programmed at the stream rate, as Linux
        // passes the rate through every multiplier (clock.c:434-439), with
        // the usual read-back and Clock Validity checks. With an unknown ratio
        // no read-back proves the wire rate, so the outcome is never verified;
        // the open's gate (`stream_open::rate_gate`, `pass_through`) decides.
        let outcome = (|| {
            let c = choice.ok_or("missing multiplier clock choice")?;
            if c.source_id != clock.clock_id || c.control_interface != clock.interface_number {
                return Err("multiplier source changed".to_string());
            }
            verify_active_uac2_choice(handle, clock, c)?;
            Ok(apply_sampling_frequency(
                handle,
                clock.interface_number,
                clock.clock_id,
                wire_rate,
                settle_delay_ms,
                false,
            ))
        })();
        return match outcome {
            Ok(outcome) => withhold_pass_through_verification(outcome),
            Err(message) => ClockApplyOutcome {
                clock_ok: false,
                rate_verified: false,
                reported_sample_rate: None,
                known_mismatch: false,
                set_cur_succeeded: false,
                write_attempted: false,
                uncertain_write_seen: false,
                clock_invalid: false,
                validity_unestablished: false,
                message: Some(message),
            },
        };
    }
    let result = (|| {
        let c = choice.ok_or("missing multiplier clock choice")?;
        if c.source_id != clock.clock_id || c.control_interface != clock.interface_number {
            return Err("multiplier source changed".into());
        }
        let rate = get_wire_frequency(handle, clock, choice)?;
        if rate != wire_rate {
            return Err(format!(
                "multiplier wire rate {rate} differs from requested {wire_rate}"
            ));
        }
        let controls = uac2_source_controls(handle, clock.interface_number, clock.clock_id)
            .ok_or("missing exact source controls")?;
        crate::clock_resolution::clock_validity(controls, || {
            get_clock_validity(handle, clock.interface_number, clock.clock_id)
        })?;
        verify_active_uac2_choice(handle, clock, c)?;
        Ok(rate)
    })();
    let (clock_ok, reported_sample_rate, message) = match result {
        Ok(rate) => (true, Some(rate), None),
        Err(e) => (false, None, Some(e)),
    };
    withhold_swap_rates_verification(ClockApplyOutcome {
        clock_ok,
        rate_verified: clock_ok,
        reported_sample_rate,
        known_mismatch: !clock_ok,
        set_cur_succeeded: false,
        write_attempted: false,
        uncertain_write_seen: false,
        clock_invalid: false,
        validity_unestablished: false,
        message,
    })
}

/// CLK-7: a source behind a pass-through multiplier read back at the
/// programmed rate says nothing exact about the wire rate (the ratio is
/// unknown), so the outcome is never verified. A positive different source
/// rate stays a known mismatch, and a failed SET or invalid clock stays a
/// refusal (`programmed_clock_refusal`).
pub(super) fn withhold_pass_through_verification(outcome: ClockApplyOutcome) -> ClockApplyOutcome {
    if !outcome.rate_verified {
        return outcome;
    }
    ClockApplyOutcome {
        rate_verified: false,
        message: Some(format!(
            "clock multiplier without ratio controls: source read-back {:?} does not prove the wire rate; clock unverified",
            outcome.reported_sample_rate
        )),
        ..outcome
    }
}

/// On a SWAP_RATES device no read-back is rate proof (Linux only logs a
/// mismatch, references/linux/sound/usb/clock.c:672-677), so a path that
/// would verify without the swapped SET (read-only clock, FIXED_RATE proof,
/// multiplier) reports an unproven clock instead; without a successful SET
/// that is a refusal (`programmed_clock_refusal`).
pub(super) fn withhold_swap_rates_verification(outcome: ClockApplyOutcome) -> ClockApplyOutcome {
    if !outcome.rate_verified || !swap_base_rates() {
        return outcome;
    }
    ClockApplyOutcome {
        clock_ok: false,
        rate_verified: false,
        reported_sample_rate: None,
        known_mismatch: false,
        message: Some(format!(
            "SWAP_RATES device: read-back {:?} is not rate proof; clock unverified",
            outcome.reported_sample_rate
        )),
        ..outcome
    }
}

/// A programmed-clock result no rate fallback may soften: the clock was
/// neither written nor proven, it reports itself invalid at the rate, or its
/// validity could not be established once the rate read back.
pub(super) fn programmed_clock_refusal(
    outcome: &ClockApplyOutcome,
    requested_hz: u32,
) -> Option<Error> {
    // An invalid clock must not reach the adaptive / FixedClock fallback,
    // which would report the readback as verified: ALSA returns -ENXIO
    // (references/linux/sound/usb/clock.c:692-694); UAC2 §5.2.5.1.2
    // (uac2_audio20.txt:5328-5329) defines FALSE as "clock invalid".
    // CLK2-2: nor may a clock whose advertised validity read fails, which
    // Linux also refuses with -ENXIO (clock.c:279-287 then 692-694; UAC2
    // §5.2.5.1.2, uac2_audio20.txt:5327-5332, allows only TRUE or FALSE).
    (!outcome.set_cur_succeeded && !outcome.clock_ok
        || outcome.clock_invalid
        || outcome.validity_unestablished)
        .then(|| Error::ClockUnverified {
            requested_hz,
            reported_hz: outcome.reported_sample_rate.filter(|rate| *rate > 0),
        })
}

/// Resolve and prove the stream's current AudioControl clock and cadence.
pub(super) fn find_audio_control_clock_choice(
    device: &Device<Context>,
    handle: &DeviceHandle<Context>,
    terminal_link: Option<u8>,
) -> Result<Option<(AudioControlClock, ClockChoice)>, String> {
    let Ok(config_descriptor) = device.active_config_descriptor() else {
        return Ok(None);
    };

    for interface in config_descriptor.interfaces() {
        for descriptor in interface.descriptors() {
            if descriptor.class_code() != USB_CLASS_AUDIO
                || descriptor.sub_class_code() != USB_SUBCLASS_AUDIOCONTROL
            {
                continue;
            }

            let ac_iface = descriptor.interface_number();
            let extra = descriptor.extra();
            dev_eprintln!(
                "[USB] AudioControl interface {} alt {} extra bytes: {} bytes",
                ac_iface,
                descriptor.setting_number(),
                extra.len(),
            );

            let raw_descriptors;
            let class_descriptors: &[u8] = if extra.is_empty() {
                dev_eprintln!(
                    "[USB] AudioControl interface {} has empty extra bytes; \
                     attempting raw GET_DESCRIPTOR fallback",
                    ac_iface,
                );
                match read_audio_control_descriptors_from_raw_config(
                    handle,
                    &config_descriptor,
                    ac_iface,
                ) {
                    Some(bytes) => {
                        raw_descriptors = bytes;
                        &raw_descriptors
                    }
                    None => continue,
                }
            } else {
                extra
            };

            let graph = ClockGraph::parse(class_descriptors);
            if !graph.has_clock_entities() {
                dev_eprintln!(
                    "[USB] AudioControl interface {} describes no clock entities",
                    ac_iface
                );
                continue;
            }

            match graph.select_clock(ac_iface, terminal_link, |selector| {
                get_clock_selector_pin(handle, ac_iface, selector)
            }) {
                Ok(selection) => {
                    match &selection.unresolved {
                        None => log_info!(
                            "[USB] Clock resolved via topology: bTerminalLink={:?} -> clock path {:?} -> \
                             Clock Source id={} on AC interface {}{}",
                            terminal_link,
                            selection
                                .choice
                                .path
                                .iter()
                                .skip(1)
                                .map(|hop| hop.id)
                                .collect::<Vec<_>>(),
                            selection.choice.source_id,
                            ac_iface,
                            if selection.assumed_source {
                                " (no descriptor for that ID; assumed to be the source)"
                            } else {
                                ""
                            },
                        ),
                        // The first Clock Source in descriptor order is the last resort.
                        Some(reason) => log_warn!(
                            "[USB] Could not resolve the clock for bTerminalLink={:?} on AC interface {}: \
                             {}. Using the first Clock Source id={}; on a DAC with more than one clock \
                             the sample rate may be set on the wrong one.",
                            terminal_link,
                            ac_iface,
                            reason,
                            selection.choice.source_id,
                        ),
                    }
                    let proven = match prove_uac2_clock_choice(handle, &graph, &selection.choice) {
                        Ok(choice) => choice,
                        Err(error) => {
                            return Err(format!("Clock multiplier proof failed: {error}"))
                        }
                    };
                    let clock = AudioControlClock {
                        interface_number: ac_iface,
                        clock_id: selection.choice.source_id,
                    };
                    return Ok(Some((clock, proven)));
                }
                Err(reason) => {
                    if terminal_link.is_some_and(|id| graph.terminal_may_use_multiplier(id)) {
                        return Err(reason);
                    }
                    log_warn!("[USB] Could not resolve clock on AC interface {ac_iface}: {reason}");
                }
            }
        }
    }

    dev_eprintln!("[USB] No AudioControl clock source entity found in any interface descriptor");
    Ok(None)
}

/// CX_CLOCK_SELECTOR_CONTROL GET_CUR: the 1-based input pin a Clock Selector
/// currently has selected. wIndex is the selector's entity ID over the
/// AudioControl interface number.
pub(super) fn get_clock_selector_pin(
    handle: &DeviceHandle<Context>,
    interface_number: u8,
    selector_id: u8,
) -> Result<u8, String> {
    let request_type = USB_DIR_IN | USB_TYPE_CLASS | USB_RECIP_INTERFACE;
    let index = (interface_number as u16) | ((selector_id as u16) << 8);
    let mut data = [0u8; 1];
    let transferred = itf_timed_read_control(
        handle,
        request_type,
        UAC2_REQUEST_GET_CUR,
        UAC2_CLOCK_SELECTOR_CONTROL,
        index,
        &mut data,
        Duration::from_millis(500),
    )
    .map_err(|error| format!("Clock Selector GET_CUR failed: {}", error))?;
    if transferred != 1 {
        return Err(format!(
            "Clock Selector returned {} bytes, expected 1",
            transferred
        ));
    }
    Ok(data[0])
}

/// Read the configuration descriptor with a raw GET_DESCRIPTOR and extract one
/// AudioControl interface's class-specific descriptors. For platforms that give
/// no `extra` bytes for the interface.
pub(super) fn read_audio_control_descriptors_from_raw_config(
    handle: &DeviceHandle<Context>,
    config_descriptor: &ConfigDescriptor,
    ac_interface_number: u8,
) -> Option<Vec<u8>> {
    let raw = read_active_configuration_bytes(handle, config_descriptor)?;
    let descriptors = audio_control_descriptors_from_config(&raw, ac_interface_number);
    if descriptors.is_empty() {
        log::error!(
            "[USB] Raw config descriptor fallback found no class-specific descriptors for interface {}",
            ac_interface_number,
        );
        return None;
    }
    Some(descriptors)
}

/// The partner rate in the other base-rate family, Linux `swap_base_rate`
/// (references/linux/sound/usb/clock.c:551-571).
pub(super) fn swap_base_rate(rate: u32) -> u32 {
    match rate {
        44_100 => 48_000,
        48_000 => 44_100,
        88_200 => 96_000,
        96_000 => 88_200,
        176_400 => 192_000,
        192_000 => 176_400,
        other => other,
    }
}

/// The SAM_FREQ SET_CUR value for a rate on this device. QUIRK_FLAG_SWAP_RATES
/// (usbaudio.h:261-264: "Send the partner rate in SET_CUR so that the device
/// runs at the requested rate"; clock.c:612-613) swaps the value sent. GET_CUR
/// is read raw, as Linux reads it; on such a device it is never rate proof
/// (see `apply_sampling_frequency_with`).
pub(super) fn sam_freq_control_rate(rate: u32, swap: bool) -> u32 {
    if swap {
        swap_base_rate(rate)
    } else {
        rate
    }
}

/// Exact fd identity under `QuirkPolicy::SourceBacked` only.
pub(super) fn swap_base_rates() -> bool {
    settings().source_has(crate::Quirk::SwapBaseRate)
}

/// What a SAM_FREQ SET_CUR carries: a rate the host asks the clock to run at
/// (`Requested`, swapped on a SWAP_RATES device, clock.c:612-613), or a value
/// GET_CUR read back raw (`Raw`, clock.c get_sample_rate_v2v3), such as an
/// original being restored, which goes back exactly as it was read so the
/// device returns to the state it was in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SamFreqValue {
    Requested(u32),
    Raw(u32),
}

impl SamFreqValue {
    pub(super) fn wire(self, swap: bool) -> u32 {
        match self {
            Self::Requested(rate) => sam_freq_control_rate(rate, swap),
            Self::Raw(value) => value,
        }
    }
}

/// A clock source's SAM_FREQ control on a SWAP_RATES device, at the wire.
pub(super) trait SwapSourceIo {
    /// GET_CUR, raw.
    fn read_raw(&mut self) -> Result<u32, String>;
    /// SET_CUR of exactly this value.
    fn write_wire(&mut self, value: u32) -> Result<(), String>;
}

/// Programs `rate` on a SWAP_RATES clock source: exactly one SET_CUR, of the
/// partner rate (QUIRK_FLAG_SWAP_RATES, references/linux/sound/usb/clock.c:612-613,
/// `swap_base_rate` at 551-571), never skipped because a raw GET_CUR already
/// reads the request. That deviates from Linux, which skips the SET when the
/// raw GET_CUR equals the request unless QUIRK_FLAG_ALWAYS_SET_RATE is set
/// (clock.c:654-660), and the NAI-24 row carries only SWAP_RATES
/// (references/linux/sound/usb/quirks.c:2863-2864). We deviate because the
/// device applies a SET value to the other base-rate family (usbaudio.h
/// QUIRK_FLAG_SWAP_RATES), so a raw GET_CUR equal to the request, where it
/// echoes the last value set, means the clock runs at the partner rate, the
/// wrong family, and skipping would leave it there; and nothing else proves
/// the current rate. The raw read-back after the SET is logged and decides nothing:
/// Linux compares it with the request and only logs a mismatch
/// (clock.c:672-677). A failed SET is an error (the caller refuses).
pub(super) fn program_swap_source(io: &mut impl SwapSourceIo, rate: u32) -> Result<(), String> {
    let wire = SamFreqValue::Requested(rate).wire(true);
    io.write_wire(wire)?;
    let raw = io.read_raw();
    log_info!(
        "[USB] SWAP_RATES: capture clock sent {wire} Hz for {rate} Hz; raw read-back {raw:?} is not rate proof"
    );
    Ok(())
}

/// Writes a SWAP_RATES clock source's original back raw, exactly as GET_CUR
/// read it (`SamFreqValue::Raw`), even when the raw read-back already equals
/// it: after a swapped SET no read-back says what the clock runs at. The
/// read-back after the write is logged only (clock.c:672-677).
pub(super) fn restore_swap_source(io: &mut impl SwapSourceIo, original: u32) -> Result<(), String> {
    io.write_wire(SamFreqValue::Raw(original).wire(true))?;
    let raw = io.read_raw();
    log_info!(
        "[USB] SWAP_RATES: capture clock original {original} restored raw; read-back {raw:?} (not compared)"
    );
    Ok(())
}

/// One clock source's SAM_FREQ control over the device handle.
pub(super) struct UsbSwapSource<'a> {
    pub(super) handle: &'a DeviceHandle<Context>,
    pub(super) control: u8,
    pub(super) source: u8,
}

impl SwapSourceIo for UsbSwapSource<'_> {
    fn read_raw(&mut self) -> Result<u32, String> {
        get_sampling_frequency(self.handle, self.control, self.source)
    }
    /// `value` is already the wire value; it is sent unchanged.
    fn write_wire(&mut self, value: u32) -> Result<(), String> {
        set_sampling_frequency_raw(self.handle, self.control, self.source, value)?;
        thread::sleep(Duration::from_millis(settings().settle_delay_ms()));
        Ok(())
    }
}

/// A playback route transaction (`select_requested_clock_route`) programs a
/// source frequency only to prove the route by an exact raw read-back. On a
/// SWAP_RATES device that read-back is never rate proof (Linux only logs a
/// mismatch, references/linux/sound/usb/clock.c:672-677), so that SET could
/// prove nothing and is not sent: the playback open sends its own swapped SET
/// (`apply_sampling_frequency_with`) and is never reported verified. The
/// capture route transaction programs through the swapping writer instead
/// (`CaptureClockIo::swap`, `program_swap_source`).
pub(super) fn route_frequency_program_refusal(swap: bool, program: bool) -> Result<(), String> {
    if swap && program {
        return Err("SWAP_RATES device: a clock route transaction cannot prove a programmed frequency by read-back; not programmed".into());
    }
    Ok(())
}

pub(super) fn set_sampling_frequency(
    handle: &DeviceHandle<Context>,
    interface_number: u8,
    clock_id: u8,
    sample_rate: u32,
) -> Result<(), String> {
    write_sampling_frequency(
        handle,
        interface_number,
        clock_id,
        SamFreqValue::Requested(sample_rate),
    )
}

/// Writes a value GET_CUR read back raw (an original), never swapped.
pub(super) fn set_sampling_frequency_raw(
    handle: &DeviceHandle<Context>,
    interface_number: u8,
    clock_id: u8,
    raw: u32,
) -> Result<(), String> {
    write_sampling_frequency(handle, interface_number, clock_id, SamFreqValue::Raw(raw))
}

fn write_sampling_frequency(
    handle: &DeviceHandle<Context>,
    interface_number: u8,
    clock_id: u8,
    value: SamFreqValue,
) -> Result<(), String> {
    let request_type = USB_DIR_OUT | USB_TYPE_CLASS | USB_RECIP_INTERFACE;
    let sample_rate = match value {
        SamFreqValue::Requested(rate) | SamFreqValue::Raw(rate) => rate,
    };
    let index = (interface_number as u16) | ((clock_id as u16) << 8);
    let control_rate = value.wire(swap_base_rates());
    let value = UAC2_CLOCK_SOURCE_SAM_FREQ_CONTROL;
    if control_rate != sample_rate {
        log_info!(
            "[USB] SWAP_RATES: clock {} sends {} Hz for a requested {} Hz",
            clock_id,
            control_rate,
            sample_rate
        );
    }
    let data = control_rate.to_le_bytes();
    let transferred = itf_timed_write_control(
        handle,
        request_type,
        UAC2_REQUEST_SET_CUR,
        value,
        index,
        &data,
        Duration::from_secs(1),
    )
    .map_err(|error| format!("Failed to set sampling frequency: {}", error))?;
    if transferred != data.len() {
        return Err(format!(
            "Sampling-frequency SET_CUR transferred {transferred} bytes, expected {}",
            data.len()
        ));
    }
    Ok(())
}

/// Descriptor evidence is independent of whether a legacy SET_CUR is ACKed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Uac1PlaybackRateProfile {
    pub(super) sampling_control: Option<bool>,
    pub(super) fixed_at_request: bool,
    pub(super) host_paced_at_request: bool,
    /// The endpoint has an explicit EP_GENERAL record (the first CS_ENDPOINT
    /// descriptor Linux finds is at least 7 bytes and of subtype EP_GENERAL).
    /// Without one, "no rate control" is Linux's reading (no SET is sent),
    /// not evidence of the rate: such a stream is never verified without a
    /// read-back (CLK2-3, whole-Low-wave review Minor 2).
    pub(super) ep_general: bool,
}

pub(super) fn uac1_playback_rate_profile(
    claimed: &ClaimedHandle,
    candidate: &IsoStreamCandidate,
    rate: u32,
) -> Result<Uac1PlaybackRateProfile, String> {
    if !candidate.is_uac1
        || !claimed
            .claimed_interfaces
            .contains(&candidate.interface_number)
    {
        return Err("UAC1 playback rate interface is not claimed".into());
    }
    // Cached descriptors only: do not introduce control IO into evidence lookup.
    let config = claimed
        .handle
        .device()
        .active_config_descriptor()
        .map_err(|e| e.to_string())?;
    if config.number() != candidate.configuration_number {
        return Err("UAC1 playback configuration changed".into());
    }
    for interface in config.interfaces() {
        for alt in interface.descriptors() {
            if alt.interface_number() != candidate.interface_number
                || alt.setting_number() != candidate.alt_setting
            {
                continue;
            }
            // DESC-12: an unknown protocol byte is UAC1 (stream.c:1178-1184).
            if alt.class_code() != USB_CLASS_AUDIO
                || alt.sub_class_code() != 2
                || scan::alsa_as_protocol(alt.protocol_code()) != 0
            {
                return Err(
                    "UAC1 playback alternate no longer describes AudioStreaming 1.0".into(),
                );
            }
            let format = parse_android_streaming_interface_format(&alt);
            let matching_format = format.as_ref().filter(|format| {
                format.is_uac1
                    && format.format_tag == candidate.format_tag
                    && format.channels == candidate.channels
                    && format.subslot_size == candidate.subslot_size
                    && format.bit_resolution == candidate.bit_resolution
            });
            for ep in alt.endpoint_descriptors() {
                if ep.address() != candidate.endpoint_address {
                    continue;
                }
                if ep.direction() != Direction::Out
                    || ep.transfer_type() != TransferType::Isochronous
                    || !matches!(ep.usage_type(), UsageType::Data | UsageType::FeedbackData)
                    || ep.sync_type() != candidate.sync_type
                {
                    return Err(
                        "UAC1 playback endpoint is not the selected isochronous OUT endpoint"
                            .into(),
                    );
                }
                // A truncated frequency list must not turn a multi-rate alt into
                // apparently fixed-rate evidence. Use the original AS ranges,
                // never candidate.sample_rates (which selection may have filled).
                let source_backed =
                    settings().config.quirk_policy == crate::quirk::QuirkPolicy::SourceBacked;
                let descriptor = claimed
                    .handle
                    .device()
                    .device_descriptor()
                    .map_err(|error| error.to_string())?;
                let ranges = if uac1_complete_rate_descriptor(alt.extra()) {
                    matching_format
                        .map(|format| format.sample_rate_ranges.clone())
                        .unwrap_or_default()
                } else {
                    Vec::new()
                };
                // DESC2-5: the table the selector used, with Linux's v1
                // device corrections (format.c:234-248, 266-272).
                let ranges = match super::rate_filters::Uac1RateCorrection::for_alternate(
                    source_backed,
                    Some((descriptor.vendor_id(), descriptor.product_id())),
                    alt.setting_number(),
                    alt.endpoint_descriptors()
                        .next()
                        .map(|endpoint| endpoint.max_packet_size()),
                    alt.extra(),
                ) {
                    Some(correction) if !ranges.is_empty() => correction.correct(&ranges),
                    _ => ranges,
                };
                // Where Linux looks for the EP_GENERAL descriptor, in
                // descriptor order (`ep_general_places`, stream.c:595-607).
                let places = alternate_ep_general_places(&alt);
                let places = [&places[0][..], &places[1][..], &places[2][..]];
                let mut profile = uac1_rate_profile(&places, ep.sync_type(), &ranges, rate);
                if source_backed {
                    if let Some(corrected) = uac1_sampling_attribute_correction(
                        descriptor.vendor_id(),
                        descriptor.product_id(),
                    ) {
                        profile.sampling_control = Some(corrected);
                    }
                }
                return Ok(profile);
            }
            return Err("UAC1 playback endpoint disappeared".into());
        }
    }
    Err("UAC1 playback alternate disappeared".into())
}

// Factual attribute corrections, Linux v7.3 quirks.c:2117-2131. Apply only
// after exact fd identity and selected UAC1 OUT descriptor proof. These change
// standard Sampling Frequency Control admission, never a vendor command.
fn uac1_sampling_attribute_correction(vendor: u16, product: u16) -> Option<bool> {
    match (vendor, product) {
        (0x0a92, 0x0053) => Some(false),
        (0x041e, 0x3020) | (0x0763, 0x2003) => Some(true),
        _ => None,
    }
}

fn uac1_complete_rate_descriptor(extra: &[u8]) -> bool {
    let mut formats = 0;
    let mut generals = 0;
    let mut at = 0;
    while at < extra.len() {
        if extra.len() - at < 2 || extra[at] < 2 || usize::from(extra[at]) > extra.len() - at {
            return false;
        }
        let d = &extra[at..at + usize::from(extra[at])];
        if d.get(1) == Some(&USB_DT_CS_INTERFACE) && d.get(2) == Some(&UAC2_AS_GENERAL) {
            // At least 7 bytes, as Linux reads AS_GENERAL (`as->bLength <
            // sizeof(*as)`, references/linux/sound/usb/stream.c:744).
            if d.len() < 7 {
                return false;
            }
            generals += 1;
        }
        if d.get(1) == Some(&USB_DT_CS_INTERFACE) && d.get(2) == Some(&UAC2_FORMAT_TYPE) {
            if d.get(3) != Some(&UAC2_FORMAT_TYPE_I) || d.len() < 8 {
                return false;
            }
            if d[4] == 0
                || !(1..=4).contains(&d[5])
                || d[6] == 0
                || u16::from(d[6]) > u16::from(d[5]) * 8
            {
                return false;
            }
            let expected = if d[7] == 0 {
                14
            } else {
                8 + usize::from(d[7]) * 3
            };
            if d.len() != expected {
                return false;
            }
            formats += 1;
        }
        at += d.len();
    }
    formats == 1 && generals == 1
}

/// Where `parse_uac_endpoint_attributes` looks for an alternate's EP_GENERAL
/// descriptor, in its order (references/linux/sound/usb/stream.c:595-607):
/// after the alternate's `endpoint[0]`, after its `endpoint[1]` when it has
/// two ("Creamware Noah has this descriptor after the 2nd endpoint"), then
/// among the interface's own descriptors ("Some devices have it directly
/// *before* the standard endpoint"). `endpoints` are in descriptor order:
/// Linux does not ask which one is the data endpoint, so a sync endpoint
/// listed first is searched first. Shared by every EP_GENERAL reader (the
/// UAC1 rate control, Pitch Control, MaxPacketsOnly, the lock delay, and
/// capture discovery's raw descriptors).
pub(super) fn ep_general_places<T: Copy + Default>(endpoints: &[T], interface: T) -> [T; 3] {
    [
        endpoints.first().copied().unwrap_or_default(),
        endpoints.get(1).copied().unwrap_or_default(),
        interface,
    ]
}

/// [`ep_general_places`] of a cached alternate, as owned bytes.
pub(super) fn alternate_ep_general_places(alt: &rusb::InterfaceDescriptor<'_>) -> [Vec<u8>; 3] {
    let endpoints: Vec<_> = alt.endpoint_descriptors().collect();
    let extras: Vec<&[u8]> = endpoints
        .iter()
        .map(|endpoint| endpoint.extra().unwrap_or(&[]))
        .collect();
    ep_general_places(&extras, alt.extra()).map(<[u8]>::to_vec)
}

/// The first CS_ENDPOINT (0x25) descriptor of a well-formed descriptor run,
/// as `snd_usb_find_desc` finds it (references/linux/sound/usb/helper.c:31-49):
/// a bLength under 2 or past the end stops the search.
pub(super) fn first_cs_endpoint_descriptor(extra: &[u8]) -> Option<&[u8]> {
    let mut at = 0;
    while at < extra.len() {
        let length = usize::from(extra[at]);
        if length < 2 || length > extra.len() - at {
            return None;
        }
        let d = &extra[at..at + length];
        if d[1] == 0x25 {
            return Some(d);
        }
        at += length;
    }
    None
}

/// Sampling Frequency Control (EP_GENERAL bmAttributes D0, Audio 1.0
/// 4.6.1.2, uac1_audio10.txt:3151-3190; D1 is Pitch Control) of a UAC1
/// endpoint, as `parse_uac_endpoint_attributes` reads it
/// (references/linux/sound/usb/stream.c:595-610, 638-642). `places` are,
/// in order, the first endpoint's extra bytes, the second endpoint's, and
/// the interface's (`ep_general_places`, descriptor order). The first CS_ENDPOINT descriptor found decides; one
/// shorter than 7 bytes, of another subtype, or none at all means no rate
/// control, so Linux sends no rate SET (clock.c:479-480) and plays (CLK2-3).
fn uac1_sampling_control(places: &[&[u8]]) -> bool {
    uac1_ep_general(places).is_some_and(|d| d[3] & 1 != 0)
}

/// The EP_GENERAL record `parse_uac_endpoint_attributes` reads, if any: the
/// first CS_ENDPOINT descriptor of `places` when it is at least 7 bytes and
/// of subtype EP_GENERAL (references/linux/sound/usb/stream.c:595-610).
fn uac1_ep_general<'a>(places: &[&'a [u8]]) -> Option<&'a [u8]> {
    places
        .iter()
        .find_map(|place| first_cs_endpoint_descriptor(place))
        .filter(|d| d.len() >= 7 && d[2] == 1)
}

fn uac1_rate_profile(
    places: &[&[u8]],
    sync: SyncType,
    ranges: &[SamplingFrequencySubrange],
    rate: u32,
) -> Uac1PlaybackRateProfile {
    let sampling_control = Some(uac1_sampling_control(places));
    let ep_general = uac1_ep_general(places).is_some();
    // UAC1 continuous descriptors describe inclusive integer-Hz intervals.
    // Accept historical res=0 and the parser's canonical res=1 locally;
    // do not change UAC2 RANGE singleton semantics.
    let valid = !ranges.is_empty()
        && ranges.iter().all(|r| {
            r.res <= 1 && valid_uac1_rate(r.min) && valid_uac1_rate(r.max) && r.min <= r.max
        });
    let supported =
        valid && valid_uac1_rate(rate) && ranges.iter().any(|r| rate >= r.min && rate <= r.max);
    Uac1PlaybackRateProfile {
        sampling_control,
        fixed_at_request: supported && ranges.iter().all(|r| r.min == rate && r.max == rate),
        host_paced_at_request: supported
            && matches!(sync, SyncType::Adaptive | SyncType::Synchronous),
        ep_general,
    }
}

pub(super) fn uac1_playback_rate_verified(
    requested: u32,
    reported: Option<u32>,
    profile: Uac1PlaybackRateProfile,
    pcm: bool,
) -> bool {
    if !valid_uac1_rate(requested) {
        return false;
    }
    match reported {
        Some(rate) => valid_uac1_rate(rate) && rate == requested,
        // Descriptor evidence needs an explicit EP_GENERAL with D0 = 0 (Audio
        // 1.0 4.6.1.2, uac1_audio10.txt:3151-3190). A missing, short or
        // other-subtype record leaves the stream without rate control (Linux
        // sends no SET, clock.c:479-480) and without proof of its rate (CLK2-3).
        None => {
            pcm && profile.ep_general
                && profile.sampling_control == Some(false)
                && (profile.fixed_at_request || profile.host_paced_at_request)
        }
    }
}

pub(super) fn selector_write_required(
    skip_writes: bool,
    current: u8,
    target: u8,
) -> Result<bool, String> {
    if target == 0 {
        return Err("clock selector pins are one-based".into());
    }
    if !skip_writes {
        return Ok(true);
    }
    if current == target {
        Ok(false)
    } else {
        Err("source-backed clock selector policy preserves the current route".into())
    }
}

pub(super) fn fixed_rate_live_proof(
    requested: u32,
    reported: Option<u32>,
    descriptor_fixed: bool,
    clock_valid: bool,
) -> bool {
    requested > 0 && descriptor_fixed && clock_valid && reported == Some(requested)
}

fn valid_uac1_rate(rate: u32) -> bool {
    (1..=0x7f_ffff).contains(&rate)
}

pub(super) fn decode_uac1_rate(data: [u8; 3], transferred: usize) -> Result<u32, String> {
    if transferred != 3 {
        return Err(format!(
            "UAC1 GET_CUR returned {transferred} bytes, expected 3"
        ));
    }
    let rate = u32::from_le_bytes([data[0], data[1], data[2], 0]);
    if !valid_uac1_rate(rate) {
        return Err(format!("UAC1 GET_CUR returned invalid positive Hz {rate}"));
    }
    Ok(rate)
}

fn check_uac1_write(transferred: usize) -> Result<(), String> {
    if transferred != 3 {
        return Err(format!(
            "UAC1 SET_CUR transferred {transferred} bytes, expected 3"
        ));
    }
    Ok(())
}

/// The (bmRequestType, wIndex, label) forms a UAC1 endpoint Sampling
/// Frequency Control request is sent in, in order. `direction` is
/// `USB_DIR_OUT` for SET_CUR or `USB_DIR_IN` for GET_CUR.
fn uac1_rate_requests(direction: u8, endpoint_address: u8) -> Vec<(u8, u16, &'static str)> {
    // UAC1 5.2.3.2.3.1 (uac1_audio10.txt:5041-5056): SAM_FREQ_CONTROL is an
    // endpoint request (bmRequestType 0x22/0xa2, wValue 0x0100, 3-byte LE
    // rate, wIndex the endpoint). Linux sends exactly this form and no other
    // (references/linux/sound/usb/clock.c:477-481 SET, 503-506 GET). CLK-9:
    // the former fallbacks are gone. One put the interface number in wIndex
    // bits 15..8, which USB 2.0 9.3.4 reserves for an endpoint request; the
    // other sent the request to the interface numbered like the endpoint,
    // an unrelated interface or entity 0. No device on record needs either.
    // Some devices (FiiO BR13) STALL the request while the streaming alt
    // setting is inactive; the stream-open path retries after the alt
    // setting is live.
    vec![(
        direction | USB_TYPE_CLASS | USB_RECIP_ENDPOINT,
        endpoint_address as u16,
        "endpoint-only (Linux)",
    )]
}

pub(super) fn set_uac1_sampling_frequency(
    handle: &DeviceHandle<Context>,
    // The request addresses the endpoint alone (CLK-9).
    _interface_number: u8,
    endpoint_address: u8,
    sample_rate: u32,
) -> Result<(), String> {
    if !valid_uac1_rate(sample_rate) {
        return Err(format!("Invalid UAC1 sampling frequency {sample_rate}"));
    }
    let data = [
        (sample_rate & 0xFF) as u8,
        ((sample_rate >> 8) & 0xFF) as u8,
        ((sample_rate >> 16) & 0xFF) as u8,
    ];

    let encodings = uac1_rate_requests(USB_DIR_OUT, endpoint_address);

    let mut last_error = String::new();
    for (request_type, index, label) in encodings {
        match itf_timed_write_control(
            handle,
            request_type,
            UAC2_REQUEST_SET_CUR,
            UAC1_SAM_FREQ_CONTROL,
            index,
            &data,
            Duration::from_secs(1),
        ) {
            Ok(transferred) => {
                check_uac1_write(transferred)?;
                dev_eprintln!(
                    "[USB] UAC1 SET_CUR: endpoint=0x{:02x} rate={}Hz accepted wIndex=0x{:04x} ({})",
                    endpoint_address,
                    sample_rate,
                    index,
                    label
                );
                return Ok(());
            }
            Err(error) => {
                if error == rusb::Error::NoDevice {
                    return Err("UAC1 SET_CUR: no device".into());
                }
                dev_eprintln!(
                    "[USB] UAC1 SET_CUR wIndex=0x{:04x} ({}) stalled: {}",
                    index,
                    label,
                    error
                );
                last_error = format!("Failed to set UAC1 sampling frequency: {}", error);
            }
        }
    }
    Err(last_error)
}

/// CLK-8: enable an advertised endpoint Pitch Control (one SET_CUR TRUE),
/// with the request `endpoint_pitch::request_fields` defines.
pub(super) fn set_endpoint_pitch(
    handle: &DeviceHandle<Context>,
    endpoint_address: u8,
    request: super::endpoint_pitch::PitchRequest,
) -> Result<(), String> {
    let (request_type, b_request, value, index, data) =
        super::endpoint_pitch::request_fields(endpoint_address, request);
    match itf_timed_write_control(
        handle,
        request_type,
        b_request,
        value,
        index,
        &data,
        Duration::from_secs(1),
    ) {
        Ok(1) => Ok(()),
        Ok(transferred) => Err(format!(
            "pitch SET_CUR transferred {transferred} bytes, expected 1"
        )),
        Err(rusb::Error::NoDevice) => Err("pitch SET_CUR: no device".into()),
        Err(error) => Err(format!("pitch SET_CUR: {error}")),
    }
}

pub(super) fn get_uac1_sampling_frequency(
    handle: &DeviceHandle<Context>,
    // The request addresses the endpoint alone (CLK-9).
    _interface_number: u8,
    endpoint_address: u8,
) -> Result<u32, String> {
    // GET_SAMPLE_RATE, applied under every quirk policy: Linux never reads
    // the rate of such a device (references/linux/sound/usb/clock.c:495-498).
    if settings().has(crate::Quirk::SkipSampleRateReadback) {
        return Err("frequency GET_CUR omitted (GET_SAMPLE_RATE row or SkipSampleRateReadback quirk); clock remains unverified".into());
    }
    let mut data = [0u8; 3];
    let encodings = uac1_rate_requests(USB_DIR_IN, endpoint_address);

    let mut last_error = String::new();
    for (request_type, index, label) in encodings {
        match itf_timed_read_control(
            handle,
            request_type,
            UAC1_REQUEST_GET_CUR,
            UAC1_SAM_FREQ_CONTROL,
            index,
            &mut data,
            Duration::from_secs(1),
        ) {
            Ok(transferred) => {
                let rate = match decode_uac1_rate(data, transferred) {
                    Ok(rate) => rate,
                    Err(error) => {
                        last_error = format!("{error} (wIndex=0x{index:04x}, {label})");
                        continue;
                    }
                };
                dev_eprintln!(
                    "[USB] UAC1 GET_CUR: endpoint=0x{:02x} reports {}Hz via wIndex=0x{:04x} ({})",
                    endpoint_address,
                    rate,
                    index,
                    label
                );
                return Ok(rate);
            }
            Err(error) => {
                if error == rusb::Error::NoDevice {
                    return Err("UAC1 GET_CUR: no device".into());
                }
                dev_eprintln!(
                    "[USB] UAC1 GET_CUR wIndex=0x{:04x} ({}) failed: {}",
                    index,
                    label,
                    error
                );
                last_error = format!("Failed to read UAC1 sampling frequency: {}", error);
            }
        }
    }
    Err(last_error)
}

pub(super) fn get_sampling_frequency(
    handle: &DeviceHandle<Context>,
    interface_number: u8,
    clock_id: u8,
) -> Result<u32, String> {
    let request_type = USB_DIR_IN | USB_TYPE_CLASS | USB_RECIP_INTERFACE;
    let value = UAC2_CLOCK_SOURCE_SAM_FREQ_CONTROL;
    let index = (interface_number as u16) | ((clock_id as u16) << 8);
    let mut data = [0u8; 4];
    let transferred = itf_timed_read_control(
        handle,
        request_type,
        UAC2_REQUEST_GET_CUR,
        value,
        index,
        &mut data,
        Duration::from_secs(1),
    )
    .map_err(|error| {
        if error == rusb::Error::NoDevice {
            "Failed to read sampling frequency: no device".into()
        } else {
            format!("Failed to read sampling frequency: {}", error)
        }
    })?;
    if transferred != data.len() {
        return Err(format!(
            "Sampling-frequency read returned {} bytes, expected {}",
            transferred,
            data.len()
        ));
    }
    // Raw, as Linux reads it on a SWAP_RATES device (get_sample_rate_v2v3).
    Ok(u32::from_le_bytes(data))
}

/// UAC2 Clock Validity Control (CS_CLOCK_VALID_CONTROL = 0x02).
/// Returns Ok(true) if the clock is valid/stable, Ok(false) if invalid,
/// or Err if the request is not supported.
pub(super) fn get_clock_validity(
    handle: &DeviceHandle<Context>,
    interface_number: u8,
    clock_id: u8,
) -> Result<bool, String> {
    let request_type = USB_DIR_IN | USB_TYPE_CLASS | USB_RECIP_INTERFACE;
    let value = UAC2_CLOCK_SOURCE_CLOCK_VALID_CONTROL;
    let index = (interface_number as u16) | ((clock_id as u16) << 8);
    let mut data = [0u8; 1];
    let transferred = itf_timed_read_control(
        handle,
        request_type,
        UAC2_REQUEST_GET_CUR,
        value,
        index,
        &mut data,
        Duration::from_millis(500),
    )
    .map_err(|error| format!("Clock Validity GET_CUR failed: {}", error))?;
    if transferred != 1 {
        return Err(format!(
            "Clock Validity returned {} bytes, expected 1",
            transferred
        ));
    }
    Ok(data[0] != 0)
}

// ALSA's exact MOTU identities need bounded settling after programming. Do
// not make read-only source discovery wait or convert transfer errors to retry.
fn retry_programmed_clock_validity(
    slow: bool,
    mut read: impl FnMut() -> Result<bool, String>,
    mut wait: impl FnMut(),
) -> Result<bool, String> {
    let mut valid = read()?;
    if slow {
        for _ in 0..50 {
            if valid {
                break;
            }
            wait();
            valid = read()?;
        }
    }
    Ok(valid)
}
/// Clock Validity once a rate or selector is programmed. Older MOTU AVB and
/// hybrid interfaces (MicroBook IIc 07fd:0004; 1248, 624, 8A, UltraLite AVB
/// and others 07fd:0005) read FALSE for more than 2 s while they switch rate
/// or clock source; ALSA re-reads CLOCK_VALID every 100 ms, up to 50 times,
/// for exactly these IDs (`uac_clock_source_is_valid_quirk`,
/// references/linux/sound/usb/clock.c:209-244) and gives up on a failed
/// read. CLK-6: this applies under every quirk policy. Like the delay rows
/// of ruling 25 it cannot make a working device fail: it acts only on a
/// FALSE reading, which refuses the stream without it (CLK-2), and it sends
/// only the CLOCK_VALID GET_CUR the check already sends.
fn programmed_clock_validity_for(
    usb_id: Option<(u16, u16)>,
    read: impl FnMut() -> Result<bool, String>,
    wait: impl FnMut(),
) -> Result<bool, String> {
    let slow = matches!(usb_id, Some((0x07fd, 0x0004 | 0x0005)));
    retry_programmed_clock_validity(slow, read, wait)
}
pub(super) fn get_programmed_clock_validity(
    handle: &DeviceHandle<Context>,
    control: u8,
    source: u8,
) -> Result<bool, String> {
    programmed_clock_validity_for(
        handle
            .device()
            .device_descriptor()
            .ok()
            .map(|d| (d.vendor_id(), d.product_id())),
        || get_clock_validity(handle, control, source),
        || std::thread::sleep(Duration::from_millis(100)),
    )
}

pub(super) fn get_sampling_frequency_ranges(
    handle: &DeviceHandle<Context>,
    interface_number: u8,
    clock_id: u8,
) -> Result<Vec<SamplingFrequencySubrange>, String> {
    let request_type = USB_DIR_IN | USB_TYPE_CLASS | USB_RECIP_INTERFACE;
    let value = UAC2_CLOCK_SOURCE_SAM_FREQ_CONTROL;
    let index = (interface_number as u16) | ((clock_id as u16) << 8);
    let data = match read_range_reply(|data| {
        itf_timed_read_control(
            handle,
            request_type,
            UAC2_REQUEST_GET_RANGE,
            value,
            index,
            data,
            Duration::from_secs(1),
        )
        .map_err(|error| error.to_string())
    }) {
        Ok(data) => data,
        // A failed transfer, not a malformed reply: Linux's fixed table for
        // the devices that do not support the request (DESC2-3).
        Err(error) => {
            return super::rate_filters::range_request_failed(
                handle
                    .device()
                    .device_descriptor()
                    .ok()
                    .map(|d| (d.vendor_id(), d.product_id())),
                settings().config.quirk_policy == crate::quirk::QuirkPolicy::SourceBacked,
                format!("Failed to read sampling-frequency range: {}", error),
            )
        }
    };
    parse_sampling_frequency_ranges(&data)
}

/// The whole GET_RANGE reply, read through `read` (one control transfer
/// into the buffer it is given, returning the bytes transferred). Linux
/// reads wNumSubRanges with a 2-byte request, then the whole 2 + 12 * n
/// reply (references/linux/sound/usb/format.c:637-665). DESC-6: the first
/// read here keeps its 512-byte buffer, so a reply of up to 42 subranges
/// still takes one transfer; when the buffer came back full and the count
/// it starts with needs more, the request is sent again with the length the
/// count gives (at most the 16-bit wLength).
fn read_range_reply(
    mut read: impl FnMut(&mut [u8]) -> Result<usize, String>,
) -> Result<Vec<u8>, String> {
    let mut data = vec![0u8; 512];
    let transferred = read(&mut data)?;
    data.truncate(transferred);
    if transferred == 512 {
        let expected = 2 + 12 * usize::from(u16::from_le_bytes([data[0], data[1]]));
        if expected > transferred {
            if expected > usize::from(u16::MAX) {
                return Err(format!(
                    "Sampling-frequency GET_RANGE announces {expected} bytes, more than one control transfer carries"
                ));
            }
            data = vec![0u8; expected];
            let transferred = read(&mut data)?;
            data.truncate(transferred);
        }
    }
    Ok(data)
}

// UAC2 compatibility: ambiguous zero-resolution ranges expose only MIN.
// The shared wire parser and ADC3 policy remain strict.
fn normalize_uac2_ranges(
    mut ranges: Vec<SamplingFrequencySubrange>,
) -> Vec<SamplingFrequencySubrange> {
    for range in &mut ranges {
        if range.min > 0 && range.min < range.max && range.res == 0 {
            log::info!(
                "[USB] UAC2 RANGE {}..{} has zero resolution; using minimum only",
                range.min,
                range.max
            );
            range.max = range.min;
        }
    }
    ranges
}
pub(super) fn get_uac2_sampling_frequency_ranges(
    handle: &DeviceHandle<Context>,
    interface_number: u8,
    clock_id: u8,
) -> Result<Vec<SamplingFrequencySubrange>, String> {
    get_sampling_frequency_ranges(handle, interface_number, clock_id).map(normalize_uac2_ranges)
}

pub(super) fn parse_sampling_frequency_ranges(
    data: &[u8],
) -> Result<Vec<SamplingFrequencySubrange>, String> {
    if data.len() > usize::from(u16::MAX) {
        return Err("frequency RANGE reply exceeds bounded control buffer".into());
    }
    if data.len() < 2 {
        return Err(format!(
            "Sampling-frequency GET_RANGE returned {} bytes, expected at least 2",
            data.len()
        ));
    }

    let count = u16::from_le_bytes([data[0], data[1]]) as usize;
    if count == 0 {
        return Err("Sampling-frequency GET_RANGE returned zero subranges".to_string());
    }

    let expected = 2 + count * 12;
    if data.len() < expected {
        return Err(format!(
            "Sampling-frequency GET_RANGE returned {} bytes, expected at least {} for {} subranges",
            data.len(),
            expected,
            count
        ));
    }

    let mut ranges = Vec::with_capacity(count);
    for index in 0..count {
        let offset = 2 + index * 12;
        let range = SamplingFrequencySubrange {
            min: u32::from_le_bytes([
                data[offset],
                data[offset + 1],
                data[offset + 2],
                data[offset + 3],
            ]),
            max: u32::from_le_bytes([
                data[offset + 4],
                data[offset + 5],
                data[offset + 6],
                data[offset + 7],
            ]),
            res: u32::from_le_bytes([
                data[offset + 8],
                data[offset + 9],
                data[offset + 10],
                data[offset + 11],
            ]),
        };
        // DESC-6: Linux reads each field as an `int` and skips a subrange
        // with a negative field or max < min
        // (references/linux/sound/usb/format.c:427-434), so such a triplet
        // never publishes 0 Hz or a 2^31+ rate.
        if range.min >= 0x8000_0000
            || range.max >= 0x8000_0000
            || range.res >= 0x8000_0000
            || range.max < range.min
        {
            log::warn!(
                "[USB] GET_RANGE subrange {}..{} step {} is invalid; skipped, as Linux does",
                range.min,
                range.max,
                range.res
            );
            continue;
        }
        ranges.push(range);
    }
    if ranges.is_empty() {
        return Err(format!(
            "Sampling-frequency GET_RANGE returned {count} subrange(s), none valid"
        ));
    }

    Ok(ranges)
}

pub(super) fn discover_stream_sample_rate_ranges(
    device: &Device<Context>,
    handle: &DeviceHandle<Context>,
    streaming_interface_number: u8,
    terminal_link: Option<u8>,
    pre_parsed_ranges: &[SamplingFrequencySubrange],
) -> Vec<SamplingFrequencySubrange> {
    if !pre_parsed_ranges.is_empty() {
        return pre_parsed_ranges.to_vec();
    }

    let Ok(Some((clock, choice))) = find_audio_control_clock_choice(device, handle, terminal_link)
    else {
        return Vec::new();
    };

    match get_wire_frequency_ranges(handle, clock, Some(&choice)) {
        Ok(ranges) => ranges,
        Err(error) => {
            dev_eprintln!(
                "[USB] GET_RANGE probe failed for streaming interface {} via clock {} on AC interface {}: {}",
                streaming_interface_number,
                clock.clock_id,
                clock.interface_number,
                error,
            );
            Vec::new()
        }
    }
}

pub(super) fn representative_sample_rates_from_ranges(
    ranges: &[SamplingFrequencySubrange],
) -> Vec<u32> {
    const COMMON_SAMPLE_RATES: &[u32] = &[
        8_000, 11_025, 16_000, 22_050, 24_000, 32_000, 44_100, 48_000, 64_000, 88_200, 96_000,
        176_400, 192_000, 352_800, 384_000, 705_600, 768_000,
    ];

    let mut sample_rates = Vec::new();

    for &rate in COMMON_SAMPLE_RATES {
        if sampling_frequency_ranges_support_rate(ranges, rate) {
            sample_rates.push(rate);
        }
    }

    for range in ranges {
        sample_rates.push(range.min);
        if range.max != range.min {
            sample_rates.push(range.max);
        }
    }

    sample_rates.sort_unstable();
    sample_rates.dedup();
    sample_rates
}

pub(super) fn sampling_frequency_ranges_support_rate(
    ranges: &[SamplingFrequencySubrange],
    sample_rate: u32,
) -> bool {
    ranges.iter().any(|range| {
        if range.res == 0 {
            range.min == sample_rate && range.max == sample_rate
        } else {
            sample_rate >= range.min
                && sample_rate <= range.max
                && (sample_rate - range.min) % range.res == 0
        }
    })
}

pub(super) fn format_sampling_frequency_ranges(ranges: &[SamplingFrequencySubrange]) -> String {
    ranges
        .iter()
        .map(|range| {
            if range.res == 0 || range.min == range.max {
                format!("{} Hz", range.min)
            } else {
                format!("{}..{} Hz step {}", range.min, range.max, range.res)
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

pub(super) fn uac2_source_controls(
    handle: &DeviceHandle<Context>,
    interface: u8,
    source: u8,
) -> Option<u32> {
    uac2_clock_source(handle, interface, source).map(|source| source.controls)
}

/// The two UAC2 Clock Source descriptor fields the rate policy reads
/// (UAC2 §4.7.2.1, Table 4-6: bmAttributes at offset 4, bmControls at 5).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Uac2ClockSource {
    pub(super) attributes: u8,
    pub(super) controls: u32,
}

/// None when the source is missing or duplicated (the malformed-descriptor
/// fallback).
pub(super) fn uac2_clock_source(
    handle: &DeviceHandle<Context>,
    interface: u8,
    source: u8,
) -> Option<Uac2ClockSource> {
    let config = handle.device().active_config_descriptor().ok()?;
    let raw = read_active_configuration_bytes(handle, &config)?;
    let bytes = audio_control_descriptors_from_config(&raw, interface);
    let mut sources = DescriptorIter::new(&bytes)
        .filter(|d| d.len() >= 8 && d[1] == 0x24 && d[2] == 0x0a && d[3] == source);
    let found = sources.next()?;
    let facts = Uac2ClockSource {
        attributes: found[4],
        controls: u32::from(found[5]),
    };
    if sources.next().is_some() {
        None
    } else {
        Some(facts)
    }
}

/// The terminal's bCSourceID names the Clock Source itself: no selector or
/// multiplier in between (ALSA compares `fmt->clock` with `bClockID`,
/// references/linux/sound/usb/clock.c:203).
pub(super) fn terminal_links_source_directly(choice: Option<&ClockChoice>) -> bool {
    choice.is_some_and(|choice| {
        choice.resolution == crate::clock_resolution::ClockResolution::Resolved
            && matches!(
                choice.path.as_slice(),
                [terminal, source]
                    if terminal.kind == ClockHopKind::Terminal
                        && source.kind == ClockHopKind::Source
                        && source.id == choice.source_id
            )
    })
}

/// Transport boundary of [`apply_sampling_frequency`]: the UAC2 Clock Source
/// requests it makes, so the programming and verification policy can be
/// exercised on host without a device.
pub(super) trait SamplingFrequencyIo {
    /// The source descriptor, or None in the malformed-descriptor fallback.
    fn source(&mut self) -> Option<Uac2ClockSource>;
    fn read_ranges(&mut self) -> Result<Vec<SamplingFrequencySubrange>, String>;
    fn read_rate(&mut self) -> Result<u32, String>;
    fn write_rate(&mut self, rate: u32) -> Result<(), String>;
    fn read_validity(&mut self) -> Result<bool, String>;
    fn settle(&mut self, ms: u64);
}

struct UsbSamplingFrequencyIo<'a> {
    handle: &'a DeviceHandle<Context>,
    interface: u8,
    clock: u8,
}
impl SamplingFrequencyIo for UsbSamplingFrequencyIo<'_> {
    fn source(&mut self) -> Option<Uac2ClockSource> {
        uac2_clock_source(self.handle, self.interface, self.clock)
    }
    fn read_ranges(&mut self) -> Result<Vec<SamplingFrequencySubrange>, String> {
        get_uac2_sampling_frequency_ranges(self.handle, self.interface, self.clock)
    }
    fn read_rate(&mut self) -> Result<u32, String> {
        get_sampling_frequency(self.handle, self.interface, self.clock)
    }
    fn write_rate(&mut self, rate: u32) -> Result<(), String> {
        set_sampling_frequency(self.handle, self.interface, self.clock, rate)
    }
    fn read_validity(&mut self) -> Result<bool, String> {
        get_programmed_clock_validity(self.handle, self.interface, self.clock)
    }
    fn settle(&mut self, ms: u64) {
        thread::sleep(Duration::from_millis(ms));
    }
}

pub(super) fn apply_sampling_frequency(
    handle: &DeviceHandle<Context>,
    interface_number: u8,
    clock_id: u8,
    sample_rate: u32,
    settle_delay_ms: u64,
    direct_source: bool,
) -> ClockApplyOutcome {
    log::info!(
        "[USB] apply_sampling_frequency: interface={} clockId={} targetRate={}Hz settleDelay={}ms",
        interface_number,
        clock_id,
        sample_rate,
        settle_delay_ms,
    );
    let learning = SESSION_STATE
        .lock()
        .as_ref()
        .map(|state| Arc::clone(&state.unreadable_clocks));
    let mut io = UsbSamplingFrequencyIo {
        handle,
        interface: interface_number,
        clock: clock_id,
    };
    apply_sampling_frequency_with(
        &mut io,
        interface_number,
        clock_id,
        sample_rate,
        settle_delay_ms,
        direct_source,
        learning.as_deref(),
    )
}

/// Clock Validity of a source whose rate is in place.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum ProgrammedClockValidity {
    /// CLOCK_VALID reads TRUE.
    Valid,
    /// CLOCK_VALID reads FALSE on a UAC2 single-rate internal source the
    /// terminal names directly, which ALSA treats as valid.
    AssumedValid,
    /// No readable validity control, or the malformed-descriptor fallback
    /// could not read one.
    Unreported,
    /// CLOCK_VALID reads FALSE.
    Invalid,
    /// The advertised control did not answer, or uses a reserved encoding.
    Unavailable(String),
}

/// Validity after programming, as ALSA's `uac_clock_source_is_valid`
/// (references/linux/sound/usb/clock.c:250-293) decides it: a source with no
/// readable CLOCK_VALID is assumed valid (clock.c:271-274), and a FALSE
/// reading goes to `uac_clock_source_is_valid_quirk` (clock.c:179-248). Its
/// generic UAC2 rule, written for Denon DJ controllers that always report
/// invalid (clock.c:197-207), treats the clock as valid when the format has a
/// single rate, the terminal's bCSourceID is the source itself and the clock
/// type (bmAttributes D1..0, UAC2 §4.7.2.1 Table 4-6) is not external.
/// `single_rate_direct` is asked only after a FALSE reading.
pub(super) fn programmed_clock_validity(
    source: Option<Uac2ClockSource>,
    single_rate_direct: impl FnOnce() -> bool,
    read: impl FnOnce() -> Result<bool, String>,
) -> ProgrammedClockValidity {
    let reading = match source {
        Some(source) => match (source.controls >> 2) & 3 {
            0 => return ProgrammedClockValidity::Unreported,
            1 | 3 => read(),
            _ => {
                return ProgrammedClockValidity::Unavailable(
                    "clock validity access is reserved".into(),
                )
            }
        },
        // Preserve the malformed-descriptor compatibility path; it never
        // authorizes automatic selector changes.
        None => match read() {
            Err(error) => {
                log_warn!(
                    "[USB] Clock validity capability unknown in malformed descriptor fallback: {}",
                    error
                );
                return ProgrammedClockValidity::Unreported;
            }
            reading => reading,
        },
    };
    match reading {
        Ok(true) => ProgrammedClockValidity::Valid,
        Ok(false)
            if source.is_some_and(|source| source.attributes & 3 != 0) && single_rate_direct() =>
        {
            ProgrammedClockValidity::AssumedValid
        }
        Ok(false) => ProgrammedClockValidity::Invalid,
        Err(error) => ProgrammedClockValidity::Unavailable(error),
    }
}

/// ALSA's `fmt->nr_rates == 1`: the rate table holds exactly one discrete
/// rate. A continuous range (RES = 1) yields no table, so it never qualifies.
pub(super) fn single_discrete_rate(ranges: &[SamplingFrequencySubrange]) -> bool {
    let mut rates = ranges
        .iter()
        .map(|range| (range.min == range.max).then_some(range.min));
    matches!(rates.next(), Some(Some(first)) if rates.all(|rate| rate == Some(first)))
}

/// Clock Validity of a stream's clock once its alternate is active, with the
/// same ALSA rules as after programming. RANGE is read only to test the
/// single-rate exception after a FALSE reading.
pub(super) fn active_clock_validity(
    handle: &DeviceHandle<Context>,
    clock: AudioControlClock,
    choice: Option<&ClockChoice>,
) -> ProgrammedClockValidity {
    programmed_clock_validity(
        uac2_clock_source(handle, clock.interface_number, clock.clock_id),
        || {
            terminal_links_source_directly(choice)
                && get_uac2_sampling_frequency_ranges(
                    handle,
                    clock.interface_number,
                    clock.clock_id,
                )
                .is_ok_and(|ranges| single_discrete_rate(&ranges))
        },
        || get_clock_validity(handle, clock.interface_number, clock.clock_id),
    )
}

/// Clock Validity of a UAC2 capture or duplex-input source, with the rules
/// playback applies (`programmed_clock_validity`), CLK2-1. Linux prepares a
/// capture stream through the same path as playback: `set_sample_rate_v2v3`
/// calls `snd_usb_clock_find_source(chip, fmt, true)`, which runs
/// `uac_clock_source_is_valid` on the source with the capture audioformat
/// (references/linux/sound/usb/clock.c:320-326), and the check repeats after
/// programming (clock.c:692-694). A FALSE reading therefore takes the
/// single-rate exception for a directly linked internal clock on capture too
/// (clock.c:197-207, Denon DJ controllers). `ranges` is read only after a
/// FALSE reading. A failed read stays a refusal (clock.c:279-287). The errors
/// are the ones the capture paths reported before. UAC3 capture does not come
/// here and stays strict, as in Linux (clock.c:194, UAC_VERSION_2 only).
///
/// `Ok(true)` is valid (or unreported, or assumed valid); `Ok(false)` is a
/// FALSE reading, which the caller takes to the rate gate
/// (`capture_stream::v2v3_capture_rate_admission`, CAP2-2): it refuses
/// unless the host's opt-outs admit it rate-unverified, as on playback
/// (ruling 7).
pub(super) fn capture_clock_validity(
    source: Uac2ClockSource,
    choice: Option<&ClockChoice>,
    ranges: impl FnOnce() -> Result<Vec<SamplingFrequencySubrange>, String>,
    read: impl FnOnce() -> Result<bool, String>,
) -> Result<bool, String> {
    let validity = programmed_clock_validity(
        Some(source),
        || {
            terminal_links_source_directly(choice)
                && ranges().is_ok_and(|ranges| single_discrete_rate(&ranges))
        },
        read,
    );
    match validity {
        ProgrammedClockValidity::Valid | ProgrammedClockValidity::Unreported => Ok(true),
        ProgrammedClockValidity::AssumedValid => {
            log_warn!(
                "[USB] Capture clock {:?}: reports invalid at its single rate; assumed valid as ALSA does for a directly linked internal clock (clock.c:197-207)",
                choice.map(|choice| choice.source_id)
            );
            Ok(true)
        }
        ProgrammedClockValidity::Invalid => Ok(false),
        ProgrammedClockValidity::Unavailable(error) => Err(error),
    }
}

/// The source descriptor facts [`capture_clock_validity`] needs, with the
/// controls the caller already holds. A source whose descriptor cannot be
/// found counts as external (UAC2 §4.7.2.1 Table 4-6, D1..0 = 0b00), so the
/// single-rate exception never applies to it.
fn capture_source_facts(
    handle: &DeviceHandle<Context>,
    control: u8,
    source: u8,
    controls: u32,
) -> Uac2ClockSource {
    Uac2ClockSource {
        attributes: uac2_clock_source(handle, control, source).map_or(0, |found| found.attributes),
        controls,
    }
}

/// Why the validity of a programmed clock was not established.
struct ValidityFailure {
    invalid: bool,
    message: String,
}

/// Clock Validity after the rate is in place. An advertised control must read
/// TRUE (or meet ALSA's single-rate exception). An unreported one is accepted
/// on the exact frequency readback the caller already has, as ALSA assumes a
/// source without a readable control valid (clock.c:271-274). CLK2-2: this
/// once also required an answered RANGE, a guard the FixedClock fallback
/// bypassed with the same readback; whether RANGE answered says nothing
/// about validity.
fn programmed_validity_established(
    io: &mut impl SamplingFrequencyIo,
    source: Option<Uac2ClockSource>,
    ranges: Option<&[SamplingFrequencySubrange]>,
    direct_source: bool,
    clock_id: u8,
    sample_rate: u32,
) -> Result<(), ValidityFailure> {
    let validity = programmed_clock_validity(
        source,
        || direct_source && ranges.is_some_and(single_discrete_rate),
        || io.read_validity(),
    );
    match validity {
        ProgrammedClockValidity::Valid => Ok(()),
        ProgrammedClockValidity::AssumedValid => {
            log_warn!(
                "[USB] Clock {}: reports invalid at its single {} Hz rate; assumed valid as ALSA does for a directly linked internal clock (clock.c:197-207)",
                clock_id,
                sample_rate
            );
            Ok(())
        }
        ProgrammedClockValidity::Unreported => {
            log_info!(
                "[USB] Clock {}: validity unreported; exact {} Hz frequency verified",
                clock_id,
                sample_rate
            );
            Ok(())
        }
        ProgrammedClockValidity::Invalid => Err(ValidityFailure {
            invalid: true,
            message: format!("clock {clock_id} reports Clock Validity FALSE at {sample_rate} Hz"),
        }),
        other => Err(ValidityFailure {
            invalid: false,
            message: format!("clock validity not established: {other:?}"),
        }),
    }
}

/// A Clock Source whose Sampling Frequency Control is not programmable:
/// verify the rate it already runs at, never write it.
fn read_only_sampling_frequency(
    io: &mut impl SamplingFrequencyIo,
    source: Uac2ClockSource,
    ranges: Option<&[SamplingFrequencySubrange]>,
    direct_source: bool,
    interface_number: u8,
    clock_id: u8,
    sample_rate: u32,
) -> ClockApplyOutcome {
    let controls = source.controls;
    let refused = |reported: Option<u32>, message: String| ClockApplyOutcome {
        clock_ok: false,
        rate_verified: false,
        reported_sample_rate: reported,
        known_mismatch: reported.is_some_and(|rate| rate > 0 && rate != sample_rate),
        set_cur_succeeded: false,
        write_attempted: false,
        uncertain_write_seen: false,
        clock_invalid: false,
        validity_unestablished: false,
        message: Some(message),
    };
    let current = match io.read_rate() {
        Ok(rate) => rate,
        Err(error) => {
            return refused(
                None,
                format!(
                    "Clock {clock_id} on interface {interface_number} has a read-only sampling frequency (bmControls D1..0 = 0b{:02b}) and its rate could not be read: {error}",
                    controls & 3
                ),
            )
        }
    };
    if current != sample_rate {
        return refused(
            Some(current),
            format!(
                "Clock {clock_id} on interface {interface_number} has a read-only sampling frequency (bmControls D1..0 = 0b{:02b}) and runs at {current} Hz; requested {sample_rate} Hz cannot be set",
                controls & 3
            ),
        );
    }
    if let Err(failure) = programmed_validity_established(
        io,
        Some(source),
        ranges,
        direct_source,
        clock_id,
        sample_rate,
    ) {
        return ClockApplyOutcome {
            clock_invalid: failure.invalid,
            validity_unestablished: !failure.invalid,
            ..refused(Some(current), failure.message)
        };
    }
    log_info!(
        "[USB] Clock {}: read-only sampling frequency already at {} Hz; verified without SET_CUR",
        clock_id,
        sample_rate
    );
    ClockApplyOutcome {
        clock_ok: true,
        rate_verified: true,
        reported_sample_rate: Some(current),
        known_mismatch: false,
        set_cur_succeeded: false,
        write_attempted: false,
        uncertain_write_seen: false,
        clock_invalid: false,
        validity_unestablished: false,
        message: Some("read-only sampling frequency verified by readback; no SET sent".into()),
    }
}

pub(super) fn apply_sampling_frequency_with(
    io: &mut impl SamplingFrequencyIo,
    interface_number: u8,
    clock_id: u8,
    sample_rate: u32,
    settle_delay_ms: u64,
    direct_source: bool,
    learning: Option<&Mutex<std::collections::HashMap<(u8, u8), u8>>>,
) -> ClockApplyOutcome {
    withhold_swap_rates_verification(program_sampling_frequency(
        io,
        interface_number,
        clock_id,
        sample_rate,
        settle_delay_ms,
        direct_source,
        learning,
    ))
}

fn program_sampling_frequency(
    io: &mut impl SamplingFrequencyIo,
    interface_number: u8,
    clock_id: u8,
    sample_rate: u32,
    settle_delay_ms: u64,
    direct_source: bool,
    learning: Option<&Mutex<std::collections::HashMap<(u8, u8), u8>>>,
) -> ClockApplyOutcome {
    let source = io.source();
    let source_controls = source.map(|source| source.controls);
    let supported_ranges = io.read_ranges().ok();
    match &supported_ranges {
        Some(ranges) => {
            log::info!(
                "[USB] GET_RANGE: {} range(s) from clock {} on interface {}",
                ranges.len(),
                clock_id,
                interface_number,
            );
        }
        None => {
            log::warn!(
                "[USB] GET_RANGE: failed for clock {} on interface {}",
                clock_id,
                interface_number,
            );
        }
    }

    if let Some(ranges) = supported_ranges.as_ref() {
        if !sampling_frequency_ranges_support_rate(ranges, sample_rate) {
            return ClockApplyOutcome {
                clock_ok: false,
                rate_verified: false,
                reported_sample_rate: io.read_rate().ok(),
                known_mismatch: true,
                set_cur_succeeded: false,
                write_attempted: false,
                uncertain_write_seen: false,
                clock_invalid: false,
                validity_unestablished: false,
                message: Some(format!(
                    "Requested {} Hz is not supported by clock {} on interface {}; supported rates: {}",
                    sample_rate,
                    clock_id,
                    interface_number,
                    format_sampling_frequency_ranges(ranges),
                )),
            };
        }
    }

    // A Sampling Frequency Control that is not host-programmable takes no
    // SET. UAC2 §4.7.2.1 (uac2_audio20.txt:2501-2504) makes 0b11 the only
    // programmable bmControls encoding (0b01 read-only, 0b10 "not allowed"),
    // and §5.2.5.1.1 (:5319-5320) says a fixed-frequency Clock Source does
    // not support the Set request. ALSA returns before SET_CUR the same way:
    // references/linux/sound/usb/clock.c:607-610 (snd_usb_set_sample_rate_v2v3),
    // then validates the clock it left alone (clock.c:670-671, 692-694). Here
    // the running rate must also read back equal to the request, so a fixed
    // clock is verified only on an exact live GET_CUR, else refused with the
    // rate it reports. The malformed-descriptor fallback (no bmControls)
    // keeps programming the clock as before.
    if let Some(source) = source.filter(|source| source.controls & 3 != 3) {
        return read_only_sampling_frequency(
            io,
            source,
            supported_ranges.as_deref(),
            direct_source,
            interface_number,
            clock_id,
            sample_rate,
        );
    }

    // Read current rate for diagnostics, but NEVER trust it as proof
    // that the clock is correct. Always issue SET_CUR unconditionally
    // because the DAC may report a stale rate or may have been
    // reprogrammed by another app / alt-setting change.
    match io.read_rate() {
        Ok(current_rate) => {
            dev_eprintln!(
                "[USB] GET_CUR (pre-SET): clock {} on interface {} reports {}Hz (target={}Hz)",
                clock_id,
                interface_number,
                current_rate,
                sample_rate,
            );
            let descriptor_fixed = supported_ranges.as_ref().is_some_and(|ranges| {
                !ranges.is_empty()
                    && ranges
                        .iter()
                        .all(|range| range.min == sample_rate && range.max == sample_rate)
            });
            if settings().has(crate::Quirk::FixedRate) && descriptor_fixed {
                let validity = source_controls.is_some_and(|controls| {
                    crate::clock_resolution::clock_validity(controls, || io.read_validity()).is_ok()
                });
                if fixed_rate_live_proof(
                    sample_rate,
                    Some(current_rate),
                    descriptor_fixed,
                    validity,
                ) {
                    return ClockApplyOutcome {
                        clock_ok: true,
                        rate_verified: true,
                        reported_sample_rate: Some(current_rate),
                        known_mismatch: false,
                        set_cur_succeeded: false,
                        write_attempted: false,
                        uncertain_write_seen: false,
                        clock_invalid: false,
                        validity_unestablished: false,
                        message: Some(
                            "fixed descriptor and live clock proof; no SET required".into(),
                        ),
                    };
                }
            }
        }
        Err(error) => {
            dev_eprintln!(
                "[USB] GET_CUR (pre-SET): failed for clock {} on interface {}: {}",
                clock_id,
                interface_number,
                error,
            );
        }
    }

    let clock_key = (interface_number, clock_id);
    let learned =
        learning.is_some_and(|clocks| clocks.lock().get(&clock_key).copied().unwrap_or(0) >= 3);
    let allow_learned = settings().config.clock_readback_policy
        == crate::config::ClockReadbackPolicy::AllowUnusableAfterSuccessfulSet;
    // Still sample GET_CUR after every SET: learning must never hide a newly
    // readable mismatch or turn an ACK into a verified clock.
    let attempts = if learned && allow_learned { 1 } else { 3 };
    let mut last_set_error = None;
    let mut last_readback_error = None;
    let mut last_reported_rate = None;
    let mut set_cur_succeeded = false;
    let mut uncertain_write_seen = false;

    // Set only by the last attempt: its rate read back exact (or, on a
    // SWAP_RATES device, SET succeeded) and Clock Validity then read FALSE.
    let mut clock_invalid = false;
    // Set only by the last attempt: its rate read back exact and Clock
    // Validity could not be read (CLK2-2).
    let mut validity_unestablished = false;
    let swap = swap_base_rates();

    for attempt in 1..=attempts {
        clock_invalid = false;
        validity_unestablished = false;
        log::info!(
            "[USB] SET_CUR attempt {}/3: clock {} interface {} rate {}Hz",
            attempt,
            clock_id,
            interface_number,
            sample_rate,
        );
        match io.write_rate(sample_rate) {
            Ok(()) => {
                log::info!("[USB] SET_CUR attempt {}/3: succeeded", attempt);
                set_cur_succeeded = true;
            }
            Err(error) => {
                log::error!("[USB] SET_CUR attempt {}/3: failed: {}", attempt, error);
                set_cur_succeeded = false;
                uncertain_write_seen = true;
                last_set_error = Some(error);
                io.settle(settle_delay_ms);
                continue;
            }
        }

        io.settle(settle_delay_ms);
        if swap {
            // Linux compares the raw GET_CUR of a SWAP_RATES device with the
            // request and only logs a mismatch, "continue processing"
            // (references/linux/sound/usb/clock.c:672-677): it never proves
            // the rate. Log the raw read-back and leave the clock unverified;
            // the stream is admitted in the existing unverified tier
            // (Settings::allow_unusable_clock_readback). Validity is still
            // checked as Linux does after programming (clock.c:692-694).
            let raw = io.read_rate();
            log_info!(
                "[USB] SWAP_RATES: clock {} read-back after SET for {} Hz: {:?}; not used as rate proof",
                clock_id,
                sample_rate,
                raw
            );
            if let Err(failure) = programmed_validity_established(
                io,
                source,
                supported_ranges.as_deref(),
                direct_source,
                clock_id,
                sample_rate,
            ) {
                if failure.invalid {
                    clock_invalid = true;
                    last_readback_error = Some(failure.message);
                    continue;
                }
            }
            return ClockApplyOutcome {
                clock_ok: false,
                rate_verified: false,
                reported_sample_rate: None,
                known_mismatch: false,
                set_cur_succeeded,
                write_attempted: true,
                uncertain_write_seen,
                clock_invalid: false,
                validity_unestablished: false,
                message: Some(format!(
                    "SWAP_RATES: partner rate sent for {sample_rate} Hz; read-back {raw:?} is not rate proof, clock unverified"
                )),
            };
        }
        match io.read_rate() {
            Ok(reported_sample_rate) => {
                if reported_sample_rate > 0 || last_reported_rate.is_none() {
                    last_reported_rate = Some(reported_sample_rate);
                }
                if let Some(clocks) = learning {
                    let mut clocks = clocks.lock();
                    if reported_sample_rate > 0 {
                        clocks.remove(&clock_key);
                    } else {
                        let strikes = clocks.entry(clock_key).or_default();
                        *strikes = strikes.saturating_add(1);
                    }
                }
                if reported_sample_rate == sample_rate {
                    if let Err(failure) = programmed_validity_established(
                        io,
                        source,
                        supported_ranges.as_deref(),
                        direct_source,
                        clock_id,
                        sample_rate,
                    ) {
                        clock_invalid = failure.invalid;
                        validity_unestablished = !failure.invalid;
                        last_readback_error = Some(failure.message);
                        continue;
                    }
                    dev_eprintln!(
                        "[USB] SET_CUR verified: {} Hz on clock {} interface {} after attempt {}",
                        sample_rate,
                        clock_id,
                        interface_number,
                        attempt,
                    );
                    return ClockApplyOutcome {
                        clock_ok: true,
                        rate_verified: true,
                        reported_sample_rate: Some(reported_sample_rate),
                        known_mismatch: false,
                        set_cur_succeeded,
                        write_attempted: true,
                        uncertain_write_seen,
                        clock_invalid: false,
                        validity_unestablished: false,
                        message: None,
                    };
                }
            }
            Err(error) => {
                if error.contains("no device") {
                    set_cur_succeeded = false;
                    last_readback_error = Some(error);
                    break;
                }
                if let Some(clocks) = learning {
                    let mut clocks = clocks.lock();
                    let strikes = clocks.entry(clock_key).or_default();
                    *strikes = strikes.saturating_add(1);
                }
                last_readback_error = Some(error);
                continue;
            }
        }
    }
    if learning.is_some_and(|clocks| clocks.lock().get(&clock_key).copied().unwrap_or(0) >= 3) {
        log_warn!("[USB] Clock interface={} entity={}: three unusable GET_CUR replies; session-scoped readback quirk suggested (unverified tier only)", interface_number, clock_id);
    }

    if let Some(reported_sample_rate) = last_reported_rate {
        return ClockApplyOutcome {
            clock_ok: false,
            rate_verified: false,
            reported_sample_rate: Some(reported_sample_rate),
            known_mismatch: reported_sample_rate > 0 && reported_sample_rate != sample_rate,
            set_cur_succeeded,
            write_attempted: true,
            uncertain_write_seen,
            // ALSA fails the open here: references/linux/sound/usb/clock.c:692-694
            // (set_sample_rate_v2v3 `validation:` returns -ENXIO).
            clock_invalid,
            validity_unestablished,
            message: Some(match last_readback_error {
                Some(error) if reported_sample_rate == sample_rate => error,
                _ => format!(
                    "Requested {} Hz, DAC reports {} Hz after SET_CUR on clock {} / interface {}",
                    sample_rate, reported_sample_rate, clock_id, interface_number
                ),
            }),
        };
    }

    ClockApplyOutcome {
        clock_ok: false,
        rate_verified: false,
        reported_sample_rate: None,
        known_mismatch: false,
        set_cur_succeeded,
        write_attempted: true,
        uncertain_write_seen,
        clock_invalid,
        validity_unestablished,
        message: Some(format!(
            "Failed to set USB clock {} on interface {} to {} Hz{}{}",
            clock_id,
            interface_number,
            sample_rate,
            last_set_error
                .as_ref()
                .map(|error| format!(": {}", error))
                .unwrap_or_default(),
            last_readback_error
                .as_ref()
                .map(|error| format!("; readback failed: {}", error))
                .unwrap_or_default(),
        )),
    }
}

/// GET_DESCRIPTOR indexes configurations, rather than using bConfigurationValue.
/// Verify the value as well so preflight never pairs across a configuration change.
pub(super) fn read_active_configuration_bytes(
    handle: &DeviceHandle<Context>,
    config: &ConfigDescriptor,
) -> Option<Vec<u8>> {
    read_active_configuration_bytes_checked(handle, config).ok()
}

/// Preserve transport failures so capture can distinguish detach from bad data.
pub(super) fn read_active_configuration_bytes_checked(
    handle: &DeviceHandle<Context>,
    config: &ConfigDescriptor,
) -> Result<Vec<u8>, Error> {
    let transport_error = |error: rusb::Error| {
        if error == rusb::Error::NoDevice {
            Error::DeviceLost
        } else {
            Error::Control(format!("cannot read active configuration: {error}"))
        }
    };
    let device = handle.device();
    let count = device
        .device_descriptor()
        .map_err(transport_error)?
        .num_configurations();
    let mut selected_index = None;
    for index in 0..count {
        match device.config_descriptor(index) {
            Ok(descriptor) if descriptor.number() == config.number() => {
                selected_index = Some(index);
                break;
            }
            Err(rusb::Error::NoDevice) => return Err(Error::DeviceLost),
            _ => {}
        }
    }
    let index = selected_index.ok_or_else(|| {
        Error::Control("requested USB configuration is no longer available".into())
    })?;
    let mut header = [0u8; 9];
    let n = itf_timed_read_control(
        handle,
        0x80,
        0x06,
        0x0200 | u16::from(index),
        0,
        &mut header,
        Duration::from_secs(1),
    )
    .map_err(transport_error)?;
    if n != header.len() || header[5] != config.number() {
        return Err(Error::Control(
            "active configuration header is short or changed".into(),
        ));
    }
    let length = usize::from(u16::from_le_bytes([header[2], header[3]]));
    if length < header.len() {
        return Err(Error::Control(
            "active configuration length is too short".into(),
        ));
    }
    let mut bytes = vec![0u8; length];
    let n = itf_timed_read_control(
        handle,
        0x80,
        0x06,
        0x0200 | u16::from(index),
        0,
        &mut bytes,
        Duration::from_secs(1),
    )
    .map_err(transport_error)?;
    if n != length || bytes[5] != config.number() {
        return Err(Error::Control(
            "active configuration data is short or changed".into(),
        ));
    }
    Ok(bytes)
}

/// Strict implicit proof never uses the playback path's sparse-source fallback.
pub(super) fn strict_implicit_clock(
    config: &ConfigDescriptor,
    handle: &DeviceHandle<Context>,
    control_interface: u8,
    terminal: Option<u8>,
) -> Option<ClockChoice> {
    let terminal = terminal?;
    let descriptor = config
        .interfaces()
        .flat_map(|i| i.descriptors())
        .find(|d| {
            d.interface_number() == control_interface
                && d.class_code() == USB_CLASS_AUDIO
                && d.sub_class_code() == USB_SUBCLASS_AUDIOCONTROL
        })?;
    let raw;
    let extra = if descriptor.extra().is_empty() {
        raw = read_audio_control_descriptors_from_raw_config(handle, config, control_interface)?;
        raw.as_slice()
    } else {
        descriptor.extra()
    };
    let graph = ClockGraph::parse(extra);
    let resolved = graph
        .resolve_terminal_clock(terminal, |selector| {
            get_clock_selector_pin(handle, control_interface, selector)
        })
        .ok()?;
    if resolved.assumed_source {
        return None;
    }
    let choice = ClockChoice {
        control_interface,
        source_id: resolved.clock_id,
        path: resolved.hops,
        resolution: crate::clock_resolution::ClockResolution::Resolved,
    };
    prove_uac2_clock_choice(handle, &graph, &choice).ok()
}

// Kept outside SessionState so frozen registration/test fixtures need no new
// fields. USB_SESSION_GATE / SessionGuard serialize the lifecycle operations.
#[derive(Clone)]
pub(super) struct SelectedClockRoute {
    fd: DeviceKey,
    control: u8,
    streaming: u8,
    plan: crate::clock_resolution::ClockPlan,
    choice: Option<ClockChoice>,
    frequency: Option<CaptureFrequency>,
}
static SELECTED_CLOCK_ROUTE: context::ScopedMutex<Option<SelectedClockRoute>> =
    context::ScopedMutex::new(|context| context.clock_route.clone());

/// A unique UAC2 IAD must prove ownership before automatic selector changes.
/// No adjacency or globally repeated terminal IDs may establish this relation.
pub(super) fn owning_clock_graph(
    device: &Device<Context>,
    handle: &DeviceHandle<Context>,
    streaming: u8,
) -> Option<(u8, ClockGraph)> {
    let config = device.active_config_descriptor().ok()?;
    let raw = read_active_configuration_bytes(handle, &config)?;
    let functions = audio_functions(&raw);
    let mut owners = functions.iter().filter(|(_, ids)| ids.contains(&streaming));
    let (control, ids) = owners.next()?;
    if owners.next().is_some() {
        return None;
    }
    let controls: Vec<_> = config
        .interfaces()
        .flat_map(|i| i.descriptors())
        .filter(|d| {
            ids.contains(&d.interface_number())
                && d.class_code() == USB_CLASS_AUDIO
                && d.sub_class_code() == USB_SUBCLASS_AUDIOCONTROL
                && d.setting_number() == 0
                && d.protocol_code() == 0x20
        })
        .collect();
    if controls.len() != 1 || controls[0].interface_number() != *control {
        return None;
    }
    let bytes = audio_control_descriptors_from_config(&raw, *control);
    Some((*control, ClockGraph::parse(&bytes)))
}

/// Read-only discovery allows rate filtering to see sources reachable through
/// safe writable selector paths, without selecting one during enumeration.
/// Limit source probes independently of the pure graph's work budget.
pub(super) fn selectable_clock_ranges(
    device: &Device<Context>,
    handle: &DeviceHandle<Context>,
    streaming: u8,
    terminal: Option<u8>,
) -> Vec<SamplingFrequencySubrange> {
    let Some((control, graph)) = owning_clock_graph(device, handle, streaming) else {
        return Vec::new();
    };
    let Some(terminal) = terminal else {
        return Vec::new();
    };
    let mut reads = 0usize;
    let Ok(plans) = graph.enumerate_plans(terminal, |id| {
        reads += 1;
        if reads > 16 {
            return Err("clock selector read budget exhausted".into());
        }
        get_clock_selector_pin(handle, control, id)
    }) else {
        return Vec::new();
    };
    let mut sources = Vec::new();
    let mut ranges = Vec::new();
    for plan in plans {
        let Ok(choice) = prove_uac2_clock_choice(
            handle,
            &graph,
            &graph.choice_for_plan(control, terminal, &plan),
        ) else {
            continue;
        };
        let Ok(ratio) = uac2_clock_ratio(Some(&choice)) else {
            continue;
        };
        if sources.contains(&(plan.source_id, ratio)) {
            continue;
        }
        sources.push((plan.source_id, ratio));
        if sources.len() > 8 {
            break;
        }
        if let Ok((_, _, found)) =
            probe_clock_source(handle, control, plan.source_id, plan.source_controls)
        {
            if verify_uac2_clock_factors(handle, &choice).is_ok() {
                ranges.extend(project_wire_ranges(ratio, found));
            }
        }
    }
    ranges
}

/// Actual CUR/RANGE evidence is required even when validity is unreported.
/// This probe never changes the source frequency or selector route.
fn probe_clock_source(
    handle: &DeviceHandle<Context>,
    control: u8,
    source: u8,
    controls: u32,
) -> Result<
    (
        crate::clock_resolution::ClockValidity,
        u32,
        Vec<SamplingFrequencySubrange>,
    ),
    String,
> {
    if !matches!(controls & 3, 1 | 3) {
        return Err(format!("clock {source} sampling frequency is not readable"));
    }
    let validity = crate::clock_resolution::clock_validity(controls, || {
        get_clock_validity(handle, control, source)
    })?;
    let current = get_sampling_frequency(handle, control, source)?;
    if current == 0 {
        return Err(format!("clock {source} returned zero frequency"));
    }
    let ranges = get_uac2_sampling_frequency_ranges(handle, control, source)?;
    if ranges.is_empty()
        || ranges.iter().any(|range| {
            range.min == 0 || range.max < range.min || (range.res == 0 && range.min != range.max)
        })
        || !sampling_frequency_ranges_support_rate(&ranges, current)
    {
        return Err(format!(
            "clock {source} current frequency is outside its ranges"
        ));
    }
    Ok((validity, current, ranges))
}

struct UsbClockPlanIo<'a> {
    handle: &'a DeviceHandle<Context>,
    control: u8,
    rate: u32,
    allow_program: bool,
}
impl crate::clock_resolution::ClockPlanIo for UsbClockPlanIo<'_> {
    fn read_pin(&mut self, selector: u8) -> Result<u8, String> {
        get_clock_selector_pin(self.handle, self.control, selector)
    }
    fn write_pin(&mut self, selector: u8, pin: u8) -> Result<(), String> {
        if settings().has(crate::Quirk::SkipClockSelectorWrites) {
            let current = get_clock_selector_pin(self.handle, self.control, selector)?;
            if !selector_write_required(true, current, pin)? {
                return Ok(());
            }
        }
        if pin == 0 {
            return Err("clock selector pins are one-based".into());
        }
        let n = itf_timed_write_control(
            self.handle,
            USB_DIR_OUT | USB_TYPE_CLASS | USB_RECIP_INTERFACE,
            UAC2_REQUEST_SET_CUR,
            UAC2_CLOCK_SELECTOR_CONTROL,
            u16::from(self.control) | (u16::from(selector) << 8),
            &[pin],
            Duration::from_millis(500),
        )
        .map_err(|e| format!("Clock Selector SET_CUR failed: {e}"))?;
        if n != 1 {
            return Err(format!(
                "Clock Selector SET_CUR transferred {n} bytes, expected 1"
            ));
        }
        Ok(())
    }
    fn validate_source(&mut self, source: u8, controls: u32) -> Result<(), String> {
        let (validity, current, ranges) =
            probe_clock_source(self.handle, self.control, source, controls)?;
        if !sampling_frequency_ranges_support_rate(&ranges, self.rate) {
            return Err(format!(
                "clock source {source} does not support {} Hz",
                self.rate
            ));
        }
        if validity == crate::clock_resolution::ClockValidity::Unreported {
            if current != self.rate {
                if !self.allow_program || controls & 3 != 3 {
                    return Err(format!("clock {source} has unreported validity and its rate is not verified at {} Hz", self.rate));
                }
                route_frequency_program_refusal(swap_base_rates(), true)?;
                // This is reached only after the complete selector path and
                // session ownership have been checked. Never infer validity
                // from an unsupported CLOCK_VALID request.
                set_sampling_frequency(self.handle, self.control, source, self.rate)?;
                thread::sleep(Duration::from_millis(settings().settle_delay_ms()));
            }
            if get_sampling_frequency(self.handle, self.control, source)? != self.rate {
                return Err(format!(
                    "clock {source} with unreported validity failed exact frequency readback"
                ));
            }
            log_info!(
                "[USB] Clock {source}: validity unreported; exact {} Hz frequency verified",
                self.rate
            );
        }
        Ok(())
    }
}

/// Called only with streaming alternates at zero and no transfers. Conservative
/// legacy fallback remains available when strict topology cannot be proven.
pub(super) fn select_requested_clock_route(
    claimed: &ClaimedHandle,
    candidate: &IsoStreamCandidate,
    rate: u32,
) -> Result<(), String> {
    let implicit = candidate.implicit_feedback.is_some();
    let device = claimed.handle.device();
    let Some((control, graph)) =
        owning_clock_graph(&device, &claimed.handle, candidate.interface_number)
    else {
        return Ok(());
    };
    let Some(terminal) = candidate.terminal_link else {
        return Ok(());
    };
    // Ordinary implicit pairs retain their original no-mutation fast path.
    // Only a descriptor branch containing a multiplier needs stricter proof.
    if implicit && !graph.terminal_may_use_multiplier(terminal) {
        return Ok(());
    }
    // A malformed or unknown multiplier may not be erased by a first-source
    // fallback when strict enumeration has no usable path.
    let current_multiplier = match graph.resolve_terminal_clock(terminal, |id| {
        get_clock_selector_pin(&claimed.handle, control, id)
    }) {
        Ok(resolved) => resolved
            .hops
            .iter()
            .any(|h| matches!(h.kind, ClockHopKind::Multiplier)),
        Err(_) => graph.terminal_may_use_multiplier(terminal),
    };
    if implicit && !current_multiplier {
        return Ok(());
    }
    claimed.ensure_interface_claimed(control)?;
    let mut reads = 0usize;
    let Ok(plans) = graph.enumerate_plans(terminal, |id| {
        reads += 1;
        if reads > 16 {
            return Err("clock selector read budget exhausted".into());
        }
        get_clock_selector_pin(&claimed.handle, control, id)
    }) else {
        return if current_multiplier {
            Err("no exact readable multiplier clock plan".into())
        } else {
            Ok(())
        };
    };
    // Multiplier paths own source-rate mutation here, under the complete
    // function claim. The later generic apply only verifies terminal cadence.
    let mut multiplier_seen = false;
    for plan in plans.iter().take(8) {
        let raw = graph.choice_for_plan(control, terminal, plan);
        if !has_multiplier(Some(&raw)) {
            if implicit {
                continue;
            }
            let mut io = UsbClockPlanIo {
                handle: &claimed.handle,
                control,
                rate,
                allow_program: false,
            };
            let Ok((validity, current, ranges)) = probe_clock_source(
                &claimed.handle,
                control,
                plan.source_id,
                plan.source_controls,
            ) else {
                continue;
            };
            if !sampling_frequency_ranges_support_rate(&ranges, rate) {
                continue;
            }
            let needs_program =
                validity == crate::clock_resolution::ClockValidity::Unreported && current != rate;
            let owns_idle_function = if needs_program {
                stop_complete_capture_clock_function(claimed, candidate.interface_number)?
            } else if plan.selectors.iter().any(|pin| pin.original != pin.target) {
                stop_owned_clock_alternates(claimed, candidate.interface_number)?
            } else {
                true
            };
            if !owns_idle_function {
                // Never alter a clock shared with an unclaimed sibling interface.
                continue;
            }
            let frequency = needs_program.then_some(CaptureFrequency {
                source: plan.source_id,
                original: Some(current),
                target: rate,
                swapped: false,
            });
            // Retain recovery before selectors or a frequency SET can reach the
            // device. A failed rollback must prevent trying another source.
            *SELECTED_CLOCK_ROUTE.lock() = Some(SelectedClockRoute {
                fd: claimed.device_fd,
                control,
                streaming: candidate.interface_number,
                plan: plan.clone(),
                choice: frequency.map(|_| raw.clone()),
                frequency,
            });
            let outcome = if let Some(frequency) = frequency {
                let mut frequency_io = CaptureClockIo {
                    usb: UsbClockPlanIo {
                        handle: &claimed.handle,
                        control,
                        rate,
                        allow_program: true,
                    },
                    expected_frequency: Some(current),
                    capture_gate: false,
                    program_attempted: false,
                    factors: None,
                    route: plan,
                    swap: false,
                };
                apply_playback_frequency_plan(&mut frequency_io, plan, frequency)
            } else {
                io.allow_program = false;
                plan.apply(&mut io)
            };
            match outcome {
                Ok(()) => {
                    let exact = graph
                        .resolve_terminal_clock(terminal, |id| {
                            get_clock_selector_pin(&claimed.handle, control, id)
                        })
                        .is_ok_and(|resolved| {
                            resolved.clock_id == plan.source_id && resolved.path == plan.path
                        });
                    *SELECTED_CLOCK_ROUTE.lock() = Some(SelectedClockRoute {
                        fd: claimed.device_fd,
                        control,
                        streaming: candidate.interface_number,
                        plan: plan.clone(),
                        choice: frequency.map(|_| raw.clone()),
                        frequency,
                    });
                    if !exact {
                        restore_requested_clock_route(claimed)?;
                        return Err(
                            "clock route changed immediately after selector transaction".into()
                        );
                    }
                    return Ok(());
                }
                Err(error) if !error.rollback_errors.is_empty() => return Err(error.to_string()),
                Err(error) => {
                    *SELECTED_CLOCK_ROUTE.lock() = None;
                    log_warn!("[USB] Rejected clock path: {error}");
                }
            }
            continue;
        }
        multiplier_seen = true;
        if implicit && plan.selectors.iter().any(|p| p.original != p.target) {
            continue;
        }
        let Ok(choice) = prove_uac2_clock_choice(&claimed.handle, &graph, &raw) else {
            continue;
        };
        let Some(source_rate) = uac2_clock_ratio(Some(&choice))?.source_rate(rate) else {
            continue;
        };
        let Ok(original) = get_sampling_frequency(&claimed.handle, control, plan.source_id) else {
            continue;
        };
        if original == 0 || !matches!(plan.source_controls & 3, 1 | 3) {
            continue;
        }
        let mutation = capture_clock_mutates(plan, original, source_rate);
        if mutation {
            let Ok(ranges) =
                get_uac2_sampling_frequency_ranges(&claimed.handle, control, plan.source_id)
            else {
                continue;
            };
            if !capture_ranges_serve(&ranges, source_rate)
                || !capture_ranges_serve(&ranges, original)
            {
                continue;
            }
            if !stop_complete_capture_clock_function(claimed, candidate.interface_number)? {
                continue;
            }
        }
        let frequency = CaptureFrequency {
            source: plan.source_id,
            original: Some(original),
            target: source_rate,
            swapped: false,
        };
        let mut io = CaptureClockIo {
            usb: UsbClockPlanIo {
                handle: &claimed.handle,
                control,
                rate: source_rate,
                allow_program: mutation,
            },
            expected_frequency: Some(original),
            capture_gate: false,
            program_attempted: false,
            factors: Some(&choice),
            route: plan,
            swap: false,
        };
        verify_uac2_clock_factors(&claimed.handle, &choice)?;
        if mutation {
            *SELECTED_CLOCK_ROUTE.lock() = Some(SelectedClockRoute {
                fd: claimed.device_fd,
                control,
                streaming: candidate.interface_number,
                plan: plan.clone(),
                choice: Some(choice.clone()),
                frequency: Some(frequency),
            });
        }
        let outcome = plan.apply(&mut io);
        let factors = verify_uac2_clock_factors(&claimed.handle, &choice);
        if factors.is_err() {
            return Err(
                "multiplier factors changed during clock selection; preserving external state"
                    .into(),
            );
        }
        match outcome {
            Ok(()) => {
                *SELECTED_CLOCK_ROUTE.lock() = Some(SelectedClockRoute {
                    fd: claimed.device_fd,
                    control,
                    streaming: candidate.interface_number,
                    plan: plan.clone(),
                    choice: Some(choice),
                    frequency: Some(frequency),
                });
                let exact = graph
                    .resolve_terminal_clock(terminal, |id| {
                        get_clock_selector_pin(&claimed.handle, control, id)
                    })
                    .is_ok_and(|r| r.clock_id == plan.source_id && r.path == plan.path);
                if !exact {
                    restore_requested_clock_route(claimed)?;
                    return Err("multiplier route drifted after selection".into());
                }
                return Ok(());
            }
            Err(error) => {
                let restored = if io.program_attempted {
                    restore_capture_frequency(&mut io, frequency)
                } else {
                    Ok(())
                };
                if !error.rollback_errors.is_empty() || restored.is_err() {
                    return Err(format!(
                        "multiplier clock transaction: {error}; frequency rollback: {restored:?}"
                    ));
                }
                if mutation {
                    *SELECTED_CLOCK_ROUTE.lock() = None;
                }
            }
        }
    }
    if multiplier_seen || current_multiplier {
        // A readable alternate cannot turn the currently unresolved multiplier
        // route into a legacy identity route.
        let current = graph
            .resolve_terminal_clock(terminal, |id| {
                get_clock_selector_pin(&claimed.handle, control, id)
            })
            .map_err(|e| e.to_string())?;
        if current
            .hops
            .iter()
            .any(|h| matches!(h.kind, ClockHopKind::Multiplier))
        {
            let choice = ClockChoice {
                control_interface: control,
                source_id: current.clock_id,
                path: current.hops,
                resolution: crate::clock_resolution::ClockResolution::Resolved,
            };
            let proven = prove_uac2_clock_choice(&claimed.handle, &graph, &choice)?;
            let clock = AudioControlClock {
                interface_number: control,
                clock_id: proven.source_id,
            };
            // Preserve a proven current cadence for NearestSupported fallback.
            // Exact policy is enforced by the caller comparing returned wire Hz.
            get_wire_frequency(&claimed.handle, clock, Some(&proven))?;
            let controls = uac2_source_controls(&claimed.handle, control, proven.source_id)
                .ok_or("missing multiplier source controls")?;
            crate::clock_resolution::clock_validity(controls, || {
                get_clock_validity(&claimed.handle, control, proven.source_id)
            })?;
            if let Some(plan) = plans.iter().find(|p| {
                p.source_id == proven.source_id
                    && p.path == current.path
                    && p.selectors.iter().all(|s| s.original == s.target)
            }) {
                let source = get_sampling_frequency(&claimed.handle, control, proven.source_id)?;
                verify_uac2_clock_factors(&claimed.handle, &proven)?;
                *SELECTED_CLOCK_ROUTE.lock() = Some(SelectedClockRoute {
                    fd: claimed.device_fd,
                    control,
                    streaming: candidate.interface_number,
                    plan: plan.clone(),
                    frequency: Some(CaptureFrequency {
                        source: proven.source_id,
                        original: Some(source),
                        target: source,
                        swapped: false,
                    }),
                    choice: Some(proven),
                });
            }
        }
    }
    Ok(())
}

/// A standalone capture owns its own snapshot; never borrow the pending
/// playback negotiation slot, even when both sessions use the same FD.
#[derive(Clone)]
pub(super) struct CaptureClockRoute {
    control: u8,
    streaming: u8,
    plan: crate::clock_resolution::ClockPlan,
    frequency: CaptureFrequency,
    choice: ClockChoice,
    /// The transaction sent the source its SET (an acknowledged one).
    programmed: bool,
}
impl CaptureClockRoute {
    pub(super) fn expected_active_source(&self) -> (&ClockChoice, u32) {
        (&self.choice, self.frequency.target)
    }
    /// Whether this transaction sent the source an acknowledged SET, so the
    /// activation's rate gate counts the SET as attempted (CAP2-2).
    pub(super) fn programmed(&self) -> bool {
        self.programmed
    }
}
#[derive(Clone, Copy)]
struct CaptureFrequency {
    source: u8,
    /// The source's GET_CUR before the transaction. `None` when it failed or
    /// read 0 and the host's opt-outs admitted the capture anyway (CAP2-2):
    /// there is no original to hand back and no drift to check.
    original: Option<u32>,
    target: u32,
    /// The target went through the SWAP_RATES writer (clock.c:612-613): no
    /// read-back says what the clock runs at, so hand-back writes the raw
    /// `original` back without comparing read-backs.
    swapped: bool,
}
trait CaptureFrequencyIo {
    fn read_frequency(&mut self, source: u8) -> Result<u32, String>;
    fn write_frequency(&mut self, source: u8, rate: u32) -> Result<(), String>;
}
struct CaptureClockIo<'a> {
    usb: UsbClockPlanIo<'a>,
    /// The original the source must still read; `None` for an unreadable
    /// original (CAP2-2).
    expected_frequency: Option<u32>,
    program_attempted: bool,
    /// A standalone capture transaction (CAP2-2): its read-back and Clock
    /// Validity go through the rate gate. A playback route transaction keeps
    /// requiring an exact read-back and a valid clock; the stream open then
    /// gates the rate itself.
    capture_gate: bool,
    factors: Option<&'a ClockChoice>,
    route: &'a crate::clock_resolution::ClockPlan,
    /// A capture transaction on a SWAP_RATES device: the source is always
    /// programmed, once, through the swapping writer, and no raw read-back is
    /// compared with the request (`program_swap_source`).
    swap: bool,
}
impl CaptureFrequencyIo for CaptureClockIo<'_> {
    fn read_frequency(&mut self, source: u8) -> Result<u32, String> {
        if let Some(choice) = self.factors {
            verify_uac2_clock_factors(self.usb.handle, choice)?;
        }
        get_sampling_frequency(self.usb.handle, self.usb.control, source)
    }
    /// `rate` is a raw register value: an original GET_CUR read, a target
    /// the transaction proves by an exact raw GET_CUR, or a wire value
    /// `SwapSourceIo` computed. It is written as is, so a restore puts back
    /// exactly what was read (final review, item 1).
    fn write_frequency(&mut self, source: u8, rate: u32) -> Result<(), String> {
        if let Some(choice) = self.factors {
            verify_uac2_clock_factors(self.usb.handle, choice)?;
        }
        set_sampling_frequency_raw(self.usb.handle, self.usb.control, source, rate)?;
        thread::sleep(Duration::from_millis(settings().settle_delay_ms()));
        Ok(())
    }
}
impl crate::clock_resolution::ClockPlanIo for CaptureClockIo<'_> {
    fn read_pin(&mut self, selector: u8) -> Result<u8, String> {
        crate::clock_resolution::ClockPlanIo::read_pin(&mut self.usb, selector)
    }
    fn write_pin(&mut self, selector: u8, pin: u8) -> Result<(), String> {
        if let Some(choice) = self.factors {
            verify_uac2_clock_factors(self.usb.handle, choice)?;
        }
        if let Some(saved) = self.route.selectors.iter().find(|p| p.selector == selector) {
            let actual = get_clock_selector_pin(self.usb.handle, self.usb.control, selector)?;
            if actual != saved.original && actual != saved.target {
                return Err("selector drifted; preserving external change".into());
            }
        }
        crate::clock_resolution::ClockPlanIo::write_pin(&mut self.usb, selector, pin)
    }
    fn validate_source(&mut self, source: u8, controls: u32) -> Result<(), String> {
        // A working exact current route needs no RANGE request. Any mutation,
        // including a selector-only alternative, retains the strict RANGE proof.
        if !matches!(controls & 3, 1 | 3) {
            return Err("capture clock frequency is not readable".into());
        }
        if self.usb.allow_program {
            let ranges =
                get_uac2_sampling_frequency_ranges(self.usb.handle, self.usb.control, source)?;
            if !capture_ranges_serve(&ranges, self.usb.rate)
                || self
                    .expected_frequency
                    .is_some_and(|original| !capture_ranges_serve(&ranges, original))
            {
                return Err("capture clock does not support the exact requested rate".into());
            }
        }
        if self.swap {
            // A SWAP_RATES transaction always has a readable original
            // (`select_capture_clock_route`), which it hands back raw.
            let before = self.read_frequency(source)?;
            if Some(before) != self.expected_frequency {
                return Err("capture source frequency drifted before programming".into());
            }
            // SWAP_RATES: one swapped SET whatever the raw GET_CUR reads, no
            // read-back proof (clock.c:612-613, 672-677); validity is still
            // checked after programming, as Linux does (clock.c:692-694).
            let (allow, rate) = (self.usb.allow_program, self.usb.rate);
            self.program_attempted = allow && controls & 3 == 3;
            program_swap_route_source(self, source, controls, allow, rate)?;
            // With ALSA's single-rate exception, as on playback (CLK2-1).
            return match capture_clock_validity(
                capture_source_facts(self.usb.handle, self.usb.control, source, controls),
                self.factors,
                || get_uac2_sampling_frequency_ranges(self.usb.handle, self.usb.control, source),
                || get_programmed_clock_validity(self.usb.handle, self.usb.control, source),
            )? {
                true => Ok(()),
                false => Err("clock source reports invalid".into()),
            };
        }
        let (allow, rate, original) = (
            self.usb.allow_program,
            self.usb.rate,
            self.expected_frequency,
        );
        let gate = self.capture_gate.then(|| {
            (
                has_multiplier(self.factors),
                has_pass_through_multiplier(self.factors),
            )
        });
        // The activation gates the rate again once the alternate is live
        // (`configure_capture_endpoint_guarded`) and owns `rate_verified`.
        capture_source_step(self, source, controls, allow, rate, original, gate)?;
        Ok(())
    }
}

/// The source operations of a capture route transaction's frequency step.
trait CaptureSourceIo: CaptureFrequencyIo {
    /// Clock Validity after the rate is in place (`capture_clock_validity`):
    /// `Ok(false)` is a FALSE reading.
    fn validity(&mut self, source: u8, controls: u32, programmed: bool) -> Result<bool, String>;
    /// A SET is about to be sent: the hand-back must restore the frequency.
    fn note_program_attempt(&mut self);
}

impl CaptureSourceIo for CaptureClockIo<'_> {
    fn validity(&mut self, source: u8, controls: u32, programmed: bool) -> Result<bool, String> {
        // With ALSA's single-rate exception, as on playback (CLK2-1).
        capture_clock_validity(
            capture_source_facts(self.usb.handle, self.usb.control, source, controls),
            self.factors,
            || get_uac2_sampling_frequency_ranges(self.usb.handle, self.usb.control, source),
            || {
                if programmed {
                    get_programmed_clock_validity(self.usb.handle, self.usb.control, source)
                } else {
                    get_clock_validity(self.usb.handle, self.usb.control, source)
                }
            },
        )
    }
    fn note_program_attempt(&mut self) {
        self.program_attempted = true;
    }
}

/// The frequency step of a (non-SWAP_RATES) capture route transaction.
///
/// With a readable `original`, the source must still read it (drift
/// check), and is SET only when it differs from `rate`, as Linux skips the
/// SET when the current rate equals the request (clock.c:654-660). With
/// none (CAP2-2: GET_CUR failed or read 0, admitted only where the host's
/// opt-outs admit an unusable read-back), there is nothing to compare and
/// the source is always SET, as Linux, whose failed GET_CUR returns 0
/// (clock.c:542-546), then sends the SET (clock.c:654-660).
///
/// The read-back and the Clock Validity reading then go through the rate
/// gate (`capture_stream::v2v3_capture_rate_admission`), as on playback: an
/// exact read-back is verified; an acknowledged SET with an unusable
/// read-back, or a FALSE validity, is rate-unverified only under the
/// host's opt-outs; a positive mismatch refuses. `Ok(true)` is verified.
///
/// `gate` is `Some(multiplied)` for a capture transaction. `None` (a
/// playback route transaction, which always has an original) keeps the
/// strict rule: an exact read-back and a valid clock, or an error.
fn capture_source_step(
    io: &mut impl CaptureSourceIo,
    source: u8,
    controls: u32,
    allow_program: bool,
    rate: u32,
    original: Option<u32>,
    gate: Option<(bool, bool)>,
) -> Result<bool, String> {
    let before = match original {
        Some(original) => {
            let before = io.read_frequency(source)?;
            if before != original {
                return Err("capture source frequency drifted before programming".into());
            }
            Some(before)
        }
        None => None,
    };
    let programmed = before != Some(rate);
    if programmed {
        if !allow_program || controls & 3 != 3 {
            return Err("capture clock frequency is not writable at the requested rate".into());
        }
        route_frequency_program_refusal(swap_base_rates(), true)?;
        io.note_program_attempt();
        io.write_frequency(source, rate)?;
    }
    let Some((multiplied, pass_through)) = gate else {
        if io.read_frequency(source)? != rate {
            return Err("capture clock frequency readback did not match".into());
        }
        return match io.validity(source, controls, programmed)? {
            true => Ok(true),
            false => Err("clock source reports invalid".into()),
        };
    };
    let reported = io.read_frequency(source).ok().filter(|rate| *rate > 0);
    let valid = io.validity(source, controls, programmed)?;
    let verified =
        super::capture_stream::v2v3_capture_rate_admission(rate, reported, programmed, !valid, multiplied, pass_through)
            .map_err(|_| match reported {
                Some(reported) if reported != rate => {
                    format!("capture clock frequency readback {reported} Hz did not match {rate} Hz")
                }
                _ if !valid => "clock source reports invalid".to_string(),
                _ => format!(
                    "capture clock frequency read-back is unusable ({reported:?}) after {}; an unverified capture rate needs requireVerifiedRate = false, AllowUnusableAfterSuccessfulSet or SkipClockValidation",
                    if programmed { "the SET" } else { "no SET" }
                ),
            })?;
    if !verified {
        log_warn!(
            "[USB] Capture clock source {source}: {rate} Hz read back as {reported:?}, Clock Validity {}; admitted rate-unverified by the host's opt-outs",
            if valid { "valid" } else { "FALSE" }
        );
    }
    Ok(verified)
}
fn capture_clock_mutates(
    plan: &crate::clock_resolution::ClockPlan,
    current: u32,
    requested: u32,
) -> bool {
    current != requested || plan.selectors.iter().any(|pin| pin.original != pin.target)
}
pub(super) fn capture_ranges_serve(ranges: &[SamplingFrequencySubrange], rate: u32) -> bool {
    !ranges.is_empty()
        && !ranges.iter().any(|range| {
            range.min == 0 || range.max < range.min || (range.res == 0 && range.min != range.max)
        })
        && sampling_frequency_ranges_support_rate(ranges, rate)
}
fn restore_capture_frequency(
    io: &mut impl CaptureFrequencyIo,
    saved: CaptureFrequency,
) -> Result<(), String> {
    let Some(original) = saved.original else {
        // CAP2-2: the original could not be read, so there is nothing to
        // hand back and no drift to compare; the source keeps the rate the
        // transaction set, as Linux never restores a rate.
        return Ok(());
    };
    if saved.swapped {
        // After a swapped SET no read-back says what the clock runs at, so
        // there is no drift to compare: the raw original goes back as read.
        return restore_swap_source(
            &mut FrequencyAsSwapSource {
                io,
                source: saved.source,
            },
            original,
        );
    }
    if original == saved.target {
        return Ok(());
    }
    let actual = io.read_frequency(saved.source)?;
    if actual == original {
        return Ok(());
    }
    if actual != saved.target {
        return Err("capture frequency drifted; preserving external change".into());
    }
    io.write_frequency(saved.source, original)?;
    if io.read_frequency(saved.source)? != original {
        return Err("capture original frequency did not verify".into());
    }
    Ok(())
}
/// The frequency step of a capture route transaction on a SWAP_RATES device
/// (`CaptureClockIo::swap`): a writable source (bmControls D1..0 = 0b11,
/// UAC2 §4.7.2.1) takes one swapped SET (`program_swap_source`), whatever
/// its raw GET_CUR reads.
fn program_swap_route_source(
    io: &mut impl CaptureFrequencyIo,
    source: u8,
    controls: u32,
    allow_program: bool,
    rate: u32,
) -> Result<(), String> {
    if !allow_program || controls & 3 != 3 {
        return Err("capture clock frequency is not writable at the requested rate".into());
    }
    program_swap_source(&mut FrequencyAsSwapSource { io, source }, rate)
}

/// A route transaction's frequency IO as one source's SAM_FREQ control.
/// `write_frequency` sends its value unchanged, so the wire value
/// `SwapSourceIo` computes goes out as is.
struct FrequencyAsSwapSource<'a, T: CaptureFrequencyIo> {
    io: &'a mut T,
    source: u8,
}
impl<T: CaptureFrequencyIo> SwapSourceIo for FrequencyAsSwapSource<'_, T> {
    fn read_raw(&mut self) -> Result<u32, String> {
        self.io.read_frequency(self.source)
    }
    fn write_wire(&mut self, value: u32) -> Result<(), String> {
        self.io.write_frequency(self.source, value)
    }
}

/// ClockPlan rolls back pins after a failed source check. Restore a possibly
/// effective frequency SET as well, including short writes and readback errors.
fn apply_playback_frequency_plan(
    io: &mut (impl crate::clock_resolution::ClockPlanIo + CaptureFrequencyIo),
    plan: &crate::clock_resolution::ClockPlan,
    frequency: CaptureFrequency,
) -> Result<(), crate::clock_resolution::ClockPlanError> {
    plan.apply(io).map_err(|mut error| {
        if let Err(restore) = restore_capture_frequency(io, frequency) {
            error.rollback_errors.push(format!("frequency: {restore}"));
        }
        error
    })
}

fn restore_capture_transaction(
    io: &mut (impl crate::clock_resolution::ClockPlanIo + CaptureFrequencyIo),
    plan: &crate::clock_resolution::ClockPlan,
    frequency: CaptureFrequency,
) -> Result<(), String> {
    // Check every pin before touching frequency: an external route change owns
    // the resulting state and must not be silently repaired by capture Drop.
    for pin in &plan.selectors {
        if io.read_pin(pin.selector)? != pin.target {
            return Err("capture selector drifted; preserving external change".into());
        }
    }
    restore_capture_frequency(io, frequency)?;
    plan.restore(io).map_err(|error| error.to_string())
}

fn finish_capture_clock_admission(
    available: Result<bool, String>,
    saved: &mut Option<CaptureClockRoute>,
    restore: impl FnOnce(&CaptureClockRoute) -> Result<(), String>,
) -> Result<bool, String> {
    if matches!(available, Ok(true)) {
        return saved
            .as_ref()
            .map(|_| true)
            .ok_or_else(|| "missing selected capture clock snapshot".into());
    }
    let restored = saved
        .as_ref()
        .ok_or_else(|| "missing capture clock hand-back snapshot".to_string())
        .and_then(restore);
    if restored.is_ok() {
        *saved = None;
    }
    match (available, restored) {
        (Ok(false), Ok(())) => Ok(false),
        (Err(error), Ok(())) => Err(format!("{error}; capture clock route restored")),
        (Err(error), Err(restore_error)) => Err(format!(
            "{error}; capture clock restoration uncertain: {restore_error}"
        )),
        (Ok(false), Err(restore_error)) => Err(format!(
            "capture alternate unavailable; capture clock restoration uncertain: {restore_error}"
        )),
        (Ok(true), _) => unreachable!(),
    }
}

/// The current rate of a capture source before its owner programs it: the
/// hand-back original and the drift check of a route transaction, or of a
/// duplex attachment.
///
/// CAP2-2: Linux only warns on a failed or zero GET_CUR
/// (references/linux/sound/usb/clock.c:542-546) and goes on to SET the rate
/// (clock.c:654-660). A source whose GET_CUR fails or reads 0 gives
/// `Ok(None)` where `unverified_admitted` (the host's read-back opt-outs,
/// `Settings::allow_unusable_clock_readback`, as for playback), so the owner
/// runs without an original to hand back or drift-check, and the rate gate
/// decides on the read-back after the SET. Without the opt-outs it refuses.
pub(super) fn capture_source_original(
    source: u8,
    reading: Result<u32, String>,
    unverified_admitted: bool,
) -> Result<Option<u32>, String> {
    let why = match reading {
        Ok(rate) if rate > 0 => return Ok(Some(rate)),
        Ok(_) => "reads 0 Hz".to_string(),
        Err(error) => format!("cannot be read ({error})"),
    };
    if unverified_admitted {
        log_warn!(
            "[USB] Capture clock source {source} rate {why}; continuing without an original to hand back, rate-unverified unless the read-back after the SET is exact"
        );
        return Ok(None);
    }
    Err(format!(
        "capture clock source {source} rate {why}; UAC 2.0 and 3.0 capture need it read back exactly unless the host opts out (requireVerifiedRate = false, AllowUnusableAfterSuccessfulSet or SkipClockValidation)"
    ))
}

/// Whether the host's opt-outs admit an acknowledged SET with an unusable
/// read-back on a UAC2 capture clock (`Settings::allow_unusable_clock_readback`,
/// the playback rule); never for a multiplied clock or under
/// `Quirk::RequireVerifiedRate`.
pub(super) fn capture_unverified_rate_admitted(multiplied: bool) -> bool {
    settings().allow_unusable_clock_readback(false, true, true, None, multiplied, false)
}

/// Prefer the current exact route, then bounded writable alternatives. The
/// caller retains even an uncertain transaction until capture ownership ends.
pub(super) fn select_capture_clock_route(
    claimed: &ClaimedHandle,
    streaming: u8,
    alternate: u8,
    terminal: u8,
    control: u8,
    rate: u32,
    saved: &mut Option<CaptureClockRoute>,
) -> Result<bool, String> {
    let device = claimed.handle.device();
    let (owner, graph) = owning_clock_graph(&device, &claimed.handle, streaming)
        .ok_or("capture clock fallback requires a unique active UAC2 function")?;
    if owner != control {
        return Err("capture clock owner changed".into());
    }
    let mut reads = 0;
    let plans = graph.enumerate_plans(terminal, |id| {
        reads += 1;
        if reads > 16 {
            return Err("capture selector read budget exhausted".into());
        }
        get_clock_selector_pin(&claimed.handle, control, id)
    })?;
    let mut last = "no capture source serves the exact requested rate".to_string();
    // SWAP_RATES (NUX NAI-24, SourceBacked): the source is programmed once
    // through the swapping writer and no raw read-back is compared
    // (references/linux/sound/usb/clock.c:612-613, 672-677), so the stream
    // opens rate-unverified. A multiplied clock needs exact live evidence,
    // which such a device cannot give: that path is not taken.
    let swap = swap_base_rates();
    for plan in plans.into_iter().take(8) {
        let Ok(choice) = prove_uac2_clock_choice(
            &claimed.handle,
            &graph,
            &graph.choice_for_plan(control, terminal, &plan),
        ) else {
            continue;
        };
        if swap && has_multiplier(Some(&choice)) {
            last = "SWAP_RATES device: a multiplied capture clock cannot be verified".into();
            continue;
        }
        let Some(source_rate) = uac2_clock_ratio(Some(&choice))?.source_rate(rate) else {
            continue;
        };
        if !matches!(plan.source_controls & 3, 1 | 3) {
            continue;
        }
        // CAP2-2: an unreadable original is admitted only under the host's
        // opt-outs, and never on a SWAP_RATES device, whose hand-back must
        // write the raw original back.
        let original = match capture_source_original(
            plan.source_id,
            get_sampling_frequency(&claimed.handle, control, plan.source_id),
            !swap && capture_unverified_rate_admitted(has_multiplier(Some(&choice))),
        ) {
            Ok(original) => original,
            Err(reason) => {
                last = reason;
                continue;
            }
        };
        // On a SWAP_RATES device a raw GET_CUR equal to the request proves
        // nothing, so the source is always programmed; nor does an
        // unreadable original.
        let mutation = swap
            || original.map_or(true, |original| {
                capture_clock_mutates(&plan, original, source_rate)
            });
        if mutation {
            let Ok(ranges) =
                get_uac2_sampling_frequency_ranges(&claimed.handle, control, plan.source_id)
            else {
                continue;
            };
            if !capture_ranges_serve(&ranges, source_rate)
                || original.is_some_and(|original| !capture_ranges_serve(&ranges, original))
            {
                continue;
            }
            if !stop_complete_capture_clock_function(claimed, streaming)? {
                // Say why, rather than "no capture source serves the exact
                // requested rate" (CAP2-1).
                last = CAPTURE_FUNCTION_NOT_OWNED.into();
                continue;
            }
        }
        let frequency = CaptureFrequency {
            source: plan.source_id,
            original,
            target: source_rate,
            swapped: swap,
        };
        let mut io = CaptureClockIo {
            usb: UsbClockPlanIo {
                handle: &claimed.handle,
                control,
                rate: source_rate,
                allow_program: mutation,
            },
            expected_frequency: original,
            program_attempted: false,
            capture_gate: true,
            factors: Some(&choice),
            route: &plan,
            swap,
        };
        *saved = Some(CaptureClockRoute {
            control,
            streaming,
            plan: plan.clone(),
            frequency,
            choice: choice.clone(),
            programmed: false,
        });
        verify_uac2_clock_factors(&claimed.handle, &choice)?;
        let outcome = plan.apply(&mut io);
        if let Some(saved) = saved.as_mut() {
            saved.programmed = io.program_attempted;
        }
        verify_uac2_clock_factors(&claimed.handle, &choice)?;
        match outcome {
            Ok(()) => {
                let resolved = graph
                    .resolve_terminal_clock(terminal, |id| {
                        get_clock_selector_pin(&claimed.handle, control, id)
                    })
                    .map_err(|e| e.to_string())?;
                if resolved.clock_id != plan.source_id || resolved.path != plan.path {
                    return Err("capture clock route changed after selection".into());
                }
                // A valid bitmap rejection belongs to this AS alternate, not
                // to clock-plan search. Hand back before the caller tries its
                // next alternate, without forcing another selector route.
                return finish_capture_clock_admission(
                    claimed.alternate_is_available(streaming, alternate),
                    saved,
                    |route| restore_capture_clock_route(claimed, route),
                );
            }
            Err(error) => {
                // ClockPlan has already rolled its attempted pins back. Restore
                // the addressed source frequency before considering another path.
                let restored = if io.program_attempted {
                    restore_capture_frequency(&mut io, frequency)
                } else {
                    Ok(())
                };
                if !io.program_attempted {
                    if let Some(saved) = saved.as_mut() {
                        if let Some(original) = original {
                            saved.frequency.target = original;
                        }
                        // Nothing was sent: nothing to write back.
                        saved.frequency.swapped = false;
                    }
                }
                if !error.rollback_errors.is_empty() || restored.is_err() {
                    return Err(format!(
                        "capture clock transaction: {error}; frequency rollback: {restored:?}"
                    ));
                }
                *saved = None;
                last = error.to_string();
            }
        }
    }
    Err(last)
}
pub(super) fn stop_complete_capture_clock_function(
    claimed: &ClaimedHandle,
    streaming: u8,
) -> Result<bool, String> {
    let config = claimed
        .handle
        .device()
        .active_config_descriptor()
        .map_err(|e| e.to_string())?;
    let raw = read_active_configuration_bytes(&claimed.handle, &config)
        .ok_or("cannot re-read capture function")?;
    if !owns_complete_audio_function(
        &audio_functions(&raw),
        streaming,
        &claimed.claimed_interfaces,
    ) {
        return Ok(false);
    }
    stop_owned_clock_alternates(claimed, streaming)
}

/// Whether `claimed` holds every interface of the one UAC2 audio function
/// (IAD) that contains `streaming`, so no interface outside the session can
/// consume a clock the session changes.
pub(super) fn owns_complete_audio_function(
    functions: &[(u8, Vec<u8>)],
    streaming: u8,
    claimed: &[u8],
) -> bool {
    let mut owners = functions.iter().filter(|(_, ids)| ids.contains(&streaming));
    match (owners.next(), owners.next()) {
        (Some((_, ids)), None) => ids.iter().all(|id| claimed.contains(id)),
        _ => false,
    }
}

/// Why a capture clock change is refused when the session does not own the
/// whole audio function (CAP2-1). On Android a standalone capture session
/// claims the function's other card interfaces too (`capture_function_preflight`),
/// so this is reached only when one of them could not be claimed.
pub(super) const CAPTURE_FUNCTION_NOT_OWNED: &str =
    "capture clock change needs the whole audio function claimed: an interface sharing this clock is not owned by this session";
pub(super) fn restore_capture_clock_route(
    claimed: &ClaimedHandle,
    saved: &CaptureClockRoute,
) -> Result<(), String> {
    verify_uac2_clock_factors(&claimed.handle, &saved.choice)?;
    let mutation = saved.frequency.swapped
        || saved
            .frequency
            .original
            .is_some_and(|original| original != saved.frequency.target)
        || saved
            .plan
            .selectors
            .iter()
            .any(|pin| pin.original != pin.target);
    if !mutation {
        return Ok(());
    }
    if !stop_complete_capture_clock_function(claimed, saved.streaming)? {
        return Err("capture clock hand-back requires complete idle function ownership".into());
    }
    let mut io = CaptureClockIo {
        usb: UsbClockPlanIo {
            handle: &claimed.handle,
            control: saved.control,
            rate: saved.frequency.target,
            allow_program: false,
        },
        expected_frequency: Some(saved.frequency.target),
        program_attempted: false,
        capture_gate: false,
        factors: Some(&saved.choice),
        route: &saved.plan,
        swap: false,
    };
    restore_capture_transaction(&mut io, &saved.plan, saved.frequency)?;
    verify_uac2_clock_factors(&claimed.handle, &saved.choice)
}

/// A negotiated plan's selected pins must remain identical until open; never
/// silently repair drift on behalf of an old StreamFormat.
pub(super) fn verify_requested_clock_route(
    claimed: &ClaimedHandle,
    rate: u32,
) -> Result<(), String> {
    let selected = SELECTED_CLOCK_ROUTE.lock().clone();
    let Some(selected) = selected.filter(|r| r.fd == claimed.device_fd) else {
        return Ok(());
    };
    let rate = if let Some(choice) = selected.choice.as_ref() {
        verify_uac2_clock_factors(&claimed.handle, choice)?;
        let source = uac2_clock_ratio(Some(choice))?
            .source_rate(rate)
            .ok_or("requested rate is not exact at clock source")?;
        if get_sampling_frequency(&claimed.handle, selected.control, choice.source_id)? != source {
            return Err("negotiated multiplier source frequency drifted".into());
        }
        verify_uac2_clock_factors(&claimed.handle, choice)?;
        source
    } else {
        rate
    };
    let mut current = selected.plan;
    for pin in &mut current.selectors {
        pin.original = pin.target;
    }
    current
        .apply(&mut UsbClockPlanIo {
            handle: &claimed.handle,
            control: selected.control,
            rate,
            allow_program: false,
        })
        .map_err(|e| format!("negotiated clock route changed or became invalid: {e}"))
}

pub(super) fn requested_clock_route_active() -> bool {
    SELECTED_CLOCK_ROUTE.lock().is_some()
}

/// Restore the first saved selector state before renegotiation or hand-back.
/// Leave the slot populated on failure so a later safe hand-back can retry.
pub(super) fn restore_requested_clock_route(claimed: &ClaimedHandle) -> Result<(), String> {
    let mut slot = SELECTED_CLOCK_ROUTE.lock();
    let Some(selected) = slot.as_ref().filter(|r| r.fd == claimed.device_fd) else {
        return Ok(());
    };
    if let (Some(choice), Some(frequency)) = (&selected.choice, selected.frequency) {
        verify_uac2_clock_factors(&claimed.handle, choice)?;
        let mutation = capture_clock_mutates(
            &selected.plan,
            frequency.original.unwrap_or(frequency.target),
            frequency.target,
        );
        if mutation && !stop_complete_capture_clock_function(claimed, selected.streaming)? {
            return Err(
                "clock frequency hand-back requires complete idle function ownership".into(),
            );
        }
        let mut io = CaptureClockIo {
            usb: UsbClockPlanIo {
                handle: &claimed.handle,
                control: selected.control,
                rate: frequency.target,
                allow_program: false,
            },
            expected_frequency: Some(frequency.target),
            capture_gate: false,
            program_attempted: false,
            factors: Some(choice),
            route: &selected.plan,
            swap: false,
        };
        restore_capture_transaction(&mut io, &selected.plan, frequency)?;
        verify_uac2_clock_factors(&claimed.handle, choice)?;
        *slot = None;
        return Ok(());
    }
    if selected
        .plan
        .selectors
        .iter()
        .any(|pin| pin.original != pin.target)
        && !stop_owned_clock_alternates(claimed, selected.streaming)?
    {
        return Err("cannot restore clock route while a sibling interface is unowned".into());
    }
    selected
        .plan
        .restore(&mut UsbClockPlanIo {
            handle: &claimed.handle,
            control: selected.control,
            rate: 0,
            allow_program: false,
        })
        .map_err(|e| e.to_string())?;
    *slot = None;
    Ok(())
}

pub(super) fn finish_requested_clock_route() {
    let Some(device) = SESSION_STATE.lock().as_ref().map(|s| s.device.clone()) else {
        return;
    };
    if SELECTED_CLOCK_ROUTE
        .lock()
        .as_ref()
        .map_or(true, |r| r.fd != device.fd)
    {
        return;
    }
    match open_claimed_usb_handle(&device) {
        Ok(claimed) => {
            if let Err(error) = restore_requested_clock_route(&claimed) {
                log_warn!("[USB] Original clock selectors not restored: {error}");
            }
            cleanup_claimed_handle(claimed, None, false);
        }
        Err(error) => log_warn!("[USB] Cannot open clock route for hand-back: {error}"),
    }
    // Registration is ending, so never carry device-local IDs to a reused fd.
    *SELECTED_CLOCK_ROUTE.lock() = None;
}

/// Stop every streaming alternate in the proven function before changing its
/// clock tree. Missing ownership of even one sibling makes mutation unsafe.
fn stop_owned_clock_alternates(claimed: &ClaimedHandle, streaming: u8) -> Result<bool, String> {
    let device = claimed.handle.device();
    let config = device
        .active_config_descriptor()
        .map_err(|e| e.to_string())?;
    let Some(raw) = read_active_configuration_bytes(&claimed.handle, &config) else {
        return Ok(false);
    };
    let functions = audio_functions(&raw);
    let mut owners = functions.iter().filter(|(_, ids)| ids.contains(&streaming));
    let Some((_, ids)) = owners.next() else {
        return Ok(false);
    };
    if owners.next().is_some() {
        return Ok(false);
    }
    let siblings: HashSet<_> = config
        .interfaces()
        .flat_map(|i| i.descriptors())
        .filter(|d| {
            ids.contains(&d.interface_number())
                && d.class_code() == USB_CLASS_AUDIO
                && d.sub_class_code() == USB_SUBCLASS_AUDIOSTREAMING
        })
        .map(|d| d.interface_number())
        .collect();
    if siblings
        .iter()
        .any(|id| !claimed.claimed_interfaces.contains(id))
    {
        return Ok(false);
    }
    for sibling in siblings {
        claimed.set_alternate_setting(sibling, 0)?;
    }
    Ok(true)
}

// Preserve the clock planner and control results; only the exact ITF device
// models add the documented post-class-control delay, including error paths.
fn itf_timed_read_control(
    handle: &DeviceHandle<Context>,
    request_type: u8,
    request: u8,
    value: u16,
    index: u16,
    data: &mut [u8],
    timeout: Duration,
) -> rusb::Result<usize> {
    let result = handle.read_control(request_type, request, value, index, data, timeout);
    if request_type & 0x60 == USB_TYPE_CLASS {
        itf_class_control_delay(handle);
    }
    result
}
fn itf_timed_write_control(
    handle: &DeviceHandle<Context>,
    request_type: u8,
    request: u8,
    value: u16,
    index: u16,
    data: &[u8],
    timeout: Duration,
) -> rusb::Result<usize> {
    let result = handle.write_control(request_type, request, value, index, data, timeout);
    if request_type & 0x60 == USB_TYPE_CLASS {
        itf_class_control_delay(handle);
    }
    result
}

#[cfg(test)]
mod capture_clock_transaction_tests {
    use super::*;
    use crate::clock_resolution::{ClockPinPlan, ClockPlan, ClockPlanIo};

    struct Io {
        pin: u8,
        rate: u32,
        writes: Vec<&'static str>,
    }
    impl ClockPlanIo for Io {
        fn read_pin(&mut self, _: u8) -> Result<u8, String> {
            Ok(self.pin)
        }
        fn write_pin(&mut self, _: u8, pin: u8) -> Result<(), String> {
            self.writes.push("pin");
            self.pin = pin;
            Ok(())
        }
        fn validate_source(&mut self, _: u8, _: u32) -> Result<(), String> {
            Ok(())
        }
    }
    impl CaptureFrequencyIo for Io {
        fn read_frequency(&mut self, _: u8) -> Result<u32, String> {
            Ok(self.rate)
        }
        fn write_frequency(&mut self, _: u8, rate: u32) -> Result<(), String> {
            self.writes.push("rate");
            self.rate = rate;
            Ok(())
        }
    }
    fn plan() -> ClockPlan {
        ClockPlan {
            source_id: 9,
            source_controls: 7,
            path: vec![8, 9],
            selectors: vec![ClockPinPlan {
                selector: 8,
                original: 1,
                target: 2,
            }],
        }
    }
    fn frequency() -> CaptureFrequency {
        CaptureFrequency {
            source: 9,
            original: Some(44_100),
            target: 48_000,
            swapped: false,
        }
    }
    fn route() -> CaptureClockRoute {
        CaptureClockRoute {
            control: 0,
            streaming: 1,
            plan: plan(),
            frequency: frequency(),
            choice: ClockChoice {
                control_interface: 0,
                source_id: 9,
                path: vec![],
                resolution: crate::clock_resolution::ClockResolution::Resolved,
            },
            programmed: true,
        }
    }
    #[test]
    fn ordinary_playback_frequency_failure_restores_rate_and_blocks_uncertain_retry() {
        // Reuse the transaction IO, with source validation simulating a SET
        // that took effect before a short/error reply or failed readback.
        struct FailedSource {
            io: Io,
            drift: bool,
        }
        impl ClockPlanIo for FailedSource {
            fn read_pin(&mut self, id: u8) -> Result<u8, String> {
                self.io.read_pin(id)
            }
            fn write_pin(&mut self, id: u8, pin: u8) -> Result<(), String> {
                self.io.write_pin(id, pin)
            }
            fn validate_source(&mut self, source: u8, _: u32) -> Result<(), String> {
                self.io.write_frequency(source, 48_000)?;
                if self.drift {
                    self.io.rate = 96_000;
                }
                Err("frequency SET failed or readback did not verify".into())
            }
        }
        impl CaptureFrequencyIo for FailedSource {
            fn read_frequency(&mut self, source: u8) -> Result<u32, String> {
                self.io.read_frequency(source)
            }
            fn write_frequency(&mut self, source: u8, rate: u32) -> Result<(), String> {
                self.io.write_frequency(source, rate)
            }
        }
        for drift in [false, true] {
            let mut io = FailedSource {
                io: Io {
                    pin: 1,
                    rate: 44_100,
                    writes: vec![],
                },
                drift,
            };
            let error = apply_playback_frequency_plan(&mut io, &plan(), frequency()).unwrap_err();
            assert!(error.reason.contains("frequency SET"));
            assert_eq!(io.io.pin, 1);
            if drift {
                assert_eq!(io.io.rate, 96_000);
                assert!(!error.rollback_errors.is_empty());
                assert_eq!(io.io.writes, ["pin", "rate", "pin"]);
            } else {
                assert_eq!(io.io.rate, 44_100);
                assert!(error.rollback_errors.is_empty());
                assert_eq!(io.io.writes, ["pin", "rate", "pin", "rate"]);
            }
        }
    }
    #[test]
    fn ordinary_playback_frequency_hand_back_uses_saved_rate() {
        let mut io = Io {
            pin: 2,
            rate: 48_000,
            writes: vec![],
        };
        restore_capture_transaction(&mut io, &plan(), frequency()).unwrap();
        assert_eq!((io.pin, io.rate), (1, 44_100));
        assert_eq!(io.writes, ["rate", "pin"]);
    }
    #[test]
    fn available_capture_alternate_keeps_selected_clock_snapshot() {
        let mut saved = Some(route());
        assert_eq!(
            finish_capture_clock_admission(Ok(true), &mut saved, |_| {
                panic!("available alternate must keep its selected clock")
            }),
            Ok(true)
        );
        let (choice, source_rate) = saved.as_ref().unwrap().expected_active_source();
        assert_eq!((choice.source_id, source_rate), (9, 48_000));
    }
    #[test]
    fn unavailable_capture_alternate_restores_before_returning_false() {
        let mut saved = Some(route());
        let mut io = Io {
            pin: 2,
            rate: 48_000,
            writes: vec![],
        };
        assert_eq!(
            finish_capture_clock_admission(Ok(false), &mut saved, |route| {
                restore_capture_transaction(&mut io, &route.plan, route.frequency)
            }),
            Ok(false)
        );
        assert!(saved.is_none());
        assert_eq!(io.writes, ["rate", "pin"]);
        assert_eq!((io.pin, io.rate), (1, 44_100));
    }
    #[test]
    fn capture_alternate_control_failure_restores_and_preserves_error() {
        let mut saved = Some(route());
        let mut io = Io {
            pin: 2,
            rate: 48_000,
            writes: vec![],
        };
        let error = finish_capture_clock_admission(
            Err("malformed alternate bitmap".into()),
            &mut saved,
            |route| restore_capture_transaction(&mut io, &route.plan, route.frequency),
        )
        .unwrap_err();
        assert!(error.contains("malformed alternate bitmap"));
        assert!(saved.is_none());
        assert_eq!((io.pin, io.rate), (1, 44_100));
    }
    #[test]
    fn failed_capture_admission_hand_back_retains_snapshot_and_device_loss() {
        for available in [Ok(false), Err("No such device".into())] {
            let mut saved = Some(route());
            let device_lost = available.is_err();
            let mut io = Io {
                pin: 3,
                rate: 48_000,
                writes: vec![],
            };
            let error = finish_capture_clock_admission(available, &mut saved, |route| {
                restore_capture_transaction(&mut io, &route.plan, route.frequency)
            })
            .unwrap_err();
            assert!(saved.is_some());
            assert!(io.writes.is_empty());
            assert!(error.contains("restoration uncertain"));
            assert_eq!(crate::error::is_device_gone(&error), device_lost);
        }
    }
    /// A SWAP_RATES clock source: it logs every wire value it is sent and
    /// reads back whatever `raw` holds, which is no rate proof.
    struct SwapSource {
        raw: u32,
        writes: Vec<u32>,
    }
    impl SwapSourceIo for SwapSource {
        fn read_raw(&mut self) -> Result<u32, String> {
            Ok(self.raw)
        }
        fn write_wire(&mut self, value: u32) -> Result<(), String> {
            self.writes.push(value);
            self.raw = value;
            Ok(())
        }
    }

    // CLK-5: on a SWAP_RATES device (NUX NAI-24 3703:2000, SourceBacked) the
    // SET carries the partner rate (references/linux/sound/usb/clock.c:612-613,
    // swap_base_rate at 551-571) and the raw GET_CUR is never proof: Linux
    // only logs a mismatch (clock.c:672-677). So the capture source is sent
    // exactly one swapped SET, even when the raw read-back already equals the
    // request, and no read-back decides anything.
    #[test]
    fn a_swap_rates_source_takes_one_swapped_set_whatever_it_reads_back() {
        for raw in [48_000, 44_100, 0] {
            let mut io = SwapSource {
                raw,
                writes: vec![],
            };
            assert_eq!(program_swap_source(&mut io, 48_000), Ok(()));
            assert_eq!(io.writes, [44_100], "one SET, the partner rate");
        }
        // A rate with no partner goes as is.
        let mut io = SwapSource {
            raw: 0,
            writes: vec![],
        };
        assert_eq!(program_swap_source(&mut io, 32_000), Ok(()));
        assert_eq!(io.writes, [32_000]);
    }

    // The original goes back raw, as GET_CUR read it, and is written even
    // when the raw read-back already equals it; a read-back after the write
    // is logged only (clock.c:672-677).
    #[test]
    fn a_swap_rates_original_is_restored_raw_without_read_back_proof() {
        for raw in [48_000, 44_100] {
            let mut io = SwapSource {
                raw,
                writes: vec![],
            };
            assert_eq!(restore_swap_source(&mut io, 48_000), Ok(()));
            assert_eq!(io.writes, [48_000], "raw, never swapped");
        }
    }

    // The capture route transaction on a SWAP_RATES device programs a
    // writable source once through the swapping writer, also when its raw
    // GET_CUR already reads the request; a read-only source is not written.
    #[test]
    fn a_swap_rates_capture_route_programs_its_source_once() {
        for current in [48_000, 44_100] {
            let mut io = Io {
                pin: 1,
                rate: current,
                writes: vec![],
            };
            assert_eq!(
                program_swap_route_source(&mut io, 9, 0b11, true, 48_000),
                Ok(())
            );
            assert_eq!(
                (io.writes.as_slice(), io.rate),
                (["rate"].as_slice(), 44_100)
            );
        }
        for (controls, allow) in [(0b01, true), (0b11, false)] {
            let mut io = Io {
                pin: 1,
                rate: 48_000,
                writes: vec![],
            };
            assert!(program_swap_route_source(&mut io, 9, controls, allow, 48_000).is_err());
            assert!(io.writes.is_empty());
        }
    }

    // The route transaction's frequency snapshot on a SWAP_RATES device: the
    // hand-back writes the raw original once, with no drift comparison.
    #[test]
    fn a_swapped_capture_frequency_hands_back_the_raw_original() {
        for current in [44_100, 48_000, 96_000] {
            let mut io = Io {
                pin: 2,
                rate: current,
                writes: vec![],
            };
            let saved = CaptureFrequency {
                swapped: true,
                ..frequency()
            };
            restore_capture_transaction(&mut io, &plan(), saved).unwrap();
            assert_eq!((io.pin, io.rate), (1, 44_100));
            assert_eq!(io.writes, ["rate", "pin"]);
        }
    }

    #[test]
    fn exact_current_route_needs_no_mutation_but_alternatives_do() {
        let mut selected = plan();
        selected.selectors[0].target = selected.selectors[0].original;
        assert!(!capture_clock_mutates(&selected, 48_000, 48_000));
        assert!(capture_clock_mutates(&selected, 44_100, 48_000));
        assert!(capture_clock_mutates(&plan(), 48_000, 48_000));
    }
    #[test]
    fn capture_hand_back_restores_frequency_before_selector() {
        let mut io = Io {
            pin: 2,
            rate: 48_000,
            writes: vec![],
        };
        restore_capture_transaction(&mut io, &plan(), frequency()).unwrap();
        assert_eq!(io.writes, ["rate", "pin"]);
        assert_eq!((io.pin, io.rate), (1, 44_100));
    }
    #[test]
    fn capture_hand_back_preserves_external_pin_or_frequency_drift() {
        for (pin, rate) in [(3, 48_000), (2, 96_000)] {
            let mut io = Io {
                pin,
                rate,
                writes: vec![],
            };
            assert!(restore_capture_transaction(&mut io, &plan(), frequency()).is_err());
            assert!(io.writes.is_empty());
            assert_eq!((io.pin, io.rate), (pin, rate));
        }
    }
    #[test]
    fn capture_already_restored_frequency_is_not_programmed_again() {
        let mut io = Io {
            pin: 2,
            rate: 44_100,
            writes: vec![],
        };
        restore_capture_transaction(&mut io, &plan(), frequency()).unwrap();
        assert_eq!(io.writes, ["pin"]);
    }
    // CLK-6: ALSA's MOTU AVB settling (references/linux/sound/usb/clock.c:221-244)
    // runs in production for exactly 07fd:0004 and 07fd:0005, and no other ID.
    // CAP2-2: a UAC2 capture source whose GET_CUR fails or reads 0 is
    // refused without the host's read-back opt-outs, as before, and the
    // refusal names them; with them it enters the transaction with no
    // original (Linux only warns, clock.c:542-546).
    #[test]
    fn an_unreadable_capture_source_needs_the_hosts_opt_outs() {
        for admitted in [false, true] {
            assert_eq!(
                capture_source_original(10, Ok(48_000), admitted),
                Ok(Some(48_000))
            );
        }
        for reading in [Ok(0), Err("Pipe error".to_string())] {
            let reason = capture_source_original(10, reading.clone(), false).unwrap_err();
            assert!(
                reason.contains("clock source 10")
                    && reason.contains("read back")
                    && reason.contains("requireVerifiedRate = false"),
                "{reading:?}: {reason}"
            );
            assert_eq!(capture_source_original(10, reading, true), Ok(None));
        }
    }

    /// The source side of a capture transaction's frequency step.
    struct SourceStep {
        rate: Result<u32, String>,
        /// What a SET leaves the read-back at.
        after_set: Result<u32, String>,
        valid: Result<bool, String>,
        writes: Vec<u32>,
        attempted: bool,
    }
    impl SourceStep {
        fn new(rate: Result<u32, String>, after_set: Result<u32, String>) -> Self {
            Self {
                rate,
                after_set,
                valid: Ok(true),
                writes: vec![],
                attempted: false,
            }
        }
    }
    impl CaptureFrequencyIo for SourceStep {
        fn read_frequency(&mut self, _: u8) -> Result<u32, String> {
            self.rate.clone()
        }
        fn write_frequency(&mut self, _: u8, rate: u32) -> Result<(), String> {
            self.writes.push(rate);
            self.rate = self.after_set.clone();
            Ok(())
        }
    }
    impl CaptureSourceIo for SourceStep {
        fn validity(&mut self, _: u8, _: u32, _: bool) -> Result<bool, String> {
            self.valid.clone()
        }
        fn note_program_attempt(&mut self) {
            self.attempted = true;
        }
    }

    fn with_config<T>(config: crate::DacConfig, test: impl FnOnce() -> T) -> T {
        let context = super::super::context::SessionContext::unregistered();
        let _entered = context.enter();
        crate::settings::install(crate::settings::Settings::for_device(
            config,
            &crate::DeviceInfo::new(0x1209, 0x0001, "capture"),
        ));
        test()
    }

    // CAP2-2: the transaction runs without a readable original (no drift
    // check, always one SET, as Linux SETs after a GET_CUR of 0,
    // clock.c:654-660), and its read-back and Clock Validity go through the
    // playback gate: unverified under the host's opt-outs, refused without
    // them, a positive mismatch refused either way.
    #[test]
    fn a_capture_transaction_gates_its_read_back_like_playback() {
        let relaxed = crate::DacConfig {
            require_verified_rate: false,
            ..crate::DacConfig::default()
        };
        with_config(relaxed.clone(), || {
            // No original: one SET, no drift check, unusable read-back.
            for after in [Ok(0), Err("stall".to_string())] {
                let mut io = SourceStep::new(Err("stall".into()), after);
                assert_eq!(
                    capture_source_step(&mut io, 10, 7, true, 48_000, None, Some((false, false))),
                    Ok(false)
                );
                assert_eq!(io.writes, [48_000]);
                assert!(io.attempted);
            }
            // No original, exact read-back after the SET: verified.
            let mut io = SourceStep::new(Err("stall".into()), Ok(48_000));
            assert_eq!(
                capture_source_step(&mut io, 10, 7, true, 48_000, None, Some((false, false))),
                Ok(true)
            );
            // A positive mismatch refuses.
            let mut io = SourceStep::new(Err("stall".into()), Ok(44_100));
            assert!(
                capture_source_step(&mut io, 10, 7, true, 48_000, None, Some((false, false)))
                    .is_err()
            );
            // A read-only source cannot take the SET.
            let mut io = SourceStep::new(Err("stall".into()), Ok(48_000));
            assert!(
                capture_source_step(&mut io, 10, 5, true, 48_000, None, Some((false, false)))
                    .is_err()
            );
            assert!(io.writes.is_empty());
            // A multiplied clock needs exact evidence.
            let mut io = SourceStep::new(Err("stall".into()), Ok(0));
            assert!(
                capture_source_step(&mut io, 10, 7, true, 48_000, None, Some((true, false)))
                    .is_err()
            );
            // Clock Validity FALSE with an exact read-back: unverified.
            let mut io = SourceStep::new(Ok(48_000), Ok(48_000));
            io.valid = Ok(false);
            assert_eq!(
                capture_source_step(
                    &mut io,
                    10,
                    7,
                    true,
                    48_000,
                    Some(48_000),
                    Some((false, false))
                ),
                Ok(false)
            );
            assert!(io.writes.is_empty());
            // A failed validity read still refuses (clock.c:279-287).
            let mut io = SourceStep::new(Ok(48_000), Ok(48_000));
            io.valid = Err("stall".into());
            assert!(capture_source_step(
                &mut io,
                10,
                7,
                true,
                48_000,
                Some(48_000),
                Some((false, false))
            )
            .is_err());
            // A readable original keeps its drift check.
            let mut io = SourceStep::new(Ok(96_000), Ok(48_000));
            assert!(capture_source_step(
                &mut io,
                10,
                7,
                true,
                48_000,
                Some(44_100),
                Some((false, false))
            )
            .is_err());
            assert!(io.writes.is_empty());
        });
        with_config(crate::DacConfig::default(), || {
            let mut io = SourceStep::new(Err("stall".into()), Ok(0));
            let error =
                capture_source_step(&mut io, 10, 7, true, 48_000, None, Some((false, false)))
                    .unwrap_err();
            assert!(error.contains("requireVerifiedRate = false"), "{error}");
            let mut io = SourceStep::new(Ok(44_100), Err("stall".into()));
            assert!(capture_source_step(
                &mut io,
                10,
                7,
                true,
                48_000,
                Some(44_100),
                Some((false, false))
            )
            .is_err());
            let mut io = SourceStep::new(Ok(48_000), Ok(48_000));
            io.valid = Ok(false);
            assert_eq!(
                capture_source_step(
                    &mut io,
                    10,
                    7,
                    true,
                    48_000,
                    Some(48_000),
                    Some((false, false))
                ),
                Err("clock source reports invalid".into())
            );
            let mut io = SourceStep::new(Ok(44_100), Ok(48_000));
            assert_eq!(
                capture_source_step(
                    &mut io,
                    10,
                    7,
                    true,
                    48_000,
                    Some(44_100),
                    Some((false, false))
                ),
                Ok(true)
            );
            assert_eq!(io.writes, [48_000]);
        });
        // A playback route transaction (no gate) stays strict under the
        // opt-outs.
        with_config(relaxed, || {
            let mut io = SourceStep::new(Ok(44_100), Ok(0));
            assert!(capture_source_step(&mut io, 10, 7, true, 48_000, Some(44_100), None).is_err());
            let mut io = SourceStep::new(Ok(48_000), Ok(48_000));
            io.valid = Ok(false);
            assert!(capture_source_step(&mut io, 10, 7, true, 48_000, Some(48_000), None).is_err());
        });
    }

    // CAP2-2: no readable original means nothing to hand back: the restore
    // writes nothing and compares nothing.
    #[test]
    fn an_unknown_original_is_not_handed_back() {
        let mut io = Io {
            pin: 2,
            rate: 48_000,
            writes: vec![],
        };
        let unknown = CaptureFrequency {
            original: None,
            ..frequency()
        };
        restore_capture_transaction(&mut io, &plan(), unknown).unwrap();
        assert_eq!((io.pin, io.rate), (1, 48_000));
        assert_eq!(io.writes, ["pin"]);
    }

    #[test]
    fn motu_identities_settle_clock_validity_after_programming() {
        for usb_id in [(0x07fd, 0x0004), (0x07fd, 0x0005)] {
            let (mut reads, mut waits) = (0, 0);
            let valid = programmed_clock_validity_for(
                Some(usb_id),
                || {
                    reads += 1;
                    Ok(reads > 3)
                },
                || waits += 1,
            );
            assert_eq!((valid, reads, waits), (Ok(true), 4, 3), "{usb_id:04x?}");
        }
        for usb_id in [Some((0x07fd, 0x0006)), Some((0x07fe, 0x0004)), None] {
            let (mut reads, mut waits) = (0, 0);
            let valid = programmed_clock_validity_for(
                usb_id,
                || {
                    reads += 1;
                    Ok(false)
                },
                || waits += 1,
            );
            assert_eq!((valid, reads, waits), (Ok(false), 1, 0), "{usb_id:04x?}");
        }
    }
    #[test]
    fn motu_validity_retry_is_bounded_and_aborts_control_errors() {
        let mut reads = 0;
        let mut waits = 0;
        assert_eq!(
            retry_programmed_clock_validity(
                true,
                || {
                    reads += 1;
                    Ok(reads == 3)
                },
                || waits += 1
            ),
            Ok(true)
        );
        assert_eq!((reads, waits), (3, 2));
        let mut waits = 0;
        assert!(
            retry_programmed_clock_validity(true, || Err("disconnect".into()), || waits += 1)
                .is_err()
        );
        assert_eq!(waits, 0);
        let mut waits = 0;
        assert_eq!(
            retry_programmed_clock_validity(true, || Ok(false), || waits += 1),
            Ok(false)
        );
        assert_eq!(waits, 50);
        let mut waits = 0;
        assert_eq!(
            retry_programmed_clock_validity(false, || Ok(false), || waits += 1),
            Ok(false)
        );
        assert_eq!(waits, 0);
    }
}

#[cfg(test)]
mod range_reply_tests {
    use super::*;

    fn reply(triplets: &[(u32, u32, u32)]) -> Vec<u8> {
        let mut bytes = (triplets.len() as u16).to_le_bytes().to_vec();
        for &(min, max, res) in triplets {
            bytes.extend_from_slice(&min.to_le_bytes());
            bytes.extend_from_slice(&max.to_le_bytes());
            bytes.extend_from_slice(&res.to_le_bytes());
        }
        bytes
    }

    // DESC-6: Linux reads wNumSubRanges, then the whole 2 + 12 * n reply
    // (references/linux/sound/usb/format.c:637-665), so a device listing more
    // than 42 subranges keeps its rate list.
    #[test]
    fn a_range_reply_longer_than_the_first_buffer_is_read_whole() {
        let triplets: Vec<_> = (0..50u32)
            .map(|i| (8_000 + i * 1_000, 8_000 + i * 1_000, 0))
            .collect();
        let device = reply(&triplets);
        let mut lengths = Vec::new();
        let data = read_range_reply(|buffer| {
            lengths.push(buffer.len());
            let n = buffer.len().min(device.len());
            buffer[..n].copy_from_slice(&device[..n]);
            Ok(n)
        })
        .unwrap();
        assert_eq!(data, device);
        assert_eq!(lengths, vec![512, 2 + 12 * 50]);
        let ranges = parse_sampling_frequency_ranges(&data).unwrap();
        assert_eq!(ranges.len(), 50);
        // A reply that fits takes one transfer, as before.
        let short = reply(&triplets[..3]);
        let mut transfers = 0;
        read_range_reply(|buffer| {
            transfers += 1;
            buffer[..short.len()].copy_from_slice(&short);
            Ok(short.len())
        })
        .unwrap();
        assert_eq!(transfers, 1);
    }

    // DESC-6: Linux skips a subrange with max < min or any field >= 2^31
    // (format.c:433-434, `int` fields), so neither 0 Hz nor 4294967295 Hz is
    // published.
    #[test]
    fn invalid_range_triplets_are_skipped() {
        let ranges = parse_sampling_frequency_ranges(&reply(&[
            (48_000, 0, 0),
            (44_100, 44_100, 0),
            (0x8000_0000, 0x8000_0000, 0),
            (96_000, u32::MAX, 0),
            (88_200, 88_200, 0x8000_0000),
            (192_000, 192_000, 0),
        ]))
        .unwrap();
        assert_eq!(
            ranges,
            vec![
                SamplingFrequencySubrange {
                    min: 44_100,
                    max: 44_100,
                    res: 0
                },
                SamplingFrequencySubrange {
                    min: 192_000,
                    max: 192_000,
                    res: 0
                },
            ]
        );
        assert_eq!(
            representative_sample_rates_from_ranges(&ranges),
            vec![44_100, 192_000]
        );
        // A reply with no valid subrange is no rate information.
        assert!(parse_sampling_frequency_ranges(&reply(&[(48_000, 0, 0)])).is_err());
    }
}

#[cfg(test)]
mod uac2_multiplier_control_tests {
    use super::*;
    use crate::clock_resolution::ClockHop;

    // CLK-7: a multiplier with no ratio controls is a pass-through: the
    // source takes the stream rate 1:1, as Linux programs it
    // (clock.c:434-439), and a matching read-back is never verification.
    #[test]
    fn a_pass_through_multiplier_programs_one_to_one_and_is_never_verified() {
        let choice = ClockChoice {
            control_interface: 0,
            source_id: 10,
            path: vec![
                ClockHop {
                    id: 1,
                    kind: ClockHopKind::Terminal,
                },
                ClockHop {
                    id: 11,
                    kind: ClockHopKind::PassThroughMultiplier,
                },
                ClockHop {
                    id: 10,
                    kind: ClockHopKind::Source,
                },
            ],
            resolution: crate::clock_resolution::ClockResolution::Resolved,
        };
        assert!(has_multiplier(Some(&choice)));
        assert!(has_pass_through_multiplier(Some(&choice)));
        assert_eq!(
            uac2_clock_ratio(Some(&choice)).unwrap().source_rate(96_000),
            Some(96_000)
        );
        let mut unread = choice.clone();
        unread.path[1].kind = ClockHopKind::Multiplier;
        assert!(uac2_clock_ratio(Some(&unread)).is_err());
        assert!(!has_pass_through_multiplier(Some(&unread)));
        assert_eq!(ClockHopKind::PassThroughMultiplier.code(), "multiplier");

        let verified = ClockApplyOutcome {
            clock_ok: true,
            rate_verified: true,
            reported_sample_rate: Some(96_000),
            known_mismatch: false,
            set_cur_succeeded: true,
            write_attempted: true,
            uncertain_write_seen: false,
            clock_invalid: false,
            validity_unestablished: false,
            message: None,
        };
        let withheld = withhold_pass_through_verification(verified.clone());
        assert!(!withheld.rate_verified);
        assert!(withheld.clock_ok && withheld.set_cur_succeeded);
        assert_eq!(withheld.reported_sample_rate, Some(96_000));
        // Nothing else to soften: a refusal stays a refusal.
        let failed = ClockApplyOutcome {
            clock_ok: false,
            rate_verified: false,
            set_cur_succeeded: false,
            ..verified
        };
        assert!(
            programmed_clock_refusal(&withhold_pass_through_verification(failed), 96_000).is_some()
        );
    }

    #[test]
    fn ambiguous_uac2_zero_resolution_is_minimum_only() {
        let raw = vec![SamplingFrequencySubrange {
            min: 44_100,
            max: 96_000,
            res: 0,
        }];
        assert!(!sampling_frequency_ranges_support_rate(&raw, 44_100));
        let ranges = normalize_uac2_ranges(raw);
        assert!(sampling_frequency_ranges_support_rate(&ranges, 44_100));
        assert!(!sampling_frequency_ranges_support_rate(&ranges, 48_000));
        assert!(!sampling_frequency_ranges_support_rate(&ranges, 96_000));
        assert_eq!(ranges[0].max, 44_100);
        let stepped = normalize_uac2_ranges(vec![SamplingFrequencySubrange {
            min: 1,
            max: 3,
            res: 1,
        }]);
        assert!(sampling_frequency_ranges_support_rate(&stepped, 2));
    }

    #[test]
    fn multiplier_reads_two_exact_little_endian_positive_controls() {
        let mut selectors = Vec::new();
        let factors = read_multiplier_factors(|selector, bytes| {
            selectors.push(selector);
            bytes.copy_from_slice(if selector == 1 {
                &[0x34, 0x12]
            } else {
                &[0x78, 0x56]
            });
            Ok(2)
        })
        .unwrap();
        assert_eq!(selectors, vec![1, 2]);
        assert_eq!(factors, (0x1234, 0x5678));
        for count in [0, 1, 3] {
            assert!(read_multiplier_factors(|_, bytes| {
                bytes[0] = 1;
                Ok(count)
            })
            .is_err());
        }
        assert!(read_multiplier_factors(|_, _| Ok(2)).is_err());
        assert!(read_multiplier_factors(|_, _| Err("stall".into())).is_err());
    }
    #[test]
    fn unknown_ratios_fail_closed_and_raw_identity_remains_multiplier_backed() {
        let mut choice = ClockChoice {
            control_interface: 0,
            source_id: 9,
            path: vec![crate::clock_resolution::ClockHop {
                id: 8,
                kind: ClockHopKind::Multiplier,
            }],
            resolution: crate::clock_resolution::ClockResolution::Resolved,
        };
        assert!(uac2_clock_ratio(Some(&choice)).is_err());
        choice.path[0].kind = ClockHopKind::RateMultiplier {
            numerator: 2,
            denominator: 2,
        };
        assert_eq!(
            uac2_clock_ratio(Some(&choice)).unwrap(),
            RateRatio::IDENTITY
        );
        assert!(has_multiplier(Some(&choice)));
        choice.path[0].kind = ClockHopKind::RateMultiplier {
            numerator: 3,
            denominator: 2,
        };
        let projected = project_wire_ranges(
            uac2_clock_ratio(Some(&choice)).unwrap(),
            vec![SamplingFrequencySubrange {
                min: 48000,
                max: 96000,
                res: 48000,
            }],
        );
        assert_eq!(projected[0].min, 72000);
        assert_eq!(projected[0].max, 144000);
        assert_eq!(projected[0].res, 72000);
    }
}

#[cfg(test)]
mod uac1_playback_rate_tests {
    use super::*;

    fn fixed() -> Vec<SamplingFrequencySubrange> {
        vec![SamplingFrequencySubrange {
            min: 48_000,
            max: 48_000,
            res: 0,
        }]
    }
    fn endpoint(control: u8) -> [u8; 7] {
        [7, 0x25, 1, control, 0, 0, 0]
    }

    // Whole-Low-wave review: the places are in descriptor order, as Linux
    // searches endpoint[0] then endpoint[1] (stream.c:595-600), whichever is
    // the data endpoint. A sync endpoint listed first is searched first.
    #[test]
    fn ep_general_places_follow_descriptor_order() {
        let sync: &[u8] = &endpoint(0);
        let data: &[u8] = &endpoint(1);
        let empty: &[u8] = &[];
        let places = ep_general_places(&[sync, data], empty);
        assert_eq!(places, [sync, data, empty]);
        let profile = uac1_rate_profile(&places, SyncType::Asynchronous, &fixed(), 48_000);
        assert_eq!(profile.sampling_control, Some(false));
        let interface: &[u8] = &endpoint(0);
        let places = ep_general_places(&[data], interface);
        assert_eq!(places[1], empty);
        assert_eq!(
            uac1_rate_profile(&places, SyncType::Asynchronous, &fixed(), 48_000).sampling_control,
            Some(true)
        );
        let none: [&[u8]; 0] = [];
        assert_eq!(ep_general_places(&none, empty), [empty; 3]);
    }

    #[test]
    fn uac1_control_bit_is_read_as_linux_reads_it() {
        assert_eq!(
            uac1_rate_profile(&[&endpoint(0)], SyncType::Asynchronous, &fixed(), 48_000)
                .sampling_control,
            Some(false)
        );
        assert_eq!(
            uac1_rate_profile(&[&endpoint(1)], SyncType::Asynchronous, &fixed(), 48_000)
                .sampling_control,
            Some(true)
        );
        // Pitch Control D1 does not imply Sampling Frequency Control D0.
        assert_eq!(
            uac1_rate_profile(&[&endpoint(2)], SyncType::Asynchronous, &fixed(), 48_000)
                .sampling_control,
            Some(false)
        );
        // A missing, short, truncated, duplicated or oversized record is read
        // as Linux reads it (stream.c:595-610, 638-642): the first one, if
        // at least seven bytes, decides; otherwise there is no rate control.
        for (extra, control) in [
            (vec![], false),
            (vec![6, 0x25, 1, 1, 0, 0], false),
            (vec![7, 0x25, 1, 1], false),
            ([endpoint(0), endpoint(1)].concat(), false),
            ([endpoint(1), endpoint(0)].concat(), true),
            (vec![7, 0x25, 1, 0, 0, 0, 0, 1], false),
        ] {
            assert_eq!(
                uac1_rate_profile(&[&extra], SyncType::Synchronous, &fixed(), 48_000)
                    .sampling_control,
                Some(control),
                "{extra:?}"
            );
        }
    }

    // CLK-9: Linux sends the UAC1 rate control only to the endpoint, wIndex
    // = the endpoint address (references/linux/sound/usb/clock.c:477-481 SET,
    // 503-506 GET; UAC1 5.2.3.2.3.1, uac1_audio10.txt:5041-5056). USB 2.0
    // 9.3.4 reserves wIndex bits 15..8 of an endpoint request, and an
    // interface-recipient request to the endpoint's number addresses an
    // unrelated interface.
    #[test]
    fn uac1_rate_requests_are_endpoint_requests_only() {
        assert_eq!(
            uac1_rate_requests(USB_DIR_OUT, 0x01),
            vec![(0x22, 0x0001, "endpoint-only (Linux)")]
        );
        assert_eq!(
            uac1_rate_requests(USB_DIR_IN, 0x81),
            vec![(0xa2, 0x0081, "endpoint-only (Linux)")]
        );
    }

    // CLK2-3: Linux looks for the EP_GENERAL descriptor after the first
    // endpoint, after the second ("Creamware Noah"), then in the interface's
    // descriptors ("directly *before* the standard endpoint"), takes the first
    // CS_ENDPOINT descriptor it finds, accepts bLength >= 7, and otherwise
    // reads the endpoint as having no rate control
    // (references/linux/sound/usb/stream.c:595-610, 638-642), so it sends no
    // rate SET (clock.c:479-480).
    #[test]
    fn uac1_ep_general_is_found_where_linux_looks_and_missing_means_no_control() {
        let control = |places: &[&[u8]]| {
            uac1_rate_profile(places, SyncType::Asynchronous, &fixed(), 48_000).sampling_control
        };
        let set = endpoint(1);
        let oversized = [8, 0x25, 1, 1, 0, 0, 0, 0];
        // After the second endpoint, or before the first in the interface.
        assert_eq!(control(&[&[], &set, &[]]), Some(true));
        assert_eq!(control(&[&[], &[], &set]), Some(true));
        // The first place that has one wins.
        assert_eq!(control(&[&endpoint(0), &set, &set]), Some(false));
        // Oversized is read as EP_GENERAL.
        assert_eq!(control(&[&oversized, &[], &[]]), Some(true));
        // Missing, too short or not EP_GENERAL: no rate control.
        for first in [&[][..], &[6, 0x25, 1, 1, 0, 0], &[7, 0x25, 2, 1, 0, 0, 0]] {
            assert_eq!(control(&[first, &[], &[]]), Some(false), "{first:?}");
        }
        // The other places are searched only when the first has none at all.
        assert_eq!(control(&[&[6, 0x25, 1, 1, 0, 0], &set, &[]]), Some(false));
        // A malformed chain hides what follows it, as snd_usb_find_desc stops.
        assert_eq!(control(&[&[7, 0x25, 1, 1], &[], &set]), Some(true));
        // CLK2-3 (whole-Low-wave review, Minor 2): no EP_GENERAL at all, or a
        // short or other-subtype record, is "no rate control" (no SET is
        // sent), but nothing describes the endpoint's rate: a fixed or
        // host-paced alternate is never verified without a read-back, and the
        // stream goes through the rate-unverified gate. Only an explicit
        // EP_GENERAL with D0 = 0 keeps the descriptor-based verification.
        for places in [
            [&[][..], &[][..], &[][..]],
            [&[6, 0x25, 1, 0, 0, 0][..], &[][..], &[][..]],
            [&[7, 0x25, 2, 0, 0, 0, 0][..], &[][..], &[][..]],
        ] {
            for sync in [SyncType::Adaptive, SyncType::Asynchronous] {
                let profile = uac1_rate_profile(&places, sync, &fixed(), 48_000);
                assert_eq!(profile.sampling_control, Some(false));
                assert!(!profile.ep_general, "{places:?}");
                assert!(
                    !uac1_playback_rate_verified(48_000, None, profile, true),
                    "{places:?} {sync:?}"
                );
                // An exact read-back still proves the rate.
                assert!(uac1_playback_rate_verified(
                    48_000,
                    Some(48_000),
                    profile,
                    true
                ));
            }
        }
        for places in [
            [&endpoint(0)[..], &[][..], &[][..]],
            [&[][..], &endpoint(0)[..], &[][..]],
            [&[][..], &[][..], &endpoint(0)[..]],
        ] {
            let host_paced = uac1_rate_profile(&places, SyncType::Adaptive, &fixed(), 48_000);
            assert!(host_paced.ep_general);
            assert!(uac1_playback_rate_verified(48_000, None, host_paced, true));
        }
    }

    #[test]
    fn uac1_wire_control_requires_exact_positive_signed_24_bit_hz() {
        assert_eq!(decode_uac1_rate([0x80, 0xbb, 0], 3).unwrap(), 48_000);
        assert_eq!(decode_uac1_rate([0xff, 0xff, 0x7f], 3).unwrap(), 0x7f_ffff);
        for bytes in [[0, 0, 0], [0, 0, 0x80], [0xff, 0xff, 0xff]] {
            assert!(decode_uac1_rate(bytes, 3).is_err());
        }
        for length in [0, 1, 2, 4] {
            assert!(decode_uac1_rate([0x80, 0xbb, 0], length).is_err());
            assert!(check_uac1_write(length).is_err());
        }
        assert!(check_uac1_write(3).is_ok());
    }

    #[test]
    fn uac1_readback_overrides_descriptor_evidence_and_ack_is_not_evidence() {
        let fixed = uac1_rate_profile(&[&endpoint(0)], SyncType::Asynchronous, &fixed(), 48_000);
        assert!(uac1_playback_rate_verified(48_000, None, fixed, true));
        assert!(!uac1_playback_rate_verified(48_000, None, fixed, false));
        assert!(!uac1_playback_rate_verified(
            48_000,
            Some(44_100),
            fixed,
            true
        ));
        assert!(!uac1_playback_rate_verified(48_000, Some(0), fixed, true));
        for sampling_control in [None, Some(true)] {
            let profile = Uac1PlaybackRateProfile {
                sampling_control,
                ..fixed
            };
            assert!(!uac1_playback_rate_verified(48_000, None, profile, true));
            assert!(uac1_playback_rate_verified(
                48_000,
                Some(48_000),
                profile,
                true
            ));
        }
        assert!(!uac1_playback_rate_verified(0, Some(0), fixed, true));
    }

    #[test]
    fn uac1_host_pacing_requires_declared_supported_rate() {
        for res in [0, 1] {
            let ranges = [SamplingFrequencySubrange {
                min: 44_100,
                max: 96_000,
                res,
            }];
            for sync in [SyncType::Synchronous, SyncType::Adaptive] {
                let profile = uac1_rate_profile(&[&endpoint(0)], sync, &ranges, 48_000);
                assert!(!profile.fixed_at_request);
                assert!(profile.host_paced_at_request);
                assert!(uac1_playback_rate_verified(48_000, None, profile, true));
            }
            assert!(
                !uac1_rate_profile(&[&endpoint(0)], SyncType::Asynchronous, &ranges, 48_000)
                    .host_paced_at_request
            );
            assert!(
                !uac1_rate_profile(&[&endpoint(0)], SyncType::Synchronous, &ranges, 192_000)
                    .host_paced_at_request
            );
        }
        assert!(
            !uac1_rate_profile(&[&endpoint(0)], SyncType::Synchronous, &[], 48_000)
                .host_paced_at_request
        );
    }

    #[test]
    fn uac1_partial_or_nonstandard_as_descriptors_cannot_prove_fixed_rate() {
        let general = [7, 0x24, 1, 1, 0, 1, 0];
        let single = [11, 0x24, 2, 1, 2, 2, 16, 1, 0x80, 0xbb, 0];
        assert!(uac1_complete_rate_descriptor(
            &[general.as_slice(), single.as_slice()].concat()
        ));
        let mut truncated_list = single;
        truncated_list[7] = 2;
        assert!(!uac1_complete_rate_descriptor(
            &[general.as_slice(), truncated_list.as_slice()].concat()
        ));
        assert!(!uac1_complete_rate_descriptor(&single));
        assert!(!uac1_complete_rate_descriptor(
            &[general.as_slice(), general.as_slice(), single.as_slice()].concat()
        ));
        let continuous = [14, 0x24, 2, 1, 2, 2, 16, 0, 0x44, 0xac, 0, 0, 0x77, 1];
        assert!(uac1_complete_rate_descriptor(
            &[general.as_slice(), continuous.as_slice()].concat()
        ));
        // Linux's minimum, not an exact length (stream.c:744).
        let padded = [8, 0x24, 1, 1, 0, 1, 0, 0];
        assert!(uac1_complete_rate_descriptor(
            &[padded.as_slice(), single.as_slice()].concat()
        ));
        assert!(!uac1_complete_rate_descriptor(
            &[[6, 0x24, 1, 1, 0, 1].as_slice(), single.as_slice()].concat()
        ));
    }
}

#[cfg(test)]
mod source_uac1_attribute_tests {
    use super::*;
    #[test]
    fn sampling_control_corrections_require_exact_identity_and_cannot_supply_rate_evidence() {
        assert_eq!(
            uac1_sampling_attribute_correction(0x0a92, 0x0053),
            Some(false)
        );
        assert_eq!(
            uac1_sampling_attribute_correction(0x041e, 0x3020),
            Some(true)
        );
        assert_eq!(
            uac1_sampling_attribute_correction(0x0763, 0x2003),
            Some(true)
        );
        assert_eq!(uac1_sampling_attribute_correction(0x0763, 0x2004), None);
        let profile = Uac1PlaybackRateProfile {
            sampling_control: Some(true),
            fixed_at_request: false,
            host_paced_at_request: false,
            ep_general: true,
        };
        assert!(!uac1_playback_rate_verified(48_000, None, profile, true));
        assert!(!uac1_playback_rate_verified(
            48_000,
            Some(44_100),
            profile,
            true
        ));
        assert!(uac1_playback_rate_verified(
            48_000,
            Some(48_000),
            profile,
            true
        ));
    }
}

#[cfg(test)]
mod fixed_rate_source_tests {
    use super::*;
    #[test]
    fn fixed_rate_write_skip_requires_independent_live_and_descriptor_proof() {
        assert!(fixed_rate_live_proof(48_000, Some(48_000), true, true));
        for args in [
            (Some(44_100), true, true),
            (None, true, true),
            (Some(48_000), false, true),
            (Some(48_000), true, false),
        ] {
            assert!(!fixed_rate_live_proof(48_000, args.0, args.1, args.2));
        }
        assert!(!fixed_rate_live_proof(0, Some(0), true, true));
    }
}

#[cfg(test)]
mod selector_write_source_tests {
    use super::*;
    #[test]
    fn selector_skip_retains_current_readback_and_cannot_change_pin() {
        assert_eq!(selector_write_required(true, 2, 2), Ok(false));
        assert!(selector_write_required(true, 1, 2).is_err());
        assert!(selector_write_required(true, 0, 1).is_err());
        assert!(selector_write_required(true, 1, 0).is_err());
        assert_eq!(selector_write_required(false, 1, 2), Ok(true));
    }
}

#[cfg(test)]
mod sampling_frequency_tests {
    use super::*;

    /// One UAC2 Clock Source as `apply_sampling_frequency` sees it.
    pub(super) struct FakeSource {
        pub controls: Option<u32>,
        /// bmAttributes D1..0 clock type: 0 external, 1 internal fixed.
        pub attributes: u8,
        pub ranges: Vec<SamplingFrequencySubrange>,
        pub rate: u32,
        pub valid: bool,
        /// SET_CUR stalls, as a read-only control must (UAC2 §5.2).
        pub stall_set: bool,
        /// The rate GET_CUR reports after a SET, when not the one written.
        pub after_set: Option<u32>,
        pub writes: Vec<u32>,
        /// CLOCK_VALID GET_CUR fails with this error.
        pub validity_error: Option<String>,
        /// GET_RANGE fails.
        pub ranges_error: bool,
    }
    impl FakeSource {
        pub fn new(controls: u32, rates: &[u32], rate: u32) -> Self {
            Self {
                controls: Some(controls),
                attributes: 0x01,
                ranges: rates
                    .iter()
                    .map(|&rate| SamplingFrequencySubrange {
                        min: rate,
                        max: rate,
                        res: 0,
                    })
                    .collect(),
                rate,
                valid: true,
                stall_set: false,
                after_set: None,
                writes: Vec::new(),
                validity_error: None,
                ranges_error: false,
            }
        }
    }
    impl SamplingFrequencyIo for FakeSource {
        fn source(&mut self) -> Option<Uac2ClockSource> {
            self.controls.map(|controls| Uac2ClockSource {
                attributes: self.attributes,
                controls,
            })
        }
        fn read_ranges(&mut self) -> Result<Vec<SamplingFrequencySubrange>, String> {
            if self.ranges_error {
                return Err("Failed to read sampling-frequency range: Pipe error".into());
            }
            Ok(self.ranges.clone())
        }
        fn read_rate(&mut self) -> Result<u32, String> {
            Ok(self.rate)
        }
        fn write_rate(&mut self, rate: u32) -> Result<(), String> {
            self.writes.push(rate);
            if self.stall_set {
                return Err("Failed to set sampling frequency: Pipe error".into());
            }
            self.rate = self.after_set.unwrap_or(rate);
            Ok(())
        }
        fn read_validity(&mut self) -> Result<bool, String> {
            match &self.validity_error {
                Some(error) => Err(error.clone()),
                None => Ok(self.valid),
            }
        }
        fn settle(&mut self, _: u64) {}
    }

    fn apply(source: &mut FakeSource, rate: u32) -> ClockApplyOutcome {
        apply_sampling_frequency_with(source, 0, 1, rate, 0, false, None)
    }

    // bmControls 0x05: SAM_FREQ read-only (0b01), CLOCK_VALID read-only (0b01).
    #[test]
    fn read_only_clock_at_its_rate_is_verified_without_a_set() {
        let mut source = FakeSource::new(0x05, &[48_000], 48_000);
        source.stall_set = true;
        let outcome = apply(&mut source, 48_000);
        assert!(
            source.writes.is_empty(),
            "SET_CUR sent: {:?}",
            source.writes
        );
        assert!(outcome.clock_ok && outcome.rate_verified);
        assert_eq!(outcome.reported_sample_rate, Some(48_000));
        assert!(!outcome.set_cur_succeeded && !outcome.write_attempted);
    }

    #[test]
    fn read_only_clock_at_another_rate_is_refused_with_its_rate() {
        // RANGE lists both rates, so only the CUR comparison can refuse it.
        let mut source = FakeSource::new(0x05, &[44_100, 48_000], 44_100);
        source.stall_set = true;
        let outcome = apply(&mut source, 48_000);
        assert!(
            source.writes.is_empty(),
            "SET_CUR sent: {:?}",
            source.writes
        );
        assert!(!outcome.clock_ok && !outcome.rate_verified);
        assert!(outcome.known_mismatch && !outcome.write_attempted);
        assert_eq!(outcome.reported_sample_rate, Some(44_100));
    }

    #[test]
    fn writable_clock_is_still_always_programmed() {
        let mut source = FakeSource::new(0x07, &[44_100, 48_000], 48_000);
        let outcome = apply(&mut source, 48_000);
        assert_eq!(source.writes, vec![48_000]);
        assert!(outcome.clock_ok && outcome.rate_verified && outcome.set_cur_succeeded);
    }

    fn apply_direct(source: &mut FakeSource, rate: u32) -> ClockApplyOutcome {
        apply_sampling_frequency_with(source, 0, 1, rate, 0, true, None)
    }

    // bmControls 0x07: SAM_FREQ programmable (0b11), CLOCK_VALID read-only.
    #[test]
    fn invalid_clock_after_programming_refuses_the_open() {
        let mut source = FakeSource::new(0x07, &[44_100, 48_000], 44_100);
        source.valid = false;
        let outcome = apply_direct(&mut source, 48_000);
        assert!(outcome.set_cur_succeeded && !outcome.rate_verified);
        assert!(outcome.clock_invalid, "{outcome:?}");
        assert!(matches!(
            programmed_clock_refusal(&outcome, 48_000),
            Some(Error::ClockUnverified {
                requested_hz: 48_000,
                reported_hz: Some(48_000)
            })
        ));
    }

    // CLK2-2: an exact read-back whose Clock Validity cannot be established
    // must not reach the FixedClock fallback, which would report it verified.
    // Linux returns -ENXIO when the advertised read fails
    // (references/linux/sound/usb/clock.c:279-287, 692-694; UAC2 5.2.5.1.2,
    // uac2_audio20.txt:5327-5332).
    #[test]
    fn programmed_clock_whose_validity_cannot_be_established_is_refused() {
        // CLOCK_VALID advertised (0b01) but its GET_CUR stalls.
        let mut stalled = FakeSource::new(0x07, &[44_100, 48_000], 44_100);
        stalled.validity_error = Some("Clock Validity GET_CUR failed: Pipe error".into());
        // CLOCK_VALID in the reserved encoding 0b10.
        let reserved = FakeSource::new(0x0b, &[44_100, 48_000], 44_100);
        for mut source in [stalled, reserved] {
            let outcome = apply(&mut source, 48_000);
            assert_eq!(source.writes.first(), Some(&48_000));
            assert!(outcome.set_cur_succeeded && !outcome.rate_verified);
            assert!(!outcome.clock_invalid, "{outcome:?}");
            assert!(
                matches!(
                    programmed_clock_refusal(&outcome, 48_000),
                    Some(Error::ClockUnverified {
                        requested_hz: 48_000,
                        reported_hz: Some(48_000)
                    })
                ),
                "{outcome:?}"
            );
        }
        // CLOCK_VALID not present (0b00) is assumed valid on the exact
        // read-back (clock.c:271-274), whether or not GET_RANGE answered, on
        // a programmable and on a read-only clock alike.
        for (controls, ranges_error) in [(0x03, false), (0x03, true), (0x01, true)] {
            let mut unreported = FakeSource::new(controls, &[44_100, 48_000], 48_000);
            unreported.ranges_error = ranges_error;
            let outcome = apply(&mut unreported, 48_000);
            assert!(outcome.clock_ok && outcome.rate_verified, "{outcome:?}");
            assert!(!outcome.validity_unestablished);
            assert!(programmed_clock_refusal(&outcome, 48_000).is_none());
        }
    }

    #[test]
    fn read_only_clock_reporting_invalid_is_refused() {
        let mut source = FakeSource::new(0x05, &[44_100, 48_000], 48_000);
        source.valid = false;
        let outcome = apply(&mut source, 48_000);
        assert!(source.writes.is_empty());
        assert!(outcome.clock_invalid && !outcome.clock_ok);
        assert!(programmed_clock_refusal(&outcome, 48_000).is_some());
    }

    // ALSA clock.c:197-207: single rate, terminal -> source, not external.
    #[test]
    fn single_rate_direct_internal_clock_reporting_invalid_opens() {
        let mut source = FakeSource::new(0x07, &[48_000], 48_000);
        source.valid = false;
        let outcome = apply_direct(&mut source, 48_000);
        assert!(outcome.clock_ok && outcome.rate_verified, "{outcome:?}");
        assert!(!outcome.clock_invalid);
        assert!(programmed_clock_refusal(&outcome, 48_000).is_none());
    }

    #[test]
    fn single_rate_exception_needs_every_alsa_condition() {
        let refused = |mut source: FakeSource, direct: bool| {
            source.valid = false;
            let outcome = apply_sampling_frequency_with(&mut source, 0, 1, 48_000, 0, direct, None);
            outcome.clock_invalid && programmed_clock_refusal(&outcome, 48_000).is_some()
        };
        // Behind a selector or multiplier.
        assert!(refused(FakeSource::new(0x07, &[48_000], 48_000), false));
        // External clock type (bmAttributes D1..0 = 0b00).
        let mut external = FakeSource::new(0x07, &[48_000], 48_000);
        external.attributes = 0x00;
        assert!(refused(external, true));
        // More than one rate.
        assert!(refused(
            FakeSource::new(0x07, &[44_100, 48_000], 48_000),
            true
        ));
        // A continuous range is not a single rate.
        let mut continuous = FakeSource::new(0x07, &[], 48_000);
        continuous.ranges = vec![SamplingFrequencySubrange {
            min: 48_000,
            max: 96_000,
            res: 1,
        }];
        assert!(refused(continuous, true));
    }

    // The post-alternate check uses the same verdict (stream_open).
    #[test]
    fn active_validity_verdict_follows_alsa() {
        let source = |attributes, controls| {
            Some(Uac2ClockSource {
                attributes,
                controls,
            })
        };
        let unused = || -> bool { panic!("exception consulted without a FALSE reading") };
        assert_eq!(
            programmed_clock_validity(source(1, 0x03), unused, || panic!("no control to read")),
            ProgrammedClockValidity::Unreported
        );
        assert_eq!(
            programmed_clock_validity(source(1, 0x0b), unused, || Ok(true)),
            ProgrammedClockValidity::Unavailable("clock validity access is reserved".into())
        );
        assert_eq!(
            programmed_clock_validity(source(1, 0x07), unused, || Ok(true)),
            ProgrammedClockValidity::Valid
        );
        assert_eq!(
            programmed_clock_validity(source(1, 0x07), || false, || Ok(false)),
            ProgrammedClockValidity::Invalid
        );
        assert_eq!(
            programmed_clock_validity(source(1, 0x07), || true, || Ok(false)),
            ProgrammedClockValidity::AssumedValid
        );
        assert_eq!(
            programmed_clock_validity(source(0, 0x07), || true, || Ok(false)),
            ProgrammedClockValidity::Invalid
        );
        assert!(matches!(
            programmed_clock_validity(source(1, 0x07), unused, || Err("stall".into())),
            ProgrammedClockValidity::Unavailable(_)
        ));
        // Malformed-descriptor fallback: no exception without the descriptor.
        assert_eq!(
            programmed_clock_validity(None, || true, || Ok(false)),
            ProgrammedClockValidity::Invalid
        );
        assert_eq!(
            programmed_clock_validity(None, unused, || Err("stall".into())),
            ProgrammedClockValidity::Unreported
        );
    }

    #[test]
    fn single_discrete_rate_matches_alsa_nr_rates_one() {
        let range = |min, max, res| SamplingFrequencySubrange { min, max, res };
        assert!(single_discrete_rate(&[range(48_000, 48_000, 0)]));
        assert!(single_discrete_rate(&[
            range(48_000, 48_000, 0),
            range(48_000, 48_000, 0)
        ]));
        assert!(!single_discrete_rate(&[]));
        assert!(!single_discrete_rate(&[
            range(44_100, 44_100, 0),
            range(48_000, 48_000, 0)
        ]));
        assert!(!single_discrete_rate(&[range(48_000, 96_000, 48_000)]));
    }

    #[test]
    fn only_a_terminal_to_source_path_is_a_direct_link() {
        use crate::clock_resolution::{ClockHop, ClockResolution};
        let hop = |id, kind| ClockHop { id, kind };
        let choice = |path, resolution| ClockChoice {
            control_interface: 0,
            source_id: 9,
            path,
            resolution,
        };
        let direct = choice(
            vec![hop(3, ClockHopKind::Terminal), hop(9, ClockHopKind::Source)],
            ClockResolution::Resolved,
        );
        assert!(terminal_links_source_directly(Some(&direct)));
        let selector = choice(
            vec![
                hop(3, ClockHopKind::Terminal),
                hop(
                    5,
                    ClockHopKind::Selector {
                        selected_pin: 1,
                        pin_count: 1,
                    },
                ),
                hop(9, ClockHopKind::Source),
            ],
            ClockResolution::Resolved,
        );
        assert!(!terminal_links_source_directly(Some(&selector)));
        let fallback = choice(
            vec![hop(9, ClockHopKind::Source)],
            ClockResolution::FallbackFirstSource,
        );
        assert!(!terminal_links_source_directly(Some(&fallback)));
        assert!(!terminal_links_source_directly(None));
    }

    // CLK2-1: capture prepares through the same set_sample_rate_v2v3 →
    // uac_clock_source_is_valid path as playback (clock.c:320-326, 692-694),
    // so the single-rate exception (clock.c:197-207) applies to capture and
    // duplex input too.
    #[test]
    fn capture_validity_takes_alsas_single_rate_exception() {
        use crate::clock_resolution::{ClockHop, ClockResolution};
        let hop = |id, kind| ClockHop { id, kind };
        let choice = |path| ClockChoice {
            control_interface: 0,
            source_id: 9,
            path,
            resolution: ClockResolution::Resolved,
        };
        let direct = choice(vec![
            hop(3, ClockHopKind::Terminal),
            hop(9, ClockHopKind::Source),
        ]);
        let selected = choice(vec![
            hop(3, ClockHopKind::Terminal),
            hop(
                5,
                ClockHopKind::Selector {
                    selected_pin: 1,
                    pin_count: 1,
                },
            ),
            hop(9, ClockHopKind::Source),
        ]);
        let range = |min, max, res| SamplingFrequencySubrange { min, max, res };
        let single = || Ok(vec![range(48_000, 48_000, 0)]);
        let two = || Ok(vec![range(44_100, 44_100, 0), range(48_000, 48_000, 0)]);
        let source = |attributes, controls| Uac2ClockSource {
            attributes,
            controls,
        };
        let unread = || -> Result<Vec<SamplingFrequencySubrange>, String> {
            panic!("RANGE is read only after a FALSE reading")
        };
        // Internal fixed clock (bmAttributes D1..0 = 0b01), validity readable.
        let internal = source(1, 0x07);
        assert_eq!(
            capture_clock_validity(internal, Some(&direct), single, || Ok(false)),
            Ok(true)
        );
        assert_eq!(
            capture_clock_validity(internal, Some(&direct), unread, || Ok(true)),
            Ok(true)
        );
        // Each condition of clock.c:203-206 is needed.
        let invalid = Ok(false);
        assert_eq!(
            capture_clock_validity(source(0, 0x07), Some(&direct), single, || Ok(false)),
            invalid
        );
        assert_eq!(
            capture_clock_validity(internal, Some(&selected), single, || Ok(false)),
            invalid
        );
        assert_eq!(
            capture_clock_validity(internal, None, single, || Ok(false)),
            invalid
        );
        assert_eq!(
            capture_clock_validity(internal, Some(&direct), two, || Ok(false)),
            invalid
        );
        assert_eq!(
            capture_clock_validity(
                internal,
                Some(&direct),
                || Err("stall".into()),
                || { Ok(false) }
            ),
            invalid
        );
        // A failed read is not FALSE: no exception (clock.c:279-287).
        assert_eq!(
            capture_clock_validity(internal, Some(&direct), unread, || Err("stall".into())),
            Err("stall".to_string())
        );
        // Unreported validity is not read; a reserved encoding refuses.
        assert_eq!(
            capture_clock_validity(source(1, 0x03), Some(&direct), unread, || {
                panic!("unreported validity must not be read")
            }),
            Ok(true)
        );
        assert_eq!(
            capture_clock_validity(source(1, 0x0b), Some(&direct), unread, || {
                panic!("reserved validity must not be read")
            }),
            Err("clock validity access is reserved".to_string())
        );
    }

    // Linux compares the raw GET_CUR with the request on a SWAP_RATES device
    // and only logs a mismatch (clock.c:672-677): the read-back is no proof.
    #[test]
    fn swap_rates_device_opens_unverified_whatever_get_cur_reports() {
        use crate::{DacConfig, DeviceInfo, QuirkPolicy};
        let context = super::super::context::SessionContext::unregistered();
        let _entered = context.enter();
        crate::settings::install(crate::settings::Settings::for_device(
            DacConfig {
                quirk_policy: QuirkPolicy::SourceBacked,
                ..DacConfig::default()
            },
            &DeviceInfo::new(0x3703, 0x2000, "NAI-24"),
        ));
        crate::settings::install_descriptor_identity(0x3703, 0x2000, 0x0100);
        for readback in [44_100, 48_000] {
            let mut source = FakeSource::new(0x07, &[44_100, 48_000], 48_000);
            source.after_set = Some(readback);
            let outcome = apply(&mut source, 44_100);
            assert_eq!(
                source.writes,
                vec![44_100],
                "one SET, partner sent below the trait"
            );
            assert!(outcome.set_cur_succeeded && !outcome.rate_verified && !outcome.clock_ok);
            assert_eq!(outcome.reported_sample_rate, None, "{outcome:?}");
            assert!(!outcome.known_mismatch && !outcome.clock_invalid);
            assert!(programmed_clock_refusal(&outcome, 44_100).is_none());
            // Admitted in the existing unverified tier, default config.
            assert!(settings().allow_unusable_clock_readback(false, true, true, None, false, false));
            assert!(!settings().allow_unusable_clock_readback(false, true, true, None, false, true));
        }
        // A clock that reports itself invalid still refuses (CLK-2).
        let mut source = FakeSource::new(0x07, &[44_100, 48_000], 48_000);
        source.valid = false;
        let outcome = apply(&mut source, 44_100);
        assert!(outcome.clock_invalid && programmed_clock_refusal(&outcome, 44_100).is_some());
    }

    fn install_swap_rates() {
        crate::settings::install(crate::settings::Settings::for_device(
            crate::DacConfig {
                quirk_policy: crate::QuirkPolicy::SourceBacked,
                ..crate::DacConfig::default()
            },
            &crate::DeviceInfo::new(0x3703, 0x2000, "NAI-24"),
        ));
        crate::settings::install_descriptor_identity(0x3703, 0x2000, 0x0100);
    }

    // "Never rate-verified" is absolute on a SWAP_RATES device: no path that
    // skips the SET (read-only, FIXED_RATE, multiplier) and no session report.
    #[test]
    fn swap_rates_device_is_never_reported_rate_verified() {
        let context = super::super::context::SessionContext::unregistered();
        let _entered = context.enter();
        install_swap_rates();
        let mut read_only = FakeSource::new(0x05, &[44_100, 48_000], 44_100);
        let outcome = apply(&mut read_only, 44_100);
        assert!(read_only.writes.is_empty());
        assert!(!outcome.rate_verified && !outcome.clock_ok, "{outcome:?}");
        assert!(programmed_clock_refusal(&outcome, 44_100).is_some());
        // The multiplier branch's verified outcome is withheld the same way.
        let verified = ClockApplyOutcome {
            clock_ok: true,
            rate_verified: true,
            reported_sample_rate: Some(44_100),
            known_mismatch: false,
            set_cur_succeeded: false,
            write_attempted: false,
            uncertain_write_seen: false,
            clock_invalid: false,
            validity_unestablished: false,
            message: None,
        };
        let withheld = withhold_swap_rates_verification(verified);
        assert!(!withheld.rate_verified && !withheld.clock_ok);
        assert!(programmed_clock_refusal(&withheld, 44_100).is_some());
        // The session never records a verified clock for the device.
        *SESSION_STATE.lock() = Some(test_state(None));
        super::super::session::set_clock_verification(true, true, true, Some(44_100));
        assert!(
            !SESSION_STATE
                .lock()
                .as_ref()
                .unwrap()
                .clock_verification_passed
        );
    }

    // Final review, item 1: a requested rate is swapped on the wire
    // (clock.c:612-613); a value read back raw by GET_CUR (an original being
    // restored) is written back raw, or the device would land in the other
    // base-rate family on close.
    #[test]
    fn a_raw_original_is_restored_unswapped_and_a_request_is_swapped() {
        assert_eq!(SamFreqValue::Requested(44_100).wire(true), 48_000);
        assert_eq!(SamFreqValue::Requested(44_100).wire(false), 44_100);
        assert_eq!(SamFreqValue::Raw(44_100).wire(true), 44_100);
        assert_eq!(SamFreqValue::Raw(96_000).wire(false), 96_000);
    }

    // Playback route transactions prove a programmed source by an exact raw
    // read-back. On a SWAP_RATES device that is no proof, so they never
    // program the frequency there (the generic playback programming still
    // sets the swapped rate and opens unverified). The capture route
    // transaction programs through the swapping writer instead
    // (`a_swap_rates_capture_route_programs_its_source_once`).
    #[test]
    fn playback_route_transactions_never_program_a_swap_rates_clock() {
        assert!(route_frequency_program_refusal(true, true).is_err());
        assert!(route_frequency_program_refusal(true, false).is_ok());
        assert!(route_frequency_program_refusal(false, true).is_ok());
    }

    // Linux clock.c:551-571 (swap_base_rate), applied at 612-613.
    #[test]
    fn swap_rates_maps_each_base_rate_to_its_partner() {
        for (rate, partner) in [(44_100, 48_000), (88_200, 96_000), (176_400, 192_000)] {
            assert_eq!(swap_base_rate(rate), partner);
            assert_eq!(swap_base_rate(partner), rate);
            assert_eq!(sam_freq_control_rate(rate, true), partner);
            assert_eq!(sam_freq_control_rate(rate, false), rate);
        }
        for other in [0, 8_000, 32_000, 352_800, 384_000] {
            assert_eq!(swap_base_rate(other), other);
        }
    }

    #[test]
    fn malformed_descriptor_fallback_keeps_programming_the_clock() {
        let mut source = FakeSource::new(0x05, &[44_100, 48_000], 44_100);
        source.controls = None;
        let outcome = apply(&mut source, 48_000);
        assert_eq!(source.writes, vec![48_000]);
        assert!(outcome.clock_ok && outcome.rate_verified);
    }
}
