use super::*;
use crate::config::StartupVolume;
use crate::volume::StartupVolumeReport;
use crate::volume::{raw_to_db, VolumeRange as PublicVolumeRange, VolumeState};
use crate::volume_control::{
    plan_startup_attenuation, readback_matches, single_level, step_target_raw,
    HardwareVolumeSnapshot, VolumeCurve,
};

pub(super) fn playback_volume_curve() -> VolumeCurve {
    if settings().has(crate::Quirk::MixerPlaybackLinearVolume) {
        VolumeCurve::LinearAmplitude
    } else {
        VolumeCurve::Decibels {
            minimum_is_mute: settings().has(crate::Quirk::MixerPlaybackMinMute),
        }
    }
}

/// VOL-9 of the 2026-11-28 grounding review: how many times ALSA sends a
/// mixer control transfer that fails (`timeout = 10` in request_get_ctl_v1,
/// mixer.c:313-334, and in snd_usb_mixer_set_ctl_value, mixer.c:528-575).
const CONTROL_ATTEMPTS: usize = 10;

/// Whether `request` is a UAC1 GET (GET_CUR, GET_MIN, GET_MAX, GET_RES).
fn is_uac1_get(request: u8) -> bool {
    matches!(
        request,
        UAC1_REQUEST_GET_CUR | UAC1_REQUEST_GET_MIN | UAC1_REQUEST_GET_MAX | UAC1_REQUEST_GET_RES
    )
}

/// One Feature Unit control transfer, sent again as ALSA does (VOL-9): a UAC1
/// GET while it fails or returns fewer than `data.len()` bytes
/// (request_get_ctl_v1, mixer.c:321-334: "if (err >= val_len) ... else if
/// (err == -ETIMEDOUT) return err;"), a SET_CUR of any protocol while it fails
/// (snd_usb_mixer_set_ctl_value, mixer.c:565-575: "if (err >= 0) return 0;
/// else if (err == -ETIMEDOUT) return err;"), up to [`CONTROL_ATTEMPTS`]
/// times. A UAC2 GET is sent once (request_get_ctl_v2, mixer.c:351-381). A
/// timeout is never resent: the request may have reached the DAC and its
/// outcome is unknown, so the caller's failure handling (which counts a failed
/// SET at the louder of before and after) gets it at once. A vanished device
/// is not asked again either. Resending a SET sends the same value, so it never
/// writes anything the caller did not ask for, and every caller still verifies
/// a write by reading it back.
fn feature_unit_control_retrying(
    device: &UsbDevice,
    request_type: u8,
    request: u8,
    value: u16,
    index: u16,
    data: &mut [u8],
) -> std::io::Result<usize> {
    let setting = request_type & USB_DIR_IN == 0;
    let attempts = if setting || is_uac1_get(request) {
        CONTROL_ATTEMPTS
    } else {
        1
    };
    let mut last = None;
    for _ in 0..attempts {
        match device.feature_unit_control(request_type, request, value, index, data) {
            Ok(transferred) if setting || transferred >= data.len() => return Ok(transferred),
            Ok(transferred) => last = Some(Ok(transferred)),
            Err(error)
                if error.kind() == std::io::ErrorKind::TimedOut
                    || crate::error::is_device_gone(&error.to_string()) =>
            {
                return Err(error)
            }
            Err(error) => last = Some(Err(error)),
        }
    }
    // `attempts` is at least one, so `last` is set.
    last.unwrap_or(Ok(0))
}

pub(super) fn read_feature_unit_i16_control(
    device: &UsbDevice,
    interface_number: u8,
    feature_unit_id: u8,
    channel: u16,
    request: u8,
    control_selector: u16,
) -> Result<i16, String> {
    let request_type = USB_DIR_IN | USB_TYPE_CLASS | USB_RECIP_INTERFACE;
    let value = control_selector | (channel & 0xff);
    let index = (interface_number as u16) | ((feature_unit_id as u16) << 8);
    let mut data = [0u8; 2];
    let transferred = feature_unit_control_retrying(device, request_type, request, value, index, &mut data)
        .map_err(|error| format!(
            "USB volume read request=0x{request:02x} interface={interface_number} unit={feature_unit_id} channel={channel} selector=0x{control_selector:04x}: {error}"
        ))?;
    if transferred < data.len() {
        return Err(format!(
            "USB volume read request=0x{request:02x} interface={interface_number} unit={feature_unit_id} channel={channel} returned {} bytes, expected {}",
            transferred,
            data.len()
        ));
    }
    Ok(i16::from_le_bytes(data))
}

pub(super) fn write_feature_unit_i16_control(
    device: &UsbDevice,
    interface_number: u8,
    feature_unit_id: u8,
    channel: u16,
    control_selector: u16,
    value_raw: i16,
) -> Result<(), String> {
    let request_type = USB_DIR_OUT | USB_TYPE_CLASS | USB_RECIP_INTERFACE;
    let value = control_selector | (channel & 0xff);
    let index = (interface_number as u16) | ((feature_unit_id as u16) << 8);
    let mut data = value_raw.to_le_bytes();
    let transferred = feature_unit_control_retrying(device, request_type, UAC2_REQUEST_SET_CUR, value, index, &mut data)
        .map_err(|error| format!(
            "USB volume SET_CUR interface={interface_number} unit={feature_unit_id} channel={channel} selector=0x{control_selector:04x}: {error}"
        ))?;
    if transferred != data.len() {
        return Err(format!(
            "short USB volume SET_CUR interface={interface_number} unit={feature_unit_id} channel={channel}: {transferred}/{} bytes", data.len()
        ));
    }
    Ok(())
}

pub(super) fn read_feature_unit_bool_control(
    device: &UsbDevice,
    interface_number: u8,
    feature_unit_id: u8,
    channel: u16,
    protocol: AudioControlProtocol,
    control_selector: u16,
) -> Result<bool, String> {
    let request_type = USB_DIR_IN | USB_TYPE_CLASS | USB_RECIP_INTERFACE;
    let value = control_selector | (channel & 0xff);
    let index = (interface_number as u16) | ((feature_unit_id as u16) << 8);
    let mut data = [0u8; 1];
    let transferred = feature_unit_control_retrying(
        device,
        request_type,
        protocol.current_request(),
        value,
        index,
        &mut data,
    )
    .map_err(|error| format!(
            "USB mute {protocol:?} GET_CUR interface={interface_number} unit={feature_unit_id} channel={channel}: {error}"
        ))?;
    if transferred < data.len() {
        return Err(format!(
            "USB mute {protocol:?} GET_CUR interface={interface_number} unit={feature_unit_id} channel={channel} returned {} bytes, expected {}",
            transferred,
            data.len()
        ));
    }
    Ok(data[0] != 0)
}

pub(super) fn write_feature_unit_bool_control(
    device: &UsbDevice,
    interface_number: u8,
    feature_unit_id: u8,
    channel: u16,
    control_selector: u16,
    enabled: bool,
) -> Result<(), String> {
    let request_type = USB_DIR_OUT | USB_TYPE_CLASS | USB_RECIP_INTERFACE;
    let value = control_selector | (channel & 0xff);
    let index = (interface_number as u16) | ((feature_unit_id as u16) << 8);
    let mut data = [u8::from(enabled)];
    let transferred = feature_unit_control_retrying(device, request_type, UAC2_REQUEST_SET_CUR, value, index, &mut data)
        .map_err(|error| format!(
            "USB mute SET_CUR interface={interface_number} unit={feature_unit_id} channel={channel}: {error}"
        ))?;
    if transferred != data.len() {
        return Err(format!(
            "short USB mute SET_CUR interface={interface_number} unit={feature_unit_id} channel={channel}: {transferred}/{} bytes", data.len()
        ));
    }
    Ok(())
}

pub(super) fn read_feature_unit_volume_range(
    device: &UsbDevice,
    interface_number: u8,
    feature_unit_id: u8,
    channel: u16,
    protocol: AudioControlProtocol,
) -> Result<Vec<RawRange>, String> {
    if protocol != AudioControlProtocol::Uac1 {
        // Read the count first, then request exactly the advertised response.
        // Some DAC firmware rejects an oversized RANGE request.
        let request_type = USB_DIR_IN | USB_TYPE_CLASS | USB_RECIP_INTERFACE;
        let value = UAC2_FEATURE_UNIT_VOLUME_CONTROL | (channel & 0xff);
        let index = interface_number as u16 | (feature_unit_id as u16) << 8;
        let mut count_bytes = [0u8; 2];
        let transferred = device.feature_unit_control(
            request_type, UAC2_REQUEST_GET_RANGE, value, index,
            &mut count_bytes,
        ).map_err(|e| format!("USB volume RANGE count interface={interface_number} unit={feature_unit_id} channel={channel}: {e}"))?;
        if transferred != count_bytes.len() {
            return Err(format!("short USB volume RANGE count interface={interface_number} unit={feature_unit_id} channel={channel}: {transferred}/2 bytes"));
        }
        let count = u16::from_le_bytes(count_bytes) as usize;
        if !(1..=64).contains(&count) {
            return Err(format!("invalid USB volume RANGE count interface={interface_number} unit={feature_unit_id} channel={channel}: {count}"));
        }
        let mut data = [0u8; 386];
        let expected = 2 + count * 6;
        let transferred = device.feature_unit_control(
            request_type, UAC2_REQUEST_GET_RANGE, value, index,
            &mut data[..expected],
        ).map_err(|e| format!("USB volume RANGE interface={interface_number} unit={feature_unit_id} channel={channel}: {e}"))?;
        if transferred != expected {
            return Err(format!("short USB volume RANGE interface={interface_number} unit={feature_unit_id} channel={channel}: {transferred}/{expected} bytes"));
        }
        return parse_uac2_volume_ranges(&data[..transferred]);
    }
    let read = |request| {
        read_feature_unit_i16_control(
            device,
            interface_number,
            feature_unit_id,
            channel,
            request,
            UAC2_FEATURE_UNIT_VOLUME_CONTROL,
        )
    };
    let min = read(UAC1_REQUEST_GET_MIN)?;
    let max = read(UAC1_REQUEST_GET_MAX)?;
    // VOL-7: a UAC1 unit that fails GET_RES is taken at a resolution of 1, as
    // ALSA does (references/linux/sound/usb/mixer.c:462-465, get_ctl_range_v1:
    // "cval->res = 1; return 0;"). A finer lattice than the real one only
    // makes the DAC round, which the read-back tolerance of VOL-5 accepts in
    // the quieter direction. A DAC that is gone still fails.
    let resolution = match read(UAC1_REQUEST_GET_RES) {
        Ok(resolution) => resolution,
        Err(error) if !crate::error::is_device_gone(&error) => {
            log_warn!("[USB] {error}; resolution 1 is used (mixer.c get_ctl_range_v1)");
            1
        }
        Err(error) => return Err(error),
    };
    Ok(vec![RawRange {
        min,
        max,
        resolution,
    }
    .validate()?])
}

/// The range every channel can be set within, when two channels report
/// different ones: one subrange each, the same resolution, lattices that line
/// up, and an overlap with some span. Every step of the result is a step of
/// both. `None` when there is no such range (the unit is then not used; there
/// is no master volume to fall back to, because a unit with a writable master
/// volume is driven through it and its channel ranges are never read).
pub(super) fn intersect_channel_ranges(a: &[RawRange], b: &[RawRange]) -> Option<Vec<RawRange>> {
    let ([a], [b]) = (a, b) else {
        return None;
    };
    let step = i32::from(a.resolution.max(1));
    if a.resolution.max(1) != b.resolution.max(1)
        || (i32::from(a.min) - i32::from(b.min)) % step != 0
    {
        return None;
    }
    let min = a.min.max(b.min);
    let max = a.max.min(b.max);
    (min < max).then(|| {
        vec![RawRange {
            min,
            max,
            resolution: a.resolution,
        }]
    })
}

pub(super) fn build_hardware_volume_control_from_feature_unit(
    device: &UsbDevice,
    topology: &AudioControlTopology,
    feature_unit: &FeatureUnit,
) -> Result<Option<HardwareVolumeControl>, String> {
    if let Some(rule) = crate::quirk::feature_unit_channel_rule(device.vendor_id, device.product_id)
    {
        log_info!(
            "[USB] Feature unit {} of {:04x}:{:04x}: {rule:?} (mixer.c parse_audio_feature_unit)",
            feature_unit.b_unit_id,
            device.vendor_id,
            device.product_id
        );
    }
    let controls = unit_controls(device, feature_unit);
    // Every channel of the unit's own cluster, not the stream's width
    // (mixer.c:2228-2245; see `volume_channels`).
    let Some(volume_channels) = topology.protocol.volume_channels(&controls) else {
        return Ok(None);
    };
    let mut ranges = Vec::new();
    for &channel in &volume_channels {
        let channel_ranges = read_feature_unit_volume_range(
            device,
            topology.interface_number,
            feature_unit.b_unit_id,
            channel,
            topology.protocol,
        )?;
        if ranges.is_empty() {
            ranges = channel_ranges;
        } else if ranges != channel_ranges {
            // VOL-7: one level drives every channel, so it must be one every
            // channel can take. ALSA reads the range of the first channel in
            // the mask only (references/linux/sound/usb/mixer.c:1416-1425,
            // get_min_max_with_quirks); the intersection is never wider than
            // any channel's range (controller ruling, 2026-11-28 review).
            ranges = intersect_channel_ranges(&ranges, &channel_ranges).ok_or_else(|| {
                format!(
                    "per-channel USB volume ranges {ranges:?} and {channel_ranges:?} of unit {} have no common lattice",
                    feature_unit.b_unit_id
                )
            })?;
            log_info!(
                "[USB] Feature unit {}: per-channel volume ranges differ; the range all channels share is used: {ranges:?}",
                feature_unit.b_unit_id
            );
        }
    }
    let (ranges, curve_override, device_ranges) = correct_volume(device, feature_unit, ranges);
    let (min_volume_raw, max_volume_raw) = volume_bounds(&ranges);
    // ALSA skips a range with no span after its corrections (mixer.c:2020-2029).
    if min_volume_raw >= max_volume_raw {
        return Ok(None);
    }
    // Preserve positive absence separately from read-only/reserved mute capability.
    let mute_bits = feature_unit.bma_controls[0];
    let mute_absent = match topology.protocol {
        AudioControlProtocol::Uac1 => mute_bits & 1 == 0,
        AudioControlProtocol::Uac2 | AudioControlProtocol::Uac3 => mute_bits & 3 == 0,
    };
    let owner = context::current();
    if owner.player_original.lock().is_some() {
        owner.player_mute_absence.lock().insert(
            (topology.interface_number, feature_unit.b_unit_id),
            mute_absent,
        );
    }
    // Master mute only: muting one channel would not mute playback.
    let mute_channel = topology.protocol.writable(controls[0], 1).then_some(0);
    let resolution_raw = ranges
        .iter()
        .map(|range| range.resolution)
        .min()
        .unwrap_or(0);
    Ok(Some(HardwareVolumeControl {
        interface_number: topology.interface_number,
        feature_unit_id: feature_unit.b_unit_id,
        protocol: topology.protocol,
        volume_channels,
        ranges,
        mute_channel,
        min_volume_raw,
        max_volume_raw,
        resolution_raw,
        curve_override,
        device_ranges,
    }))
}

/// VOL-6 of the 2026-11-28 grounding review: ALSA's per-device correction of
/// this unit's range or dB scale (`crate::quirk::volume_correction`), where
/// its tier applies: a `Default` one under every policy, a `SourceBacked` one
/// only under `QuirkPolicy::SourceBacked` (the rule for hardware-unverified
/// ALSA device rules that change what is written). Returns the ranges to use,
/// the unit's curve, and the DAC's own ranges when they were replaced.
fn correct_volume(
    device: &UsbDevice,
    feature_unit: &FeatureUnit,
    ranges: Vec<RawRange>,
) -> (Vec<RawRange>, Option<VolumeCurve>, Option<Vec<RawRange>>) {
    let config = settings();
    let Some(correction) = crate::quirk::volume_correction(
        device.vendor_id,
        device.product_id,
        feature_unit.b_unit_id,
        config.manufacturer(),
        &ranges,
        config.has(crate::Quirk::MixerPlaybackMinMute),
    ) else {
        return (ranges, None, None);
    };
    let allowed = correction.tier == crate::quirk::CorrectionTier::Default
        || config.config.quirk_policy == crate::quirk::QuirkPolicy::SourceBacked;
    if !allowed {
        log_info!(
            "[USB] Feature unit {} of {:04x}:{:04x}: ALSA volume correction ({}) needs QuirkPolicy::SourceBacked; not applied",
            feature_unit.b_unit_id,
            device.vendor_id,
            device.product_id,
            correction.source
        );
        return (ranges, None, None);
    }
    log_info!(
        "[USB] Feature unit {} of {:04x}:{:04x}: ALSA volume correction ({}): range {:?} -> {:?}, scale {:?}",
        feature_unit.b_unit_id,
        device.vendor_id,
        device.product_id,
        correction.source,
        ranges,
        correction.ranges,
        correction.curve
    );
    let device_ranges = (correction.ranges != ranges).then_some(ranges);
    (correction.ranges, correction.curve, device_ranges)
}

/// The volume route of `terminal_link`: every candidate unit
/// ([`volume_unit_candidates`]) that has a usable volume control. The first is
/// the route's primary, the unit a single-unit walk found.
pub(super) fn discover_hardware_volume_control_for_terminal(
    device: &UsbDevice,
    topology: &AudioControlTopology,
    terminal_link: u8,
) -> Result<Option<HardwareVolumeRoute>, VolumeDiscoveryError> {
    let candidates = volume_unit_walk(device, topology, terminal_link);
    let mut unit_ids: Vec<u8> = candidates.units.iter().map(|unit| unit.b_unit_id).collect();
    unit_ids.sort_unstable();
    let unit_set = VolumeUnitSet {
        interface_number: topology.interface_number,
        unit_ids,
    };
    // Task 4 review, fix rounds 2 and 3: a failure names the unit set (so
    // settle_discovered_volume_route may keep an earlier route on the same
    // units) only when the descriptors alone accept the route. When they
    // already refuse it (a unit-free path into a controlled output or to a
    // listener output, or no one-unit-per-path set), no refusal keeps a route, also when a unit's
    // transfer failure is what the probing walk reports first.
    let retained_set = candidates.conflict.is_none().then(|| unit_set.clone());
    let mut units = Vec::new();
    let walk = walk_volume_paths(device, topology, terminal_link, |feature_unit| {
        match build_hardware_volume_control_from_feature_unit(device, topology, feature_unit) {
            Ok(Some(control)) => {
                units.push(control);
                Ok(UnitTake::Take)
            }
            // No volume to set here: the next unit on the path is offered.
            Ok(None) => Ok(UnitTake::PassOver),
            // A DAC that is gone fails the discovery: no other unit answers.
            Err(message) if crate::error::is_device_gone(&message) => Err(VolumeDiscoveryError {
                message,
                unit_set: retained_set.clone(),
            }),
            // VOL-7: one unit's failure does not stop ALSA building the other
            // Feature Units. ALSA skips a control whose range is invalid
            // (references/linux/sound/usb/mixer.c:2020-2029), but keeps one
            // whose GET_MIN/MAX failed: get_ctl_range_v1 returns -EAGAIN
            // (mixer.c:459, "handled by the caller later again"), the control
            // stays with the failsafe range MIN 0, MAX 1 (mixer.c:1406-1410)
            // and the check at mixer.c:2021 lets -EAGAIN through. Here such a
            // unit is not used at all, which is the safer choice: a unit whose
            // range is unknown cannot be lowered and verified. The next unit on
            // the path is offered; the walk refuses the route if the path has
            // none (`uncovered`), with or without IGNORE_CTL_ERROR.
            Err(error) => {
                log_warn!(
                    "[USB] Feature unit {} has no usable volume: {error}; the next unit on its path is tried",
                    feature_unit.b_unit_id
                );
                Ok(UnitTake::Failed(error))
            }
        }
    })?;
    if let Some((unit, error)) = walk.uncovered {
        return Err(VolumeDiscoveryError {
            message: format!(
                "feature unit {unit} could not be used ({error}) and no other unit lowers its path"
            ),
            unit_set: retained_set,
        });
    }
    // Task 4 review, fix round 2: a refusal the descriptors cause (a
    // unit-free path merging into a controlled output or reaching a listener
    // output, or no set with exactly one unit per path) is not a transient
    // failure. It names no unit
    // set, so settle_discovered_volume_route never keeps an earlier stream's
    // route on the same units for it: that route would report a cut on an
    // output this stream can reach unlowered.
    if let Some(message) = walk.conflict {
        return Err(VolumeDiscoveryError {
            message,
            unit_set: None,
        });
    }
    // Units a merge left out of the route (walk_volume_paths) were probed but
    // are not driven.
    units.retain(|control| {
        walk.units
            .iter()
            .any(|unit| unit.b_unit_id == control.feature_unit_id)
    });
    Ok(HardwareVolumeRoute::new(units, unit_set))
}

pub(super) fn discover_android_usb_hardware_volume_control(
    descriptors: &Device<Context>,
    device: &UsbDevice,
    terminal_link: Option<u8>,
    interface_number: u8,
    channels: u16,
    clock_interface: Option<u8>,
) -> Result<Option<HardwareVolumeRoute>, VolumeDiscoveryError> {
    let terminal =
        terminal_link.ok_or_else(|| "no playback terminal link for USB volume".to_string())?;
    let config = descriptors
        .active_config_descriptor()
        .map_err(|e| e.to_string())?;
    let is_adc3 = config
        .interfaces()
        .flat_map(|i| i.descriptors())
        .any(|d| d.interface_number() == interface_number && d.protocol_code() == 0x30);
    if is_adc3 {
        let claimed = wrap_android_usb_handle(device)?;
        if let Some(topology) = adc3_badd_volume_topology(
            descriptors,
            &claimed.handle,
            interface_number,
            terminal,
            channels,
        )? {
            // CAP-U2: FU 2 has a volume per channel of the cluster, whatever
            // the stream's width; discovery drives every one of them.
            return discover_hardware_volume_control_for_terminal(device, &topology, terminal);
        }
    }
    let topologies = parse_audio_control_topologies(descriptors)?;
    let matches: Vec<_> = topologies
        .iter()
        .filter(|topology| {
            clock_interface.map_or(true, |interface| topology.interface_number == interface)
                && (topology.protocol != AudioControlProtocol::Uac1
                    || topology.streaming_interfaces.contains(&interface_number))
                && (topology
                    .input_terminals
                    .iter()
                    .any(|input| input.b_terminal_id == terminal)
                    // VOL-11: a stream whose terminal this interface skipped
                    // as invalid still belongs here; it never matches another.
                    || topology.invalid_input_terminals.contains(&terminal))
        })
        .collect();
    if matches.len() != 1 {
        return Err("USB playback AudioControl topology is missing or ambiguous"
            .to_string()
            .into());
    }
    discover_hardware_volume_control_for_terminal(device, matches[0], terminal)
}

pub(super) fn refresh_android_usb_hardware_volume_snapshot(
    device: &UsbDevice,
    control: &HardwareVolumeControl,
) -> Result<HardwareVolumeSnapshot, String> {
    const GET_CUR_RETRIES: u32 = 3;
    const RETRY_DELAY_MS: u64 = 10;

    let mut last_err = None;
    for attempt in 0..GET_CUR_RETRIES {
        let read = read_hardware_volume_snapshot(
            &control.volume_channels,
            control.readable_ranges(),
            |channel| {
                read_feature_unit_i16_control(
                    device,
                    control.interface_number,
                    control.feature_unit_id,
                    channel,
                    control.protocol.current_request(),
                    UAC2_FEATURE_UNIT_VOLUME_CONTROL,
                )
            },
            || {
                control
                    .mute_channel
                    .map(|channel| {
                        read_feature_unit_bool_control(
                            device,
                            control.interface_number,
                            control.feature_unit_id,
                            channel,
                            control.protocol,
                            UAC2_FEATURE_UNIT_MUTE_CONTROL,
                        )
                    })
                    .transpose()
            },
        );
        match read {
            Ok(mut snapshot) => {
                let curve = control.curve();
                snapshot.db = curve.db(snapshot.raw, &control.ranges);
                snapshot.volume = curve.fraction(snapshot.raw, &control.ranges);
                if let Some(error) = &snapshot.mute_error {
                    log_warn!("[USB] Hardware volume remains available; optional mute unavailable: {error}");
                }
                return Ok(snapshot);
            }
            Err(e) => {
                dev_eprintln!("[VolFlow] GET_CUR attempt {} failed: {e}", attempt + 1);
                // A vanished device will not answer a retry.
                if crate::error::is_device_gone(&e) {
                    return Err(e);
                }
                last_err = Some(e);
                if attempt < GET_CUR_RETRIES - 1 {
                    std::thread::sleep(Duration::from_millis(RETRY_DELAY_MS));
                }
            }
        }
    }
    Err(last_err.unwrap_or_else(|| "GET_CUR failed with no error recorded".to_string()))
}

/// Hand-back originals are kept per (interface, Feature Unit, channel): a
/// unit adopted again with another channel set, range or curve is still the
/// same unit, whose channels keep the level they had before this library
/// first wrote to them.
impl crate::volume_control::OriginalKey for HardwareVolumeControl {
    fn same_unit(&self, other: &Self) -> bool {
        self.interface_number == other.interface_number
            && self.feature_unit_id == other.feature_unit_id
    }
    fn channels(&self) -> Vec<u16> {
        self.volume_channels.clone()
    }
    fn with_channels(&self, channels: &[u16]) -> Self {
        Self {
            volume_channels: channels.to_vec(),
            ..self.clone()
        }
    }
}

impl HardwareVolumeControl {
    /// Whether `other` drives the same Feature Unit the same way.
    pub(super) fn same_route(&self, other: &HardwareVolumeControl) -> bool {
        self.interface_number == other.interface_number
            && self.feature_unit_id == other.feature_unit_id
            && self.protocol == other.protocol
            && self.volume_channels == other.volume_channels
            && self.ranges == other.ranges
            && self.mute_channel == other.mute_channel
            && self.curve_override == other.curve_override
    }

    /// The dB scale of this unit: its VOL-6 correction, else the device's.
    pub(super) fn curve(&self) -> VolumeCurve {
        self.curve_override.unwrap_or_else(playback_volume_curve)
    }

    /// The ranges a level read back must lie in: the DAC's own where a VOL-6
    /// correction narrowed them (a level below a raised minimum is the DAC's
    /// state, which ALSA reads as the bottom step, mixer.c get_relative_value).
    pub(super) fn readable_ranges(&self) -> &[RawRange] {
        self.device_ranges.as_deref().unwrap_or(&self.ranges)
    }
}

/// The primary unit's snapshot, with the route's mute (muted only when every
/// unit reads muted), and the level every channel of each unit reads, in unit
/// order. A unit whose channels are split counts at its loudest channel.
pub(super) fn refresh_route_snapshot(
    device: &UsbDevice,
    route: &HardwareVolumeRoute,
) -> Result<(HardwareVolumeSnapshot, Vec<Vec<i16>>), String> {
    let mut snapshots = route
        .units()
        .iter()
        .map(|unit| refresh_android_usb_hardware_volume_snapshot(device, unit))
        .collect::<Result<Vec<_>, _>>()?;
    let raws = snapshots
        .iter()
        .map(|snapshot| snapshot.channels.clone())
        .collect();
    let mutes: Vec<_> = snapshots.iter().map(|snapshot| snapshot.muted).collect();
    let levels: Vec<f64> = snapshots.iter().map(|snapshot| snapshot.db).collect();
    let mut primary = snapshots.swap_remove(0);
    if mutes.len() > 1 {
        primary.muted = combined_mute(&mutes);
        // Review round 2, fix 1: the reported level is the loudest unit's, an
        // upper bound on every branch, also when the units are not in step
        // (a cut that stopped part-way, a knob on the DAC). `raw` stays the
        // primary's: it is what the next write starts from.
        if let Some(&db) = levels
            .iter()
            .max_by(|a, b| a.total_cmp(b))
            .filter(|&&db| db > primary.db)
        {
            primary.db = db;
            primary.volume = loudest_fraction(route, db);
        }
    }
    Ok((primary, raws))
}

/// Muted only when every unit reads muted, unmuted only when every unit reads
/// unmuted; otherwise unknown.
fn combined_mute(mutes: &[Option<bool>]) -> Option<bool> {
    match mutes.first().copied().flatten() {
        Some(first) if mutes.iter().all(|muted| *muted == Some(first)) => Some(first),
        _ => None,
    }
}

/// The 0..1 position of `db` on the primary's curve: that of the lowest
/// primary step at or above it.
fn loudest_fraction(route: &HardwareVolumeRoute, db: f64) -> f64 {
    if db == f64::NEG_INFINITY {
        return 0.0;
    }
    let primary = route.primary();
    primary
        .curve()
        .fraction(route.primary_at_least(db), &primary.ranges)
}

/// What a route really is at after a sequence stopped part-way: the loudest
/// level of any channel of any unit (an upper bound on every branch) and the combined
/// mute. A unit that cannot be read counts at `believed`, the level this library
/// last knew it at (the louder of before and target for a SET that failed, as
/// it may have reached the DAC). `None` when a unit is unknown either way.
fn honest_route_state(
    device: &UsbDevice,
    route: &HardwareVolumeRoute,
    believed: Option<&[Vec<i16>]>,
) -> Option<VolumeState> {
    let mut loudest = f64::NEG_INFINITY;
    let mut primary_raw = None;
    let mut mutes = Vec::new();
    for (index, unit) in route.units().iter().enumerate() {
        let levels = read_channel_volumes(device, unit)
            .ok()
            .or_else(|| believed.and_then(|known| known.get(index).cloned()))?;
        for &raw in &levels {
            loudest = loudest.max(unit.curve().db(raw, &unit.ranges));
        }
        if index == 0 {
            primary_raw = levels.iter().copied().max();
        }
        mutes.push(unit.mute_channel.and_then(|channel| {
            read_feature_unit_bool_control(
                device,
                unit.interface_number,
                unit.feature_unit_id,
                channel,
                unit.protocol,
                UAC2_FEATURE_UNIT_MUTE_CONTROL,
            )
            .ok()
        }));
    }
    let primary = route.primary();
    let fraction = match primary_raw {
        Some(raw) if primary.curve().db(raw, &primary.ranges) >= loudest => {
            primary.curve().fraction(raw, &primary.ranges)
        }
        _ => loudest_fraction(route, loudest),
    };
    Some(VolumeState {
        db: loudest,
        fraction,
        muted: combined_mute(&mutes),
    })
}

/// Publishes `state`, or forgets the cached level when it is unknown, so a
/// stale level that may be quieter than a branch is not left in place.
fn publish_or_forget(generation: u64, state: Option<VolumeState>) {
    match state {
        Some(state) => {
            let _ = publish_hardware_volume_snapshot(generation, state);
        }
        None => {
            if let Some(current) = SESSION_STATE
                .lock()
                .as_mut()
                .filter(|current| current.hardware_volume_generation == generation)
            {
                current.hardware_volume_state = None;
            }
        }
    }
}
pub(super) fn volume_state_of(snapshot: &HardwareVolumeSnapshot) -> VolumeState {
    VolumeState {
        db: snapshot.db,
        fraction: snapshot.volume,
        muted: snapshot.muted,
    }
}

/// Reads the level every channel of every unit holds and writes each unit's
/// target (`targets`, in unit order) to its channels, with best-effort rollback
/// of everything already written if one write fails, then verifies by reading
/// every unit back. Caller holds HARDWARE_VOLUME_MUTEX.
pub(super) fn apply_android_usb_hardware_volume(
    device: &UsbDevice,
    route: &HardwareVolumeRoute,
    generation: u64,
    targets: &[i16],
    keep_quieter: bool,
) -> Result<HardwareVolumeSnapshot, String> {
    let primary = route.primary();
    dev_eprintln!(
        "[VolFlow] min={} max={} res={} -> raw={targets:?}",
        primary.min_volume_raw,
        primary.max_volume_raw,
        primary.resolution_raw
    );
    // Snapshot every channel before a grouped write, for best-effort rollback.
    let previous = route
        .units()
        .iter()
        .map(|unit| read_channel_volumes(device, unit))
        .collect::<Result<Vec<_>, _>>()?;
    let multi = route.units().len() > 1;
    // Review round 4, fixes 1 and 2: with `keep_quieter` (the bottom of the
    // control, a step down) each channel takes the lower of its target and
    // the level it reads now, so no channel is raised, and a channel at CUR
    // 0x8000 (silence, below MIN: UAC2 5.2.5.7.2) stays silent rather than
    // rising to MIN. The clamp uses the same read as the rollback below.
    let channel_targets: Vec<Vec<i16>> = previous
        .iter()
        .zip(targets)
        .map(|(channels, &target)| {
            channels
                .iter()
                .map(|&now| {
                    if keep_quieter {
                        target.min(now)
                    } else {
                        target
                    }
                })
                .collect()
        })
        .collect();
    // What each channel is at, as far as this library knows.
    let mut believed = previous.clone();
    let mut written: Vec<(usize, usize)> = Vec::new();
    for (unit_index, (unit, unit_targets)) in route.units().iter().zip(&channel_targets).enumerate()
    {
        for (channel_index, &channel) in unit.volume_channels.iter().enumerate() {
            let unchanged = SESSION_STATE
                .lock()
                .as_ref()
                .is_some_and(|current| current.hardware_volume_generation == generation);
            if !unchanged {
                let error = "USB volume route changed before write".to_string();
                return stop_route_write(
                    device,
                    route,
                    generation,
                    &previous,
                    &channel_targets,
                    &written,
                    believed,
                    error,
                );
            }
            let target = unit_targets[channel_index];
            // On a route of several units a channel already at its target is
            // not written (a silent primary is never sent the silence code).
            // On one unit only a channel kept below its target is skipped (a
            // silent one), so every other one-unit transfer is as before.
            if previous[unit_index][channel_index] == target
                && (multi || target != targets[unit_index])
            {
                continue;
            }
            written.push((unit_index, channel_index));
            if let Err(error) = write_feature_unit_i16_control(
                device,
                unit.interface_number,
                unit.feature_unit_id,
                channel,
                UAC2_FEATURE_UNIT_VOLUME_CONTROL,
                target,
            ) {
                // VOL2-1 (second grounding pass): one unit stops the same way
                // as several (ruling 12). Its channels are written one by one
                // (the CN in wValue names one channel: UAC2 5.2.2, UAC1
                // 5.2.2.4.1 first form; ALSA too, mixer.c:1611-1631
                // mixer_ctl_feature_put), so a later channel's failure leaves the earlier ones at the
                // new level: a raise is put back, a cut is kept, and the louder
                // channel is published. Returning here, as 093c3e2 did for one
                // unit, left a raised channel louder than the cached level.
                // The SET may have reached the DAC: count the louder of both.
                let known = &mut believed[unit_index][channel_index];
                *known = (*known).max(target);
                return stop_route_write(
                    device,
                    route,
                    generation,
                    &previous,
                    &channel_targets,
                    &written,
                    believed,
                    error,
                );
            }
            // Not confirmed by a read yet (review round 3, fix 1): the unit may
            // still be at the louder of before and after.
            let known = &mut believed[unit_index][channel_index];
            *known = (*known).max(target);
        }
    }

    // VOL2-1: a read-back that fails, or disagrees, stops one unit the same
    // way as several (ruling 12).
    let (snapshot, raws) = match refresh_route_snapshot(device, route) {
        Ok(read) => read,
        Err(error) => {
            return stop_route_write(
                device,
                route,
                generation,
                &previous,
                &channel_targets,
                &written,
                believed,
                error,
            )
        }
    };
    // What the read-back observed is what each channel is at.
    for (known, read) in believed.iter_mut().zip(&raws) {
        if known.len() == read.len() {
            known.copy_from_slice(read);
        }
    }
    for ((unit, channels), read) in route.units().iter().zip(&channel_targets).zip(&raws) {
        // VOL-5: the DAC may round down by up to one step (readback_matches);
        // the snapshot published is what it reads, never the target. Every
        // channel is checked against its own target: a step down keeps a
        // quieter channel where it is, so the targets of one unit may differ.
        // Both come from the unit's volume channels, in the same order.
        let mismatch = channels
            .iter()
            .zip(read)
            .find(|&(&expected, &raw)| {
                !crate::volume_control::readback_matches(expected, raw, &unit.ranges)
            })
            .map(|(&expected, &raw)| (expected, raw));
        if let Some((target, raw)) = mismatch {
            dev_eprintln!(
                "[VolFlow] post-SET_CUR volume mismatch on unit {}: expected raw {target} got {raw}",
                unit.feature_unit_id
            );
            let error = if multi {
                format!(
                    "volume verification failed on feature unit {}: wrote raw {target}, the DAC reads {raw}",
                    unit.feature_unit_id
                )
            } else {
                format!("volume verification failed: wrote raw {target}, the DAC reads {raw}")
            };
            return stop_route_write(
                device,
                route,
                generation,
                &previous,
                &channel_targets,
                &written,
                believed,
                error,
            );
        }
    }
    Ok(snapshot)
}

/// A volume write stopped part-way (a failed SET, a route change, a read-back
/// that failed or disagrees), on one unit or several (VOL2-1 of the second
/// grounding pass: a one-unit route's channels are written one by one too).
/// Review rounds 1 and 2: channels that
/// were being raised are put back, best effort; channels that were being
/// lowered keep the progress made (a branch the user turned down is not turned
/// back up). Then the honest state is published: the loudest unit's level,
/// from a fresh read or, for a unit that cannot be read, from what this
/// library last knew. Returns `error`.
#[allow(clippy::too_many_arguments)]
fn stop_route_write(
    device: &UsbDevice,
    route: &HardwareVolumeRoute,
    generation: u64,
    previous: &[Vec<i16>],
    targets: &[Vec<i16>],
    written: &[(usize, usize)],
    mut believed: Vec<Vec<i16>>,
    error: String,
) -> Result<HardwareVolumeSnapshot, String> {
    for &(unit_index, channel_index) in written {
        let unit = &route.units()[unit_index];
        let was = previous[unit_index][channel_index];
        if targets[unit_index][channel_index] <= was {
            continue;
        }
        if write_feature_unit_i16_control(
            device,
            unit.interface_number,
            unit.feature_unit_id,
            unit.volume_channels[channel_index],
            UAC2_FEATURE_UNIT_VOLUME_CONTROL,
            was,
        )
        .is_ok()
        {
            // Unconfirmed as well: it moves the belief up, never down.
            let known = &mut believed[unit_index][channel_index];
            *known = (*known).max(was);
        }
    }
    publish_or_forget(
        generation,
        honest_route_state(device, route, Some(&believed)),
    );
    Err(error)
}
/// The route the next write or read applies to.
fn volume_route() -> Result<(SessionState, HardwareVolumeRoute), String> {
    let state = SESSION_STATE
        .lock()
        .as_ref()
        .cloned()
        .ok_or_else(|| "no DAC is open".to_string())?;
    let route = state
        .hardware_volume_control
        .clone()
        .ok_or_else(|| "the DAC has no usable hardware volume control".to_string())?;
    Ok((state, route))
}

/// Whether the DAC has a usable hardware volume control right now.
pub(crate) fn has_hardware_volume() -> bool {
    SESSION_STATE
        .lock()
        .as_ref()
        .is_some_and(|state| state.hardware_volume_control.is_some())
}

pub(crate) fn hardware_volume_range() -> Option<PublicVolumeRange> {
    let guard = SESSION_STATE.lock();
    let route = guard.as_ref()?.hardware_volume_control.as_ref()?;
    Some(volume_range_of(route))
}

/// The range a route's control reports, on its primary unit's own scale (a
/// VOL-6 correction included). `hardware_volume_range` and `capabilities`
/// both report this one (Task 4 review, fix round 1).
pub(super) fn volume_range_of(route: &HardwareVolumeRoute) -> PublicVolumeRange {
    let control = route.primary();
    let min_raw = route.primary_floor_raw();
    let curve = control.curve();
    PublicVolumeRange {
        min_db: curve.range_db(min_raw, &control.ranges),
        max_db: curve.range_db(control.max_volume_raw, &control.ranges),
        // Steps of a mapped, table or linear scale are not one size in dB.
        res_db: if !curve.is_decibels() {
            0.0
        } else {
            raw_to_db(control.resolution_raw.max(1))
        },
    }
}

/// The last level this library read or wrote.
pub(crate) fn cached_volume_state() -> Option<VolumeState> {
    SESSION_STATE.lock().as_ref()?.hardware_volume_state
}

/// Reads the live level from the DAC.
pub(crate) fn read_volume_state() -> Result<VolumeState, String> {
    let _hold = HARDWARE_VOLUME_MUTEX.lock();
    let (state, route) = volume_route()?;
    let (snapshot, _) = refresh_route_snapshot(&state.device, &route)
        .inspect_err(|e| set_hardware_volume_error(Some(e.clone())))?;
    let volume = volume_state_of(&snapshot);
    publish_hardware_volume_snapshot(state.hardware_volume_generation, volume)?;
    Ok(volume)
}

/// Sets the primary unit to `target_raw` and every other unit to follow it.
/// `step_up` is a step up: the host asked to raise the level, also from
/// silence to the floor. Caller holds HARDWARE_VOLUME_MUTEX.
fn write_volume_raw_locked(
    state: &SessionState,
    route: &HardwareVolumeRoute,
    target_raw: i16,
    step_up: bool,
) -> Result<VolumeState, String> {
    let floor = route.primary_floor_raw();
    // A level at or below the floor (set_db(-inf) and set_fraction(0) map to
    // MIN, which is the floor on one unit) is the bottom of the control.
    let bottom = !step_up && target_raw <= floor;
    // Never below what every unit can follow (review fix 2). A one-unit route
    // has no such floor.
    let target_raw = if route.units().len() > 1 {
        target_raw.max(floor)
    } else {
        target_raw
    };
    let targets = route.targets(target_raw);
    // Review round 4, fixes 1 and 2: at the bottom every unit, the primary
    // included, keeps its level where that is quieter than its target, as a
    // step down does (round 3, fix 3). A silent unit is never lifted out of
    // silence, on one unit or several, and no unit is raised to the floor.
    write_targets_locked(state, route, &targets, bottom)
}

/// Writes one level per unit (`targets`, in unit order) and publishes the
/// state read back. With `keep_quieter`, a channel already below its target
/// stays where it is. Caller holds HARDWARE_VOLUME_MUTEX.
fn write_targets_locked(
    state: &SessionState,
    route: &HardwareVolumeRoute,
    targets: &[i16],
    keep_quieter: bool,
) -> Result<VolumeState, String> {
    let snapshot = apply_android_usb_hardware_volume(
        &state.device,
        route,
        state.hardware_volume_generation,
        targets,
        keep_quieter,
    )
    .inspect_err(|e| {
        dev_eprintln!("[VolFlow] SET_CUR failed: {e}");
        set_hardware_volume_error(Some(e.clone()));
    })?;
    let volume = volume_state_of(&snapshot);
    publish_hardware_volume_snapshot(state.hardware_volume_generation, volume)?;
    dev_eprintln!("[VolFlow] SET_CUR OK: {:.2} dB", volume.db);
    Ok(volume)
}

pub(crate) fn write_volume_db(db: f64) -> Result<VolumeState, String> {
    let _hold = HARDWARE_VOLUME_MUTEX.lock();
    let (state, route) = volume_route()?;
    let primary = route.primary();
    let target_raw = primary.curve().target_db(db, &primary.ranges);
    write_volume_raw_locked(&state, &route, target_raw, false)
}

pub(crate) fn write_volume_fraction(fraction: f64) -> Result<VolumeState, String> {
    let _hold = HARDWARE_VOLUME_MUTEX.lock();
    let (state, route) = volume_route()?;
    let primary = route.primary();
    let target_raw = primary.curve().target_fraction(fraction, &primary.ranges);
    write_volume_raw_locked(&state, &route, target_raw, false)
}

/// Moves the level by `1/steps` of the 0..1 curve, and by at least one DAC
/// step, in the direction of `direction`'s sign. At the end of the range this
/// reads and returns the current level.
pub(crate) fn step_volume(direction: i8, steps: u8) -> Result<VolumeState, String> {
    let _hold = HARDWARE_VOLUME_MUTEX.lock();
    let (state, route) = volume_route()?;
    let (snapshot, channels) = refresh_route_snapshot(&state.device, &route)
        .inspect_err(|e| set_hardware_volume_error(Some(e.clone())))?;
    // Each unit at its loudest channel (the snapshot's own `raw` for the primary).
    let raws: Vec<i16> = channels
        .iter()
        .map(|levels| levels.iter().copied().max().unwrap_or(snapshot.raw))
        .collect();
    if direction == 0 {
        let volume = volume_state_of(&snapshot);
        publish_hardware_volume_snapshot(state.hardware_volume_generation, volume)?;
        return Ok(volume);
    }
    let ranges = &route.primary().ranges;
    let curve = route.primary().curve();
    // On a scale whose steps are not 1/256 dB the step is taken in fractions.
    let target_raw = if !curve.is_decibels() {
        let target = curve.target_fraction(
            snapshot.volume + f64::from(direction.signum()) / f64::from(steps.max(1)),
            ranges,
        );
        if target == snapshot.raw {
            crate::volume_control::adjacent_raw(snapshot.raw, direction, ranges)
        } else {
            target
        }
    } else {
        step_target_raw(snapshot.raw, snapshot.volume, direction, steps, ranges)
    };
    let multi = route.units().len() > 1;
    // The floor of a multi-unit route (review fix 2), but a step down never
    // raises the level (review round 2, fix 3: from the silence code, the
    // floor or the minimum would be louder).
    let target_raw = if multi {
        target_raw.max(route.primary_floor_raw())
    } else {
        target_raw
    };
    let target_raw = if direction < 0 && target_raw > snapshot.raw {
        snapshot.raw
    } else {
        target_raw
    };
    if multi && direction < 0 {
        // Review round 3, fix 3: a step down on a route of several units moves
        // each unit to its follow target or keeps it where it is if that is
        // quieter. Units out of step (a cut that stopped part-way) come down
        // even when the primary is already at the floor; no unit is raised.
        let targets: Vec<i16> = route
            .targets(target_raw)
            .into_iter()
            .zip(&raws)
            .map(|(target, &now)| target.min(now))
            .collect();
        if targets != raws {
            return write_targets_locked(&state, &route, &targets, true);
        }
    }
    if target_raw == snapshot.raw {
        let volume = volume_state_of(&snapshot);
        publish_hardware_volume_snapshot(state.hardware_volume_generation, volume)?;
        return Ok(volume);
    }
    if direction < 0 {
        // VOL2-1: a step down starts from the loudest channel and keeps a
        // channel that is already quieter (a cut that stopped part-way, ruling
        // 12) where it is, so it never raises a channel. With the channels in
        // step it writes exactly what it wrote before.
        return write_targets_locked(&state, &route, &route.targets(target_raw), true);
    }
    write_volume_raw_locked(&state, &route, target_raw, true)
}

/// Sets the master mute of every unit and verifies it by reading it back.
pub(crate) fn write_mute(muted: bool) -> Result<VolumeState, String> {
    let _hold = HARDWARE_VOLUME_MUTEX.lock();
    let (state, route) = volume_route()?;
    if !route.has_mute() {
        return Err("the DAC has no writable mute".to_string());
    }
    let multi = route.units().len() > 1;
    // Review round 2, fixes 2 and 5: only an unmute (the raising direction) on
    // a route of several units is rolled back, so only it reads the mutes
    // first. Muting reads nothing first, and a unit muted before another one
    // failed stays muted.
    let previous = if multi && !muted {
        route
            .units()
            .iter()
            .map(|unit| {
                read_feature_unit_bool_control(
                    &state.device,
                    unit.interface_number,
                    unit.feature_unit_id,
                    unit.mute_channel.unwrap_or(0),
                    unit.protocol,
                    UAC2_FEATURE_UNIT_MUTE_CONTROL,
                )
            })
            .collect::<Result<Vec<_>, _>>()?
    } else {
        Vec::new()
    };
    let stop = |count: usize, error: String| {
        for (unit, &was) in route.units().iter().zip(&previous).take(count) {
            let _ = write_feature_unit_bool_control(
                &state.device,
                unit.interface_number,
                unit.feature_unit_id,
                unit.mute_channel.unwrap_or(0),
                UAC2_FEATURE_UNIT_MUTE_CONTROL,
                was,
            );
        }
        publish_or_forget(
            state.hardware_volume_generation,
            honest_route_state(&state.device, &route, None),
        );
        Err(error)
    };
    for (index, unit) in route.units().iter().enumerate() {
        let mute_channel = unit
            .mute_channel
            .ok_or_else(|| "the DAC has no writable mute".to_string())?;
        if !SESSION_STATE.lock().as_ref().is_some_and(|current| {
            current.hardware_volume_generation == state.hardware_volume_generation
        }) {
            let error = "USB mute route changed before write".to_string();
            return if multi {
                stop(index, error)
            } else {
                Err(error)
            };
        }
        if let Err(error) = write_feature_unit_bool_control(
            &state.device,
            unit.interface_number,
            unit.feature_unit_id,
            mute_channel,
            UAC2_FEATURE_UNIT_MUTE_CONTROL,
            muted,
        ) {
            // The failed one too: the SET may have reached the DAC.
            if multi {
                return stop(index + 1, error);
            }
            // Follow-up F1 (hearing safety): a failed control transfer does
            // not say the DAC ignored it (a timeout can leave the SET
            // applied), so a failed unmute must not leave the cache saying
            // muted: it is forgotten, as after a failed read-back below. A
            // failed mute keeps the cache, which says muted only when a
            // read-back already confirmed it, so it never reports this mute.
            if !muted {
                publish_or_forget(state.hardware_volume_generation, None);
            }
            return Err(error);
        }
    }
    // Final review, item 2 (hearing safety): every SET above succeeded, so a
    // failed read-back leaves a mute state nothing verified. An unmute (the
    // raising direction) on several units is rolled back as a failed write
    // is; otherwise the cached state is forgotten, so it never keeps saying
    // muted while the DAC may be playing.
    let snapshot = match refresh_route_snapshot(&state.device, &route) {
        Ok((snapshot, _)) => snapshot,
        Err(error) if multi && !muted => return stop(route.units().len(), error),
        Err(error) => {
            publish_or_forget(state.hardware_volume_generation, None);
            return Err(error);
        }
    };
    // Publish the observed state even when mute readback fails or disagrees.
    // Healthy volume must remain usable, and an unknown mute must not stay cached.
    let volume = volume_state_of(&snapshot);
    publish_hardware_volume_snapshot(state.hardware_volume_generation, volume)?;
    if snapshot.muted != Some(muted) {
        let error = "USB mute write did not match readback".to_string();
        return if multi {
            stop(route.units().len(), error)
        } else {
            Err(error)
        };
    }
    Ok(volume)
}

/// Installs `control` as the route volume calls use, unless it is the route
/// already installed (then nothing changes, in-flight writes stay valid).
pub(super) fn install_volume_control(control: Option<HardwareVolumeRoute>) {
    let mut guard = SESSION_STATE.lock();
    let Some(state) = guard.as_mut() else {
        return;
    };
    let same = match (&state.hardware_volume_control, &control) {
        (Some(current), Some(new)) => current.same_route(new),
        (None, None) => true,
        _ => false,
    };
    if same {
        return;
    }
    state.hardware_volume_control = control;
    state.hardware_volume_generation = HARDWARE_VOLUME_GENERATION.fetch_add(1, Ordering::Relaxed);
    state.hardware_volume_state = None;
}

/// Finds the hardware volume control of the terminal a stream (or, at open, the
/// first playback stream) feeds, records the DAC's original level the first
/// time, and caches the current level. Failure only means "no hardware volume":
/// it is logged and never stops a stream.
pub(super) fn refresh_stream_volume_control(
    device: &UsbDevice,
    descriptors: &Device<Context>,
    terminal_link: Option<u8>,
    interface_number: u8,
    channels: u16,
    clock_interface: Option<u8>,
) {
    let _hold = HARDWARE_VOLUME_MUTEX.lock();
    let discovered = discover_android_usb_hardware_volume_control(
        descriptors,
        device,
        terminal_link,
        interface_number,
        channels,
        clock_interface,
    );
    settle_discovered_volume_route(device, discovered);
}

/// What a stream's volume discovery leaves installed. Caller holds
/// HARDWARE_VOLUME_MUTEX.
pub(super) fn settle_discovered_volume_route(
    device: &UsbDevice,
    discovered: Result<Option<HardwareVolumeRoute>, VolumeDiscoveryError>,
) {
    let route = match discovered {
        Ok(route) => {
            set_hardware_volume_error(if route.is_none() {
                Some("no writable volume on the active USB playback topology".to_string())
            } else {
                None
            });
            route
        }
        Err(error) => {
            log_error!("[USB] Hardware volume discovery failed: {}", error.message);
            // A failed rediscovery is not proof that the volume went away, so a
            // route on the same units (already lowered, read back) stays. On any
            // other units, or when the descriptors did not get as far as naming
            // them, the stream may play through a unit the start-up step never
            // lowered: the route goes, so the required-volume guard
            // (`ensure_volume_if_required`, decisions-volume.md §11) refuses it.
            // No ALSA counterpart: ALSA has no start-up attenuation.
            let same_units = SESSION_STATE
                .lock()
                .as_ref()
                .and_then(|state| state.hardware_volume_control.as_ref())
                .zip(error.unit_set.as_ref())
                .is_some_and(|(installed, resolved)| installed.unit_set() == resolved);
            if !same_units {
                install_volume_control(None);
            }
            set_hardware_volume_error(Some(error.message));
            return;
        }
    };
    adopt_volume_control(device, route);
}

/// Installs what discovery found as the route volume calls use, records the
/// original level of every unit and runs the start-up step on every unit before
/// anything can play through it, then caches the level. A route whose start-up
/// step fails on any unit is not offered: the branch behind that unit would
/// play at whatever the DAC had. Caller holds HARDWARE_VOLUME_MUTEX.
pub(super) fn adopt_volume_control(device: &UsbDevice, route: Option<HardwareVolumeRoute>) {
    install_volume_control(route.clone());
    let Some(route) = route else {
        log_info!("[USB] No hardware volume control discovered");
        return;
    };
    for control in route.units() {
        // Before any write of this library's own.
        note_original_hardware_volume(device, control);
        log_info!(
            "[USB] Hardware volume control found: feature_unit={}, interface={}, min={}, max={}, res={}, protocol={:?}, channels={:?}, mute_channel={:?}",
            control.feature_unit_id,
            control.interface_number,
            control.min_volume_raw,
            control.max_volume_raw,
            control.resolution_raw,
            control.protocol,
            control.volume_channels,
            control.mute_channel
        );
    }
    // The start-up step, once per route and session, before anything can be
    // played through it. A route that comes back (the stream's terminal is the
    // one found at open) keeps the level the host has set since.
    if startup_volume_pending(&route) {
        match run_startup_volume(device, &route) {
            Ok(status) => {
                log_info!(
                    "[USB] Start-up volume: original {:?} dB, now {:?} dB, limit {:.2} dB{}",
                    status.report.original_db,
                    status.report.applied_db,
                    status.report.limit_db,
                    if status.report.clamped_to_minimum {
                        " (clamped to the DAC's minimum)"
                    } else {
                        ""
                    },
                );
                set_startup_volume(status);
            }
            Err(error) => {
                // Without a verified, safe level the control is not offered:
                // a stream through it would play at whatever the DAC had.
                log_error!("[USB] Start-up volume protection failed, the volume control is unusable: {error}");
                install_volume_control(None);
                set_hardware_volume_error(Some(format!(
                    "start-up volume protection failed: {error}"
                )));
                return;
            }
        }
    }
    let generation = SESSION_STATE
        .lock()
        .as_ref()
        .map(|state| state.hardware_volume_generation)
        .unwrap_or_default();
    match refresh_route_snapshot(device, &route) {
        Ok((snapshot, _)) => {
            let volume = volume_state_of(&snapshot);
            log_info!(
                "[USB] Hardware volume initial: {:.2} dB (raw {}), muted={:?}",
                volume.db,
                snapshot.raw,
                volume.muted
            );
            let _ = publish_hardware_volume_snapshot(generation, volume);
        }
        Err(error) => {
            log_error!(
                "[USB] Failed to read the hardware volume of feature unit {} on interface {}: {}",
                route.primary().feature_unit_id,
                route.primary().interface_number,
                error
            );
            install_volume_control(None);
            set_hardware_volume_error(Some(error));
        }
    }
}

/// At open, before any stream: finds the volume control through the first PCM
/// playback stream so volume works without one.
pub(crate) fn discover_idle_volume_control() {
    let Some(device) = SESSION_STATE
        .lock()
        .as_ref()
        .map(|state| state.device.clone())
    else {
        return;
    };
    let usb_device = {
        let guard = IDLE_LOCK.lock();
        match guard.as_ref() {
            Some(lock) => lock.handle.device(),
            None => return,
        }
    };
    let Some((interface_number, terminal_link, channels)) = first_playback_stream(&usb_device)
    else {
        return;
    };
    refresh_stream_volume_control(
        &device,
        &usb_device,
        Some(terminal_link),
        interface_number,
        channels,
        None,
    );
}

pub(super) fn original_volume_device_key(device: &UsbDevice) -> String {
    if let Some(key) = context::current().volume_key() {
        return key;
    }
    format!(
        "{}:{:04x}:{:04x}",
        device.device_name.as_deref().unwrap_or_default(),
        device.vendor_id,
        device.product_id
    )
}

pub(super) fn read_channel_volumes(
    device: &UsbDevice,
    control: &HardwareVolumeControl,
) -> Result<Vec<i16>, String> {
    control
        .volume_channels
        .iter()
        .map(|&channel| {
            read_feature_unit_i16_control(
                device,
                control.interface_number,
                control.feature_unit_id,
                channel,
                control.protocol.current_request(),
                UAC2_FEATURE_UNIT_VOLUME_CONTROL,
            )
        })
        .collect()
}

/// Remembers the level every channel of a DAC has the first time its volume
/// control is found during an attachment, which is before this library has
/// written to it. Kept per (interface, unit, channel): a channel already on
/// record keeps its first original, so a unit adopted again with more
/// channels records only the new ones, never this library's own level.
/// Caller holds HARDWARE_VOLUME_MUTEX.
pub(super) fn note_original_hardware_volume(device: &UsbDevice, control: &HardwareVolumeControl) {
    let key = original_volume_device_key(device);
    let player = context::current().player_original.lock().clone();
    let player_needs_capture = player.as_ref().is_some_and(|state| {
        let state = state.lock();
        !state.sealed
            && !state
                .controls
                .iter()
                .any(|record| record.route.same_route(control))
    });
    let legacy_recorded = ORIGINAL_HARDWARE_VOLUME
        .lock()
        .is_route_recorded(&key, control);
    if !player_needs_capture && legacy_recorded {
        return;
    }

    // The Player snapshot is taken under the same hardware mutex and before
    // startup attenuation. Failure stays unknown and is never replaced by a
    // later session's mutated readback.
    let channels = read_channel_volumes(device, control);
    if player_needs_capture {
        let mute_absent_proven = context::current()
            .player_mute_absence
            .lock()
            .get(&(control.interface_number, control.feature_unit_id))
            .copied()
            == Some(true);
        let mute = match control.mute_channel {
            Some(channel) => read_feature_unit_bool_control(
                device,
                control.interface_number,
                control.feature_unit_id,
                channel,
                control.protocol,
                UAC2_FEATURE_UNIT_MUTE_CONTROL,
            )
            .map(Some),
            None if mute_absent_proven => Ok(None),
            None => Err("mute is read-only, reserved, or its absence is unproven".into()),
        };
        if let Some(state) = player {
            let mut state = state.lock();
            if !state.sealed
                && !state
                    .controls
                    .iter()
                    .any(|record| record.route.same_route(control))
            {
                if state.controls.len() >= 32 || control.volume_channels.len() > 32 {
                    state.capacity_exceeded = true;
                } else {
                    let per_channel = control
                        .volume_channels
                        .iter()
                        .map(|&channel| {
                            (
                                channel,
                                read_feature_unit_i16_control(
                                    device,
                                    control.interface_number,
                                    control.feature_unit_id,
                                    channel,
                                    control.protocol.current_request(),
                                    UAC2_FEATURE_UNIT_VOLUME_CONTROL,
                                ),
                            )
                        })
                        .collect();
                    state.controls.push(context::PlayerOriginalControl {
                        route: control.clone(),
                        channels: per_channel,
                        mute,
                        mute_absent_proven,
                    });
                }
            }
        }
    }
    if legacy_recorded {
        return;
    }
    match channels {
        Ok(channels) => {
            log_info!(
                "[USB] Original hardware volume of '{}': raw={channels:?}",
                device.product_name
            );
            ORIGINAL_HARDWARE_VOLUME
                .lock()
                .note(&key, control.clone(), channels);
        }
        Err(error) => log_warn!("[USB] Original hardware volume not recorded: {error}"),
    }
}

/// Player-only route-bound original snapshot and current raw per-control readback.
pub(crate) fn player_original_controls(
    owner: u64,
    snapshot: u64,
    generation: u64,
) -> Result<serde_json::Value, Error> {
    let _hold = HARDWARE_VOLUME_MUTEX.lock();
    let context = context::current();
    let state = context
        .player_original
        .lock()
        .clone()
        .ok_or(Error::VolumeUnavailable)?;
    let original = state.lock();
    if original.id != snapshot
        || original.owner_id != owner
        || original.attachment_generation != generation
    {
        return Err(Error::InvalidState(
            "Player original snapshot authority mismatch".into(),
        ));
    }
    let session = SESSION_STATE.lock();
    let current = session.as_ref().ok_or(Error::VolumeUnavailable)?;
    let mut controls = Vec::new();
    for saved in &original.controls {
        let route = &saved.route;
        let topology_matches = current
            .hardware_volume_control
            .as_ref()
            .is_some_and(|actual| actual.units().iter().any(|unit| unit.same_route(route)));
        let channels: Vec<_> = saved.channels.iter().map(|(channel, raw)| {
            let value = if topology_matches { read_feature_unit_i16_control(&current.device, route.interface_number,
                route.feature_unit_id, *channel, route.protocol.current_request(), UAC2_FEATURE_UNIT_VOLUME_CONTROL).ok() } else { None };
            serde_json::json!({"channel": channel, "originalRaw": raw.as_ref().ok(), "originalKnown": raw.is_ok(), "currentRaw": value})
        }).collect();
        let current_mute = if topology_matches {
            route.mute_channel.and_then(|channel| {
                read_feature_unit_bool_control(
                    &current.device,
                    route.interface_number,
                    route.feature_unit_id,
                    channel,
                    route.protocol,
                    UAC2_FEATURE_UNIT_MUTE_CONTROL,
                )
                .ok()
            })
        } else {
            None
        };
        controls.push(serde_json::json!({"interface": route.interface_number, "unit": route.feature_unit_id,
            "protocol": format!("{:?}", route.protocol), "volumeSelector": UAC2_FEATURE_UNIT_VOLUME_CONTROL,
            "muteSelector": UAC2_FEATURE_UNIT_MUTE_CONTROL, "muteChannel": route.mute_channel,
            "resolution": route.resolution_raw, "ranges": route.ranges.iter().map(|r| serde_json::json!({"min":r.min,"max":r.max,"resolution":r.resolution})).collect::<Vec<_>>(),
            "topologyMatches": topology_matches, "channels": channels,
            "originalMute": saved.mute.as_ref().ok().copied().flatten(), "originalMuteKnown": saved.mute.as_ref().is_ok_and(|v| v.is_some()),
            "currentMute": current_mute}));
    }
    Ok(
        serde_json::json!({"snapshotId": snapshot, "attachmentGeneration": generation, "captureCapacityExceeded": original.capacity_exceeded, "controls": controls}),
    )
}

/// Restore only independently fenced controls; every eligible write is checked and read back under the hardware lock.
pub(crate) fn player_restore_original(
    owner: u64,
    snapshot: u64,
    generation: u64,
    expected: &serde_json::Value,
) -> Result<serde_json::Value, Error> {
    let _hold = HARDWARE_VOLUME_MUTEX.lock();
    let context = context::current();
    let state = context
        .player_original
        .lock()
        .clone()
        .ok_or(Error::VolumeUnavailable)?;
    let original = state.lock();
    if original.id != snapshot
        || original.owner_id != owner
        || original.attachment_generation != generation
    {
        return Err(Error::InvalidState(
            "Player original snapshot authority mismatch".into(),
        ));
    }
    let session = SESSION_STATE.lock();
    let current = session.as_ref().ok_or(Error::VolumeUnavailable)?;
    if expected
        .get("snapshotId")
        .and_then(serde_json::Value::as_u64)
        != Some(snapshot)
        || expected
            .get("attachmentGeneration")
            .and_then(serde_json::Value::as_u64)
            != Some(generation)
    {
        return Err(Error::InvalidState(
            "Player control fence identity mismatch".into(),
        ));
    }
    let expected_routes = expected
        .get("controls")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| Error::InvalidArgument("missing fenced Player controls".into()))?;
    let mut results = Vec::new();
    for saved in &original.controls {
        let route = &saved.route;
        let expected_route = expected_routes.iter().find(|value| {
            value.get("interface").and_then(|v| v.as_u64()) == Some(route.interface_number as u64)
                && value.get("unit").and_then(|v| v.as_u64()) == Some(route.feature_unit_id as u64)
                && value.get("protocol").and_then(|v| v.as_str())
                    == Some(format!("{:?}", route.protocol).as_str())
        });
        let topology = current
            .hardware_volume_control
            .as_ref()
            .is_some_and(|actual| actual.units().iter().any(|unit| unit.same_route(route)));
        let mut channel_results = Vec::new();
        for (channel, original_raw) in &saved.channels {
            let requested = expected_route
                .and_then(|r| r.get("channels"))
                .and_then(|v| v.as_array())
                .and_then(|items| {
                    items.iter().find(|item| {
                        item.get("channel").and_then(|v| v.as_u64()) == Some(*channel as u64)
                    })
                });
            let expected_raw = requested
                .filter(|r| r.get("restore").and_then(|v| v.as_bool()) == Some(true))
                .and_then(|r| r.get("currentRaw"))
                .and_then(|v| v.as_i64())
                .and_then(|v| i16::try_from(v).ok());
            let status = match (topology, original_raw.as_ref().ok(), expected_raw) {
                (true, Some(&target), Some(expected)) => {
                    let read = || {
                        read_feature_unit_i16_control(
                            &current.device,
                            route.interface_number,
                            route.feature_unit_id,
                            *channel,
                            route.protocol.current_request(),
                            UAC2_FEATURE_UNIT_VOLUME_CONTROL,
                        )
                    };
                    match read() {
                        Ok(value) if value == expected => {
                            if value == target {
                                "unchanged"
                            } else if write_feature_unit_i16_control(
                                &current.device,
                                route.interface_number,
                                route.feature_unit_id,
                                *channel,
                                UAC2_FEATURE_UNIT_VOLUME_CONTROL,
                                target,
                            )
                            .is_ok()
                                && read().ok() == Some(target)
                            {
                                "restored"
                            } else {
                                "write_or_readback_failed"
                            }
                        }
                        Ok(_) => "external_change",
                        Err(_) => "read_failed",
                    }
                }
                _ => "unavailable_or_excluded",
            };
            channel_results.push(serde_json::json!({"channel":channel,"status":status}));
        }
        let mute_requested = expected_route
            .and_then(|r| r.get("restoreMute"))
            .and_then(|v| v.as_bool())
            == Some(true);
        let mute_expected = expected_route
            .and_then(|r| r.get("currentMute"))
            .and_then(|v| v.as_bool());
        let mute_status = match (
            topology,
            route.mute_channel,
            saved.mute.as_ref().ok().copied().flatten(),
            mute_expected,
            mute_requested,
        ) {
            (true, None, _, _, _)
                if saved.mute_absent_proven
                    && context
                        .player_mute_absence
                        .lock()
                        .get(&(route.interface_number, route.feature_unit_id))
                        .copied()
                        == Some(true) =>
            {
                "not_present"
            }
            (true, Some(channel), Some(target), Some(expected), true) => {
                let read = || {
                    read_feature_unit_bool_control(
                        &current.device,
                        route.interface_number,
                        route.feature_unit_id,
                        channel,
                        route.protocol,
                        UAC2_FEATURE_UNIT_MUTE_CONTROL,
                    )
                };
                match read() {
                    Ok(value) if value == expected => {
                        if value == target {
                            "unchanged"
                        } else if write_feature_unit_bool_control(
                            &current.device,
                            route.interface_number,
                            route.feature_unit_id,
                            channel,
                            UAC2_FEATURE_UNIT_MUTE_CONTROL,
                            target,
                        )
                        .is_ok()
                            && read().ok() == Some(target)
                        {
                            "restored"
                        } else {
                            "write_or_readback_failed"
                        }
                    }
                    Ok(_) => "external_change",
                    Err(_) => "read_failed",
                }
            }
            _ => "unavailable_or_excluded",
        };
        results.push(serde_json::json!({"interface":route.interface_number,"unit":route.feature_unit_id,
            "protocol":format!("{:?}", route.protocol), "volumeSelector":UAC2_FEATURE_UNIT_VOLUME_CONTROL,
            "muteSelector":UAC2_FEATURE_UNIT_MUTE_CONTROL, "muteChannel":route.mute_channel,
            "topologyMatches":topology,"channels":channel_results,"muteStatus":mute_status}));
    }
    let topology_covered = current
        .hardware_volume_control
        .as_ref()
        .is_some_and(|actual| {
            actual.units().len() == original.controls.len()
                && actual.units().iter().all(|unit| {
                    original
                        .controls
                        .iter()
                        .any(|saved| saved.route.same_route(unit))
                })
        });
    Ok(
        serde_json::json!({"snapshotId":snapshot,"attachmentGeneration":generation,
        "captureCapacityExceeded":original.capacity_exceeded,"topologyCovered":topology_covered,"controls":results}),
    )
}

/// What the device clear that follows does with the recorded original level:
/// write it back (the host hands the DAC to another driver), forget it (the DAC
/// is gone) or keep it (the host holds on or takes the DAC straight back).
pub(crate) fn set_original_volume_action(action: u32) -> bool {
    if action > ORIGINAL_VOLUME_FORGET {
        return false;
    }
    context::current().keep_original(action == ORIGINAL_VOLUME_KEEP);
    ORIGINAL_VOLUME_ACTION.store(action, Ordering::SeqCst);
    true
}

/// The recorded original level in dB of the route's primary unit, if every
/// channel of it had the same one. Hand-back restores every unit's own record.
pub(crate) fn original_volume_db() -> Option<f64> {
    let (device, control) = {
        let guard = SESSION_STATE.lock();
        let state = guard.as_ref()?;
        let route = state.hardware_volume_control.as_ref()?;
        (state.device.clone(), route.primary().clone())
    };
    ORIGINAL_HARDWARE_VOLUME
        .lock()
        .originals(&original_volume_device_key(&device), &control)
        .and_then(|channels| crate::volume_control::common_channel_volume(&channels))
        .map(|raw| control.curve().db(raw, &control.ranges))
}

/// Writes the recorded original level of every channel back now and ends the
/// record. `Ok(false)` when there is none or the DAC already holds it.
pub(crate) fn hand_back_original_volume() -> Result<bool, String> {
    let _hold = HARDWARE_VOLUME_MUTEX.lock();
    let device = SESSION_STATE
        .lock()
        .as_ref()
        .map(|state| state.device.clone())
        .ok_or_else(|| "no DAC is open".to_string())?;
    let originals = ORIGINAL_HARDWARE_VOLUME
        .lock()
        .take_all(&original_volume_device_key(&device));
    let mut restored = false;
    let mut failure = None;
    for original in originals {
        match restore_original_hardware_volume(&device, &original.control, &original.channels) {
            Ok(wrote) => restored |= wrote,
            Err(error) => failure = failure.or(Some(error)),
        }
    }
    match failure {
        Some(error) => Err(error),
        None => Ok(restored),
    }
}

/// Settles the original level as the device is cleared, which is when another
/// driver gets the DAC back. The stream has stopped by then; the control
/// transfers need only the registered device. Best effort: a failure is logged,
/// and the record ends either way. Caller holds HARDWARE_VOLUME_MUTEX.
pub(super) fn finish_original_hardware_volume() {
    match ORIGINAL_VOLUME_ACTION.swap(ORIGINAL_VOLUME_KEEP, Ordering::SeqCst) {
        ORIGINAL_VOLUME_FORGET => ORIGINAL_HARDWARE_VOLUME.lock().forget(),
        ORIGINAL_VOLUME_RESTORE => {
            let Some(device) = SESSION_STATE
                .lock()
                .as_ref()
                .map(|state| state.device.clone())
            else {
                return;
            };
            let originals = ORIGINAL_HARDWARE_VOLUME
                .lock()
                .take_all(&original_volume_device_key(&device));
            for original in originals {
                match restore_original_hardware_volume(
                    &device,
                    &original.control,
                    &original.channels,
                ) {
                    Ok(true) => log_info!(
                        "[USB] Restored original hardware volume: raw={:?}",
                        original.channels
                    ),
                    Ok(false) => {}
                    Err(error) => log_warn!("[USB] Original hardware volume not restored: {error}"),
                }
            }
        }
        _ => {}
    }
}

/// Writes each channel's `channels` level, exactly as the DAC reported it, back
/// and reads them back. Ok(false) when they were already there.
pub(super) fn restore_original_hardware_volume(
    device: &UsbDevice,
    control: &HardwareVolumeControl,
    channels: &[i16],
) -> Result<bool, String> {
    if read_channel_volumes(device, control)? == channels {
        return Ok(false);
    }
    for (&channel, &raw) in control.volume_channels.iter().zip(channels) {
        write_feature_unit_i16_control(
            device,
            control.interface_number,
            control.feature_unit_id,
            channel,
            UAC2_FEATURE_UNIT_VOLUME_CONTROL,
            raw,
        )?;
    }
    let readback = read_channel_volumes(device, control)?;
    if readback != channels {
        return Err(format!("read back {readback:?} after writing {channels:?}"));
    }
    Ok(true)
}

/// What the start-up step left behind for one route.
#[derive(Debug, Clone)]
pub(super) struct StartupVolumeStatus {
    pub(super) route: HardwareVolumeRoute,
    pub(super) report: StartupVolumeReport,
    /// This open wrote to the DAC (an earlier attenuation that a `Keep` hand-back
    /// left in place is not this open's change).
    pub(super) lowered: bool,
}

/// Whether the start-up step has yet to run for `control` in this session.
pub(super) fn startup_volume_pending(control: &HardwareVolumeRoute) -> bool {
    SESSION_STATE.lock().as_ref().is_some_and(|state| {
        !state
            .startup_volume
            .as_ref()
            .is_some_and(|status| status.route.same_route(control))
    })
}

fn set_startup_volume(status: StartupVolumeStatus) {
    if let Some(state) = SESSION_STATE.lock().as_mut() {
        state.startup_volume = Some(status);
    }
}

/// Runs the configured start-up step on every unit of `route`: reads every
/// channel, lowers what is louder than the ceiling and verifies the result by
/// reading it back. Any unit that fails fails the route. The originals must be
/// recorded first (they are the report's `original_db` and what hand-back
/// restores). Caller holds HARDWARE_VOLUME_MUTEX.
///
/// The report is the primary unit's (its channels are the ones the control
/// shows), except that `clamped_to_minimum` is set when any unit was clamped
/// (that branch is above the ceiling) and `limit_db` is the quietest original
/// channel of any unit.
pub(super) fn run_startup_volume(
    device: &UsbDevice,
    route: &HardwareVolumeRoute,
) -> Result<StartupVolumeStatus, String> {
    let multi = route.units().len() > 1;
    let mut combined: Option<(StartupVolumeReport, bool)> = None;
    for control in route.units() {
        let (report, lowered) = run_unit_startup_volume(device, control).map_err(|error| {
            if multi {
                format!("feature unit {}: {error}", control.feature_unit_id)
            } else {
                error
            }
        })?;
        combined = Some(match combined {
            None => (report, lowered),
            Some((mut primary, any_lowered)) => {
                primary.clamped_to_minimum |= report.clamped_to_minimum;
                primary.limit_db = primary.limit_db.min(report.limit_db);
                (primary, any_lowered || lowered)
            }
        });
    }
    let (mut report, mut lowered) = combined.ok_or_else(|| "the route has no units".to_string())?;
    if multi {
        lowered |= align_route_units(device, route, &mut report)?;
    }
    Ok(StartupVolumeStatus {
        route: route.clone(),
        report,
        lowered,
    })
}

/// Review fix 1: after each unit's own start-up step, brings every unit of a
/// multi-unit route down to one level, the quietest unit's (but not below the
/// route's highest minimum, [`HardwareVolumeRoute::floor_db`]), each on its own
/// lattice, so that the primary is not quieter than any branch. Runs under
/// `StartupVolume::Keep` too. Review round 2, fix 4: it only ever lowers. A
/// silent primary stays silent and the others go to their minimum; an
/// off-lattice primary is not rounded up. VOL2-3 (second grounding pass): a
/// primary below another unit's minimum stays where it is and the others come
/// down to their own minimum, as under a silent primary; the level reported is
/// the loudest unit's (`refresh_route_snapshot`, `honest_route_state`), an
/// upper bound on every branch, so nothing has to be raised to be honest. Every
/// write is read back. Updates the report's `applied_db` and `attenuated` for
/// the primary; returns whether it wrote. Caller holds HARDWARE_VOLUME_MUTEX.
fn align_route_units(
    device: &UsbDevice,
    route: &HardwareVolumeRoute,
    report: &mut StartupVolumeReport,
) -> Result<bool, String> {
    let primary = route.primary();
    let current = route
        .units()
        .iter()
        .map(|unit| read_channel_volumes(device, unit))
        .collect::<Result<Vec<_>, _>>()?;
    let quietest = route
        .units()
        .iter()
        .zip(&current)
        .flat_map(|(unit, raws)| raws.iter().map(|&raw| unit.curve().db(raw, &unit.ranges)))
        .fold(f64::INFINITY, f64::min);
    let floor = route.floor_db();
    // A primary that cannot even reach the floor (its maximum is below another
    // unit's minimum) has no level every unit can follow: the control would
    // have no span and its range would sit below the level reported. That is
    // the descriptors, not the state at connect, so it still refuses.
    if primary
        .curve()
        .range_db(primary.max_volume_raw, &primary.ranges)
        < floor
    {
        return Err(format!(
            "feature unit {} cannot come down to the level of feature unit {}: its minimum is above the primary's maximum",
            route
                .units()
                .iter()
                .skip(1)
                .find(|unit| {
                    unit.curve().range_db(volume_bounds(&unit.ranges).0, &unit.ranges) >= floor
                })
                .map_or(primary.feature_unit_id, |unit| unit.feature_unit_id),
            primary.feature_unit_id
        ));
    }
    // Review round 2, fix 4: alignment only ever lowers. The primary's target
    // is never above its own quietest channel: a silent primary stays silent
    // (every other unit then goes to its minimum), an off-lattice level is not
    // rounded up.
    let primary_now = current[0]
        .iter()
        .copied()
        .min()
        .unwrap_or(primary.min_volume_raw);
    // VOL2-3: a primary below the route's floor (another unit's minimum) is
    // kept, as a silent one is: the units that cannot follow it go to their
    // own minimum and the loudest of them is the level reported.
    let below_floor = primary_now == crate::volume::RAW_SILENCE
        || primary.curve().db(primary_now, &primary.ranges) < floor;
    let primary_target = if below_floor {
        primary_now
    } else {
        route.primary_at_least(quietest.max(floor)).min(primary_now)
    };
    let primary_db = primary.curve().db(primary_target, &primary.ranges);
    // The other units follow on their own lattice (a value a DAC may round, or
    // the silence code it may refuse, is never written to them): the step at or
    // below the primary's level, their minimum under a silent primary.
    let follow: Vec<i16> = route
        .units()
        .iter()
        .enumerate()
        .map(|(index, unit)| {
            if index == 0 {
                primary_target
            } else {
                unit.curve().follow_db(primary_db, &unit.ranges)
            }
        })
        .collect();
    let mut wrote = false;
    let mut targets = Vec::new();
    for (index, (unit, raws)) in route.units().iter().zip(&current).enumerate() {
        let unit_targets: Vec<i16> = raws.iter().map(|&raw| raw.min(follow[index])).collect();
        // The invariant: no branch above the primary's level, except a unit
        // at (or below) its own minimum under a primary below the floor
        // (silent or not, VOL2-3); the level reported is then that unit's.
        let unit_min = volume_bounds(&unit.ranges).0;
        if unit_targets.iter().any(|&target| {
            unit.curve().db(target, &unit.ranges) > primary_db
                && !(below_floor && target <= unit_min)
        }) {
            return Err(format!(
                "feature unit {} cannot come down to the level of feature unit {}",
                unit.feature_unit_id, primary.feature_unit_id
            ));
        }
        for ((&channel, &raw), &target) in unit.volume_channels.iter().zip(raws).zip(&unit_targets)
        {
            if target == raw {
                continue;
            }
            write_feature_unit_i16_control(
                device,
                unit.interface_number,
                unit.feature_unit_id,
                channel,
                UAC2_FEATURE_UNIT_VOLUME_CONTROL,
                target,
            )
            .map_err(|error| format!("feature unit {}: {error}", unit.feature_unit_id))?;
            wrote = true;
        }
        targets.push(unit_targets);
    }
    if wrote {
        for (unit, targets) in route.units().iter().zip(targets.iter_mut()) {
            let after = read_channel_volumes(device, unit)?;
            // VOL-5: at most one device step below, never above; the report
            // below uses what was read.
            if after.len() != targets.len()
                || !targets.iter().zip(&after).all(|(&target, &read)| {
                    crate::volume_control::readback_matches(target, read, &unit.ranges)
                })
            {
                return Err(format!(
                    "feature unit {}: the alignment could not be verified: wrote {targets:?}, the DAC reads {after:?}",
                    unit.feature_unit_id
                ));
            }
            *targets = after;
        }
    }
    // Review round 3, fix 4: the report agrees with the published state, whose
    // level is the loudest unit's (a unit at its minimum under a silent
    // primary), and `attenuated` counts every unit.
    let loudest = route
        .units()
        .iter()
        .zip(&targets)
        .flat_map(|(unit, raws)| raws.iter().map(|&raw| unit.curve().db(raw, &unit.ranges)))
        .fold(f64::NEG_INFINITY, f64::max);
    report.applied_db = targets[0]
        .iter()
        .map(|&raw| primary.curve().db(raw, &primary.ranges).max(loudest))
        .collect();
    let key = original_volume_device_key(device);
    let records = ORIGINAL_HARDWARE_VOLUME.lock();
    report.attenuated =
        route
            .units()
            .iter()
            .zip(&targets)
            .zip(&current)
            .any(|((unit, targets), now)| {
                let originals = records.originals(&key, unit).unwrap_or_else(|| now.clone());
                targets
                    .iter()
                    .zip(&originals)
                    .any(|(applied, original)| applied < original)
            });
    Ok(wrote)
}

/// The start-up step on one unit. Caller holds HARDWARE_VOLUME_MUTEX.
fn run_unit_startup_volume(
    device: &UsbDevice,
    control: &HardwareVolumeControl,
) -> Result<(StartupVolumeReport, bool), String> {
    let startup = settings().config.startup_volume;
    let current = read_channel_volumes(device, control)?;
    let originals = ORIGINAL_HARDWARE_VOLUME
        .lock()
        .originals(&original_volume_device_key(device), control)
        .unwrap_or_else(|| current.clone());
    apply_startup_volume(
        startup,
        &originals,
        current,
        &control.ranges,
        control.curve(),
        |channel_index, raw| {
            write_feature_unit_i16_control(
                device,
                control.interface_number,
                control.feature_unit_id,
                control.volume_channels[channel_index],
                UAC2_FEATURE_UNIT_VOLUME_CONTROL,
                raw,
            )
        },
        || read_channel_volumes(device, control),
    )
}

/// The start-up step against any DAC that can write and read a channel. Returns
/// the report and whether anything was written.
///
/// `originals` are the levels before the library first touched the DAC, `current`
/// the levels now (the same on a first open). Each channel is lowered to
/// `min(its level, max_db)`; if that leaves channels at different levels, the
/// louder ones follow the quietest so the control, which holds one level, stays
/// usable. Only channels that change are written, and every channel is read back
/// and compared with what was meant: any difference is an error and the caller
/// treats the control as unusable.
pub(super) fn apply_startup_volume(
    startup: StartupVolume,
    originals: &[i16],
    current: Vec<i16>,
    ranges: &[RawRange],
    curve: VolumeCurve,
    mut write: impl FnMut(usize, i16) -> Result<(), String>,
    mut read_back: impl FnMut() -> Result<Vec<i16>, String>,
) -> Result<(StartupVolumeReport, bool), String> {
    let (targets, clamped_to_minimum, max_db) = match startup {
        StartupVolume::Keep => (current.clone(), false, None),
        StartupVolume::Attenuate { max_db } => {
            if curve.is_decibels() {
                let plan = plan_startup_attenuation(&current, ranges, max_db);
                (
                    single_level(plan.targets),
                    plan.clamped_to_minimum,
                    Some(max_db),
                )
            } else {
                let min = volume_bounds(ranges).0;
                let ceiling = curve.floor_db(max_db, ranges);
                let targets = current
                    .iter()
                    .map(|raw| (*raw).min(ceiling.unwrap_or(min)))
                    .collect();
                (single_level(targets), ceiling.is_none(), Some(max_db))
            }
        }
    };
    let mut lowered = false;
    for (index, (&target, &now)) in targets.iter().zip(&current).enumerate() {
        if target != now {
            write(index, target)?;
            lowered = true;
        }
    }
    let mut targets = targets;
    if lowered {
        let after = read_back()?;
        // VOL-5: a channel may read back at most one device step below what
        // was written (crate::volume_control::readback_matches), never above.
        // The report gives the level read back: it is the level the DAC is at.
        if after.len() != targets.len()
            || !targets
                .iter()
                .zip(&after)
                .all(|(&target, &read)| readback_matches(target, read, ranges))
        {
            return Err(format!(
                "the attenuation could not be verified: wrote {targets:?}, the DAC reads {after:?}"
            ));
        }
        targets = after;
    }
    let db = |raws: &[i16]| {
        raws.iter()
            .map(|&raw| curve.db(raw, ranges))
            .collect::<Vec<_>>()
    };
    let original_db = db(originals);
    let limit_db = original_db.iter().copied().fold(f64::INFINITY, f64::min);
    let report = StartupVolumeReport {
        attenuated: targets
            .iter()
            .zip(originals)
            .any(|(&applied, &original)| applied < original),
        limit_db: if limit_db.is_finite() {
            limit_db
        } else {
            db(&targets).first().copied().unwrap_or(0.0)
        },
        original_db,
        applied_db: db(&targets),
        clamped_to_minimum,
        max_db,
    };
    Ok((report, lowered))
}

/// What the start-up step did for the route in use now.
pub(crate) fn startup_report() -> Option<StartupVolumeReport> {
    let guard = SESSION_STATE.lock();
    let state = guard.as_ref()?;
    let control = state.hardware_volume_control.as_ref()?;
    state
        .startup_volume
        .as_ref()
        .filter(|status| status.route.same_route(control))
        .map(|status| status.report.clone())
}

/// Whether the start-up step lowered the level while this DAC was opened, with
/// the level it left.
pub(crate) fn startup_lowered_volume() -> Option<VolumeState> {
    let guard = SESSION_STATE.lock();
    let state = guard.as_ref()?;
    state
        .startup_volume
        .as_ref()
        .filter(|status| status.lowered)?;
    state.hardware_volume_state
}

/// `Err(VolumeUnavailable)` when a hardware volume control is required and the
/// DAC has no usable one.
pub(crate) fn ensure_volume_if_required(required: bool) -> Result<(), crate::Error> {
    if !required || has_hardware_volume() {
        return Ok(());
    }
    let reason = SESSION_STATE
        .lock()
        .as_ref()
        .and_then(|state| state.hardware_volume_error.clone())
        .unwrap_or_else(|| "no volume control was found".to_string());
    log_warn!("[USB] No usable hardware volume and one is required: {reason}");
    Err(crate::Error::VolumeUnavailable)
}

/// Whether the installed volume route drives one of `units`, each an
/// (AudioControl interface, Feature Unit) pair.
pub(super) fn route_drives_any(units: &[(u8, u8)]) -> bool {
    SESSION_STATE
        .lock()
        .as_ref()
        .and_then(|state| state.hardware_volume_control.as_ref())
        .is_some_and(|route| {
            route
                .units()
                .iter()
                .any(|unit| units.contains(&(unit.interface_number, unit.feature_unit_id)))
        })
}

/// VOL-10 of the 2026-11-28 grounding review: after a change notice for a
/// unit of the route, reads the route again, as ALSA reads the control again
/// after invalidating its cache (mixer.c:3770-3779), and publishes what it
/// reads: the loudest unit's level, as every read does. Returns the new state
/// when it differs from the cached one. A read that fails forgets the cached
/// state, which the knob may have made wrong (quieter, or muted), rather than
/// keep reporting it.
/// What a change notice's re-read found.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum VolumeNotice {
    /// The level read back differs from the cached one.
    Changed(VolumeState),
    /// The read failed: the cached level is forgotten, and this is the route's
    /// upper bound (its range maximum, mute unknown) to show instead.
    Unknown(VolumeState),
}

impl VolumeNotice {
    fn event(self) -> crate::events::DacEvent {
        match self {
            Self::Changed(state) => crate::events::DacEvent::VolumeChanged(state),
            Self::Unknown(state) => crate::events::DacEvent::VolumeLevelUnknown(state),
        }
    }
}

/// The level a route shows while it cannot be read: its loudest, so a display
/// is never quieter than the DAC may play (docs/sdk/decisions-volume.md; the
/// Kotlin `unknownLevel` of VOL2-4 is the same bound).
fn unknown_level_of(route: &HardwareVolumeRoute) -> VolumeState {
    VolumeState {
        db: volume_range_of(route).max_db,
        fraction: 1.0,
        muted: None,
    }
}

pub(super) fn refresh_notified_volume() -> Option<VolumeNotice> {
    let _hold = HARDWARE_VOLUME_MUTEX.lock();
    let (state, route) = volume_route().ok()?;
    match refresh_route_snapshot(&state.device, &route) {
        Ok((snapshot, _)) => {
            let volume = volume_state_of(&snapshot);
            publish_hardware_volume_snapshot(state.hardware_volume_generation, volume).ok()?;
            (state.hardware_volume_state != Some(volume)).then_some(VolumeNotice::Changed(volume))
        }
        Err(error) => {
            log_warn!("[USB] Reading the volume after a change notice failed: {error}");
            if crate::error::is_device_gone(&error) {
                // DeviceLost follows; there is no level to show.
                return None;
            }
            // VOL-10 (whole-Low-wave review): the DAC said its level changed
            // and the read failed, so the cached level is forgotten and the
            // host is told, or its display (Kotlin DacVolume.state) would keep
            // an older level that may be quieter than the DAC now plays.
            publish_or_forget(state.hardware_volume_generation, None);
            Some(VolumeNotice::Unknown(unknown_level_of(&route)))
        }
    }
}

const NOTICE_IDLE: u8 = 0;
const NOTICE_RUNNING: u8 = 1;
const NOTICE_AGAIN: u8 = 2;

/// VOL-10: the re-reads a stream's Feature Unit change notices ask for. The
/// notices arrive on the USB event thread, which must not wait on volume I/O
/// (a host write can hold the volume lock for a while), so the read runs on a
/// short-lived thread. Notices that arrive while it reads are folded into one
/// more read.
#[derive(Default)]
pub(crate) struct VolumeNotifications {
    state: Arc<std::sync::atomic::AtomicU8>,
}

impl VolumeNotifications {
    /// A notice for `units`: read the route again if it drives one of them,
    /// and send `VolumeChanged` when the level differs, or
    /// `VolumeLevelUnknown` when the read fails.
    pub(super) fn notify(&self, units: &[(u8, u8)], events: &EventSink) {
        if !route_drives_any(units) {
            return;
        }
        loop {
            match self.state.load(Ordering::Acquire) {
                NOTICE_IDLE => {
                    if self
                        .state
                        .compare_exchange(
                            NOTICE_IDLE,
                            NOTICE_RUNNING,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        )
                        .is_ok()
                    {
                        self.spawn(events.clone());
                        return;
                    }
                }
                NOTICE_RUNNING => {
                    if self
                        .state
                        .compare_exchange(
                            NOTICE_RUNNING,
                            NOTICE_AGAIN,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        )
                        .is_ok()
                    {
                        return;
                    }
                }
                _ => return,
            }
        }
    }

    fn spawn(&self, events: EventSink) {
        let state = Arc::clone(&self.state);
        let context = context::current();
        let spawned = thread::Builder::new()
            .name("usbdac-volume-notice".to_string())
            .spawn(move || {
                let _scope = context.enter();
                loop {
                    if let Some(notice) = refresh_notified_volume() {
                        events.emit_dac(notice.event());
                    }
                    if state
                        .compare_exchange(
                            NOTICE_RUNNING,
                            NOTICE_IDLE,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        )
                        .is_ok()
                    {
                        break;
                    }
                    state.store(NOTICE_RUNNING, Ordering::Release);
                }
            });
        if let Err(error) = spawned {
            log_warn!("[USB] Could not start the volume notice reader: {error}");
            self.state.store(NOTICE_IDLE, Ordering::Release);
        }
    }
}
