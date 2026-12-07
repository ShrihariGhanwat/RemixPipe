//! The descriptor side of the Feature Unit volume route: the AudioControl
//! topology, the walk from a stream's USB Input Terminal to its Feature Units,
//! the unit set those resolve to, and the route type built from them. No
//! control transfer is sent here except through the `take` callback of
//! [`walk_volume_paths`].

use super::*;

/// The Feature Units one playback route drives together: one per path from the
/// stream's USB Input Terminal to a non-USB Output Terminal, the first with a
/// usable volume walking from the IT (VOL-2 of the 2026-11-28 grounding review
/// and its controller ruling; units in series behind it are not touched). The start-up
/// step, the original-level record, hand-back, writes and mute cover all of
/// them; the route counts as controlled only if all of them were made safe.
///
/// Never empty. The first unit is the primary: its range is the control's range
/// and its level is the level the volume state reports. The others follow it in
/// dB (see `HardwareVolumeRoute::targets`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HardwareVolumeRoute {
    pub(super) units: Vec<HardwareVolumeControl>,
    /// The candidate units the descriptors put on the route, which `units`
    /// were built from.
    pub(super) unit_set: VolumeUnitSet,
}

/// The Feature Units a stream's terminal resolves to from the descriptors
/// alone, before any control transfer: the AudioControl interface and the unit
/// IDs, sorted. Two streams with the same set play through the same units and
/// channels: a unit without a master volume is driven on every channel of its
/// own cluster, whatever the stream's width
/// (`AudioControlProtocol::volume_channels`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VolumeUnitSet {
    pub(super) interface_number: u8,
    pub(super) unit_ids: Vec<u8>,
}

#[derive(Debug, Clone)]
pub(super) struct AudioControlTopology {
    pub(super) interface_number: u8,
    pub(super) protocol: AudioControlProtocol,
    pub(super) streaming_interfaces: Vec<u8>,
    pub(super) input_terminals: Vec<InputTerminal>,
    pub(super) feature_units: Vec<FeatureUnit>,
    pub(super) output_terminals: Vec<OutputTerminal>,
    pub(super) sources: Vec<(u8, Vec<u8>)>,
    /// VOL-11: units whose descriptor is invalid, by ID. ALSA skips them
    /// (mixer.c:3197-3200); their inputs are unknown, so one that feeds a
    /// non-USB Output Terminal may carry the stream and refuses the route.
    pub(super) invalid_units: Vec<u8>,
    /// VOL-11: Input Terminals whose descriptor is invalid, by ID. A terminal
    /// has no inputs, so it carries no stream but its own; one that a
    /// stream's terminal link names still counts when matching the stream to
    /// its AudioControl interface.
    pub(super) invalid_input_terminals: Vec<u8>,
}

pub(super) fn parse_audio_control_topologies(
    device: &Device<Context>,
) -> Result<Vec<AudioControlTopology>, String> {
    let config_descriptor = device
        .active_config_descriptor()
        .map_err(|error| format!("Failed to read active USB config descriptor: {}", error))?;
    let mut topologies = Vec::new();

    for interface in config_descriptor.interfaces() {
        for descriptor in interface.descriptors() {
            if descriptor.class_code() != USB_CLASS_AUDIO
                || descriptor.sub_class_code() != USB_SUBCLASS_AUDIOCONTROL
            {
                continue;
            }
            match parse_audio_control_topology(
                descriptor.interface_number(),
                descriptor.protocol_code(),
                descriptor.extra(),
            ) {
                Ok(topology) => topologies.extend(topology),
                // An unknown protocol byte is read as UAC1 (mixer.c:3916-
                // 3926). If its descriptors do not parse as UAC1, Linux loses
                // only that interface's mixer; the other functions of the
                // device keep their volume, as they did before the byte was
                // read at all.
                Err(error) if !matches!(descriptor.protocol_code(), 0x00 | 0x20 | 0x30) => {
                    log_warn!(
                        "[USB] AudioControl interface {} (protocol 0x{:02x}, read as UAC1) is skipped for volume: {error}",
                        descriptor.interface_number(),
                        descriptor.protocol_code()
                    );
                }
                Err(error) => return Err(error),
            }
        }
    }

    Ok(topologies)
}

/// The topology of one AudioControl interface from its class-specific
/// descriptors (`extra`), or `None` when it has nothing a volume route needs.
pub(super) fn parse_audio_control_topology(
    interface_number: u8,
    protocol_code: u8,
    extra: &[u8],
) -> Result<Option<AudioControlTopology>, String> {
    // An unknown protocol byte is UAC1, as Linux's mixer reads it
    // (mixer.c:3916-3926; `scan::alsa_ac_protocol`).
    let protocol = match super::scan::alsa_ac_protocol(protocol_code) {
        0x20 => AudioControlProtocol::Uac2,
        0x30 => AudioControlProtocol::Uac3,
        _ => AudioControlProtocol::Uac1,
    };
    let mut topology = AudioControlTopology {
        interface_number,
        protocol,
        streaming_interfaces: Vec::new(),
        input_terminals: Vec::new(),
        feature_units: Vec::new(),
        output_terminals: Vec::new(),
        sources: Vec::new(),
        invalid_units: Vec::new(),
        invalid_input_terminals: Vec::new(),
    };
    if protocol == AudioControlProtocol::Uac3 {
        for d in DescriptorIter::new(extra).filter(|d| d.get(1) == Some(&0x24)) {
            match d.get(2).copied() {
                Some(2) => {
                    let t = match crate::descriptors::uac3::parse_input_terminal(d) {
                        Ok(t) => t,
                        Err(error) => {
                            skip_invalid_input_terminal(&mut topology, d, &error.to_string())?;
                            continue;
                        }
                    };
                    topology.input_terminals.push(InputTerminal {
                        b_terminal_id: t.id,
                        w_terminal_type: t.terminal_type,
                        b_assoc_terminal: t.associated_terminal,
                        b_c_source_id: t.clock_id,
                        b_nr_channels: 0,
                        w_channel_config: 0,
                        i_terminal: 0,
                    });
                }
                Some(3) => {
                    let t = match crate::descriptors::uac3::parse_output_terminal(d) {
                        Ok(t) => t,
                        Err(error) => {
                            skip_invalid_output_terminal(d, &error.to_string())?;
                            continue;
                        }
                    };
                    topology.sources.push((t.id, vec![t.source_id]));
                    topology.output_terminals.push(OutputTerminal {
                        b_terminal_id: t.id,
                        w_terminal_type: t.terminal_type,
                        b_assoc_terminal: t.associated_terminal,
                        b_source_id: t.source_id,
                        i_terminal: 0,
                    });
                }
                Some(7) => {
                    let f = match crate::descriptors::uac3::parse_feature_unit(d) {
                        Ok(f) => f,
                        Err(error) => {
                            skip_invalid_unit(&mut topology, d, &error.to_string())?;
                            continue;
                        }
                    };
                    topology.sources.push((f.id, vec![f.source_id]));
                    topology.feature_units.push(FeatureUnit {
                        b_unit_id: f.id,
                        b_source_id: f.source_id,
                        b_control_size: 4,
                        bma_controls: f.controls.iter().map(|c| c.0).collect(),
                    });
                }
                Some(subtype) => push_pass_through_unit(&mut topology, subtype, d),
                None => {}
            }
        }
        return Ok((!topology.input_terminals.is_empty()).then_some(topology));
    }

    let parser = AudioControlParser;
    let is_v1 = protocol == AudioControlProtocol::Uac1;
    for extra in DescriptorIter::new(extra) {
        if extra.get(1) != Some(&USB_DT_CS_INTERFACE) {
            continue;
        }
        match extra.get(2).copied() {
            Some(1) if is_v1 => {
                let header = parser
                    .parse_ac_header_v1(extra)
                    .map_err(|e| e.to_string())?;
                topology.streaming_interfaces = header.ba_interface_nr;
            }
            Some(UAC2_INPUT_TERMINAL) => {
                let terminal = match if is_v1 {
                    parser.parse_input_terminal_v1(extra)
                } else {
                    parser.parse_input_terminal(extra)
                } {
                    Ok(terminal) => terminal,
                    Err(error) => {
                        skip_invalid_input_terminal(&mut topology, extra, &error.to_string())?;
                        continue;
                    }
                };
                topology.input_terminals.push(terminal);
            }
            Some(UAC2_OUTPUT_TERMINAL) => {
                let terminal = match if is_v1 {
                    parser.parse_output_terminal_v1(extra)
                } else {
                    parser.parse_output_terminal(extra)
                } {
                    Ok(terminal) => terminal,
                    Err(error) => {
                        skip_invalid_output_terminal(extra, &error.to_string())?;
                        continue;
                    }
                };
                topology
                    .sources
                    .push((terminal.b_terminal_id, vec![terminal.b_source_id]));
                topology.output_terminals.push(terminal);
            }
            Some(UAC2_FEATURE_UNIT) => {
                let unit = match if is_v1 {
                    parser.parse_feature_unit_v1(extra)
                } else {
                    parser.parse_feature_unit(extra)
                } {
                    Ok(unit) => unit,
                    Err(error) => {
                        skip_invalid_unit(&mut topology, extra, &error.to_string())?;
                        continue;
                    }
                };
                topology
                    .sources
                    .push((unit.b_unit_id, vec![unit.b_source_id]));
                topology.feature_units.push(unit);
            }
            Some(4 | 5) => {
                let count = extra.get(4).copied().unwrap_or(0) as usize;
                if count == 0 || extra.len() < 6 + count {
                    skip_invalid_unit(
                        &mut topology,
                        extra,
                        "malformed USB mixer/selector sources",
                    )?;
                    continue;
                }
                // VOL-8: every input of a selector, as of a mixer. The active
                // pin is not read (it would take a request to a unit the volume
                // does not drive); a Feature Unit behind any input is on a path
                // the stream may take.
                topology
                    .sources
                    .push((extra[3], extra[5..5 + count].to_vec()));
            }
            Some(subtype) => push_pass_through_unit(&mut topology, subtype, extra),
            None => {}
        }
    }

    Ok(
        (!topology.feature_units.is_empty() || !topology.output_terminals.is_empty())
            .then_some(topology),
    )
}

/// Where a pass-through unit's input pins sit in its descriptor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UnitInputs {
    /// bNrInPins at offset 4, baSourceID from 5 (Mixer and Selector Units).
    PinsAt4,
    /// bNrInPins at offset 6, baSourceID from 7 (Processing and Extension
    /// Units, after their two-byte process or extension code).
    PinsAt6,
    /// One bSourceID at offset 6 (Effect Units).
    SourceAt6,
}

/// The units other than Feature Units that the volume walk passes through,
/// by protocol and bDescriptorSubtype (VOL-8 and CAP-U1 of the 2026-11-28
/// grounding review). ALSA's parse_audio_unit
/// (references/linux/sound/usb/mixer.c:3183-3241) recurses through Mixer,
/// Selector, Processing and Extension Units of UAC1, 2 and 3, and
/// __check_input_term (mixer.c:1019-1089) also walks Effect Units (parse_term_
/// effect_unit, mixer.c:973-986); parse_audio_unit only leaves Effect Units
/// without controls of their own ("FIXME - effect units not implemented yet").
/// The library's walk passes through all of them: they carry the stream on to
/// the Feature Unit behind them. Sample Rate Converters (UAC2 0x0d, UAC3 0x0e)
/// are not walked: ALSA has no case for them (mixer.c:3236-3240, "unexpected
/// type").
///
/// Layouts: UAC1 §4.3.2.3 (Mixer), §4.3.2.4 (Selector), Table 4-8
/// (Processing), Table 4-15 (Extension); UAC2 §4.7.2.6, §4.7.2.7, Table 4-15
/// (Effect), Table 4-20 (Processing), Table 4-24 (Extension); UAC3 Tables 4-29
/// (Mixer), 4-30 (Selector), 4-33 (Effect), 4-38 (Processing), 4-42 (Extension)
/// (references/usb-if/text/uac3_audio30.txt:3471-3483, 3520-3532). The same
/// offsets are ALSA's uac_mixer_unit_descriptor, uac_selector_unit_descriptor,
/// uac_processing_unit_descriptor and uac2_effect_unit_descriptor.
fn pass_through_inputs(protocol: AudioControlProtocol, subtype: u8) -> Option<UnitInputs> {
    use AudioControlProtocol::{Uac1, Uac2, Uac3};
    match (protocol, subtype) {
        // UAC1 Processing 0x07, Extension 0x08 (include/uapi/linux/usb/audio.h:44-45).
        (Uac1, 0x07 | 0x08) => Some(UnitInputs::PinsAt6),
        // UAC2 Effect 0x07, Processing 0x08, Extension 0x09 (audio-v2.h:252-254).
        (Uac2, 0x07) => Some(UnitInputs::SourceAt6),
        (Uac2, 0x08 | 0x09) => Some(UnitInputs::PinsAt6),
        // UAC3 Mixer 0x05, Selector 0x06, Effect 0x08, Processing 0x09,
        // Extension 0x0a (include/linux/usb/audio-v3.h:377-382).
        (Uac3, 0x05 | 0x06) => Some(UnitInputs::PinsAt4),
        (Uac3, 0x08) => Some(UnitInputs::SourceAt6),
        (Uac3, 0x09 | 0x0a) => Some(UnitInputs::PinsAt6),
        _ => None,
    }
}

/// Records the inputs of a unit the walk passes through. A descriptor too short
/// for its pins adds no edge: ALSA skips a unit that fails validation
/// (mixer.c:3197-3200, "skip invalid unit"), and the walk then cannot reach a
/// Feature Unit behind it, as before this unit kind was walked.
fn push_pass_through_unit(topology: &mut AudioControlTopology, subtype: u8, descriptor: &[u8]) {
    let Some(layout) = pass_through_inputs(topology.protocol, subtype) else {
        return;
    };
    let Some(&unit_id) = descriptor.get(3) else {
        return;
    };
    let inputs = match layout {
        UnitInputs::SourceAt6 => descriptor.get(6..7),
        UnitInputs::PinsAt4 | UnitInputs::PinsAt6 => {
            let at = if layout == UnitInputs::PinsAt4 { 4 } else { 6 };
            descriptor
                .get(at)
                .and_then(|&count| descriptor.get(at + 1..at + 1 + usize::from(count)))
        }
    };
    match inputs {
        Some(inputs) if !inputs.is_empty() => topology.sources.push((unit_id, inputs.to_vec())),
        Some(_) => {}
        None => {
            log_warn!(
                "[USB] AudioControl unit {unit_id} (subtype 0x{subtype:02x}) is too short for its inputs; the volume walk does not pass through it"
            );
            // VOL-11: its inputs are unknown; it may carry the stream.
            topology.invalid_units.push(unit_id);
        }
    }
}

/// VOL-11 of the 2026-11-28 grounding review: an invalid unit descriptor is
/// skipped, as ALSA skips it (mixer.c:3197-3200, "return 0; /* skip invalid
/// unit */"), instead of failing every route of the device. Its ID is kept:
/// its inputs are unknown, so if it feeds a non-USB Output Terminal the
/// route is refused (`walk_volume_paths`). A descriptor too short to name
/// its unit still fails the topology.
fn skip_invalid_unit(
    topology: &mut AudioControlTopology,
    descriptor: &[u8],
    error: &str,
) -> Result<(), String> {
    let Some(&unit_id) = descriptor.get(3) else {
        return Err(error.to_string());
    };
    log_warn!("[USB] AudioControl unit {unit_id} is invalid and skipped: {error}");
    topology.invalid_units.push(unit_id);
    Ok(())
}

/// VOL-11: an invalid Input Terminal descriptor is skipped (mixer.c:3197-3200).
/// A terminal is a source with no inputs, so it carries no stream but its
/// own. Its ID is kept so a stream that names it is not matched to another
/// interface.
fn skip_invalid_input_terminal(
    topology: &mut AudioControlTopology,
    descriptor: &[u8],
    error: &str,
) -> Result<(), String> {
    let Some(&terminal_id) = descriptor.get(3) else {
        return Err(error.to_string());
    };
    log_warn!("[USB] AudioControl input terminal {terminal_id} is invalid and skipped: {error}");
    topology.invalid_input_terminals.push(terminal_id);
    Ok(())
}

/// VOL-11: an invalid Output Terminal descriptor is skipped only when its
/// wTerminalType (offset 4, every protocol) shows a USB streaming terminal
/// (0x0101), the end of a capture path. Any other output may be fed by the
/// stream and heard (a listener output), and a route that does not see it
/// would claim a level that output does not have, so it still fails the
/// topology.
fn skip_invalid_output_terminal(descriptor: &[u8], error: &str) -> Result<(), String> {
    match descriptor.get(4..6) {
        Some(&[low, high]) if u16::from_le_bytes([low, high]) == 0x0101 => {
            log_warn!(
                "[USB] AudioControl USB streaming output terminal {} is invalid and skipped: {error}",
                descriptor[3]
            );
            Ok(())
        }
        _ => Err(error.to_string()),
    }
}

/// What the volume walk's `take` made of one Feature Unit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum UnitTake {
    /// The unit is the volume of every path through it.
    Take,
    /// The unit has no volume to set (no volume control, or a RANGE whose MIN
    /// equals MAX): the next unit on its paths is offered, as at a unit
    /// without a Feature Unit's volume.
    PassOver,
    /// The unit has a volume control that could not be made usable (a range
    /// that failed or is invalid): the next unit on its paths is offered, and
    /// a path with no usable unit behind it leaves the route uncontrolled.
    Failed(String),
}

/// The Feature Units [`walk_volume_paths`] chose, in walk order.
#[derive(Debug)]
pub(super) struct VolumePathWalk<'a> {
    pub(super) units: Vec<&'a FeatureUnit>,
    /// Why no unit set has exactly one unit on every path, if none has.
    pub(super) conflict: Option<String>,
    /// A unit that failed and has a path to an output with no chosen unit
    /// behind it, and why it failed.
    pub(super) uncovered: Option<(u8, String)>,
}

/// The entities of `topology` the volume walk works on: ancestors of the Output
/// Terminals that are not USB streaming terminals, and the edges between them.
struct PathGraph<'a> {
    topology: &'a AudioControlTopology,
    ancestors: HashSet<u8>,
}

impl<'a> PathGraph<'a> {
    fn new(topology: &'a AudioControlTopology) -> Self {
        let mut ancestors = HashSet::new();
        let mut pending: Vec<u8> = topology
            .output_terminals
            .iter()
            .filter(|terminal| terminal.w_terminal_type != 0x0101)
            .map(|terminal| terminal.b_terminal_id)
            .collect();
        while let Some(entity) = pending.pop() {
            if ancestors.insert(entity) {
                for (_, sources) in topology.sources.iter().filter(|(id, _)| *id == entity) {
                    pending.extend(sources.iter().copied());
                }
            }
        }
        Self {
            topology,
            ancestors,
        }
    }

    /// The entities `entity` feeds that lead to a non-USB Output Terminal.
    fn successors(&self, entity: u8) -> impl Iterator<Item = u8> + '_ {
        self.topology
            .sources
            .iter()
            .filter(move |(id, sources)| sources.contains(&entity) && self.ancestors.contains(id))
            .map(|(id, _)| *id)
    }

    fn feature_unit(&self, entity: u8) -> Option<&'a FeatureUnit> {
        self.ancestors.contains(&entity).then_some(())?;
        self.topology
            .feature_units
            .iter()
            .find(|unit| unit.b_unit_id == entity)
    }

    fn is_output(&self, entity: u8) -> bool {
        self.topology
            .output_terminals
            .iter()
            .any(|terminal| terminal.b_terminal_id == entity && terminal.w_terminal_type != 0x0101)
    }

    /// Whether `entity` is an Output Terminal meant to be heard by the user.
    /// The groups, from references/usb-if/text/uac2_termt20.txt (UAC1
    /// uac1_termt10.txt has the same tables):
    ///
    /// - 0x0300-0x03FF, Output Terminal Types: "audible signals that are
    ///   intended to be heard by the user" (§2.3 :319-358; UAC1 :253-291).
    /// - 0x0400-0x04FF, Bi-directional Terminal Types, "for voice
    ///   communication": Handset "Hand-held", Headset "Head-mounted", the
    ///   three speakerphones "hands-free audio device" (§2.4 Table 2-4
    ///   :360-394; UAC1 :294-328). Follow-up F2. Undefined 0x0400 counts, as
    ///   Output Undefined 0x0300 does.
    /// - 0x0502 Telephone ("handset is used as a bi-directional audio
    ///   device", :411-413; UAC1 :346-348) and 0x0503 Down Line Phone ("A
    ///   standard telephone set ... can be used as a bi-directional audio
    ///   device", :415-418; UAC1 :350-353): both hold an earpiece. Telephony
    ///   Undefined 0x0500 (:405) could be either, so it counts (hearing
    ///   safety: refusing costs a hardware slider, the other way could play
    ///   unlowered into an ear). Follow-up F2.
    ///
    /// Not listener terminals: 0x0501 Phone line, "an analog telephone line
    /// jack, an ISDN line, a proprietary PBX interface, or a wireless link"
    /// (:407-409; UAC1 :342-344), a line to the far end; External 0x06xx,
    /// which "do not necessarily translate acoustic signals to or from the
    /// user" (§2.6 :421-424; UAC1 :356-359); Embedded 0x07xx, "connections
    /// to internal audio sources or sinks in a device" (§2.7 :476-480; UAC1
    /// :399-403), none of whose output types (noise sources 0x0701/0x0702,
    /// Radio Transmitter 0x0711, recorders) is a transducer at the user.
    fn is_listener_output(&self, entity: u8) -> bool {
        self.topology.output_terminals.iter().any(|terminal| {
            terminal.b_terminal_id == entity
                && matches!(
                    terminal.w_terminal_type,
                    0x0300..=0x04ff | 0x0500 | 0x0502 | 0x0503
                )
        })
    }

    /// Whether some path from `start` reaches a non-USB Output Terminal
    /// without passing through one of `blocked`.
    fn reaches_output_avoiding(&self, start: u8, blocked: &[u8]) -> bool {
        let mut pending: Vec<u8> = self.successors(start).collect();
        let mut visited = HashSet::new();
        while let Some(entity) = pending.pop() {
            if blocked.contains(&entity) || !visited.insert(entity) {
                continue;
            }
            if self.is_output(entity) {
                return true;
            }
            pending.extend(self.successors(entity));
        }
        false
    }

    /// The non-USB Output Terminals some path from `start` reaches without
    /// passing through one of `blocked`.
    fn outputs_reached_avoiding(&self, start: u8, blocked: &[u8]) -> HashSet<u8> {
        let mut outputs = HashSet::new();
        let mut pending: Vec<u8> = self.successors(start).collect();
        let mut visited = HashSet::new();
        while let Some(entity) = pending.pop() {
            if blocked.contains(&entity) || !visited.insert(entity) {
                continue;
            }
            if self.is_output(entity) {
                outputs.insert(entity);
            }
            pending.extend(self.successors(entity));
        }
        outputs
    }

    /// Whether one of `targets` lies behind `start`.
    fn reaches_any(&self, start: u8, targets: &[u8]) -> Option<u8> {
        let mut pending: Vec<u8> = self.successors(start).collect();
        let mut visited = HashSet::new();
        while let Some(entity) = pending.pop() {
            if !visited.insert(entity) {
                continue;
            }
            if targets.contains(&entity) {
                return Some(entity);
            }
            pending.extend(self.successors(entity));
        }
        None
    }
}

/// Walks the paths from the USB streaming Input Terminal `terminal_link` to the
/// Output Terminals that are not USB streaming terminals, and offers each
/// Feature Unit it meets, in walk order, to `take`, without the units an exact-ID
/// rule keeps out of the volume (quirk/mixer_units.rs), which the walk passes
/// through untouched. A unit `take` accepts ends every path through it: units
/// behind it (in series, or after a fan-out below it) are never offered. A unit
/// it refuses is passed through, so the next unit on that path is offered. The
/// walk passes through Mixer, Selector, Processing, Extension and Effect Units
/// ([`pass_through_inputs`]; a Selector through all of its inputs).
///
/// So the route is one unit per path, the first usable one walking from the IT
/// (controller ruling on VOL-2, 2026-11-28 grounding review). A unit shared by
/// several paths is the unit of all of them; only parallel branches whose first
/// unit differs give more than one. ALSA builds a control for every Feature
/// Unit reachable from every Output Terminal (references/linux/sound/usb/
/// mixer.c:3183-3241 parse_audio_unit, 2221-2353 parse_audio_feature_unit) and
/// leaves the choice to userspace; the KTMicro map (mixer_maps.c:396-401) names
/// a "Speaker Playback" and a "Headphone Playback" unit fed from one input. A
/// Volume Control is addressed per unit (UAC2 §5.2.5.7.2).
///
/// Where paths merge (a Mixer or Selector fed both directly and through a
/// unit), the first unit of one path can lie behind the first unit of another:
/// IT→FU a→Mixer, IT→Mixer, Mixer→FU b→OT makes FU a first on one path and
/// FU b on the other, and both on the first. One unit per path (2026-11-28
/// Task 3 review) then keeps the unit behind: a chosen unit is dropped when
/// every path from it to an Output Terminal passes another chosen unit, which
/// then covers it. When that still leaves two chosen units on one path (each is
/// also the only unit of a path of its own), no set has exactly one unit per
/// path, and `conflict` says so.
pub(super) fn walk_volume_paths<'a, E>(
    device: &UsbDevice,
    topology: &'a AudioControlTopology,
    terminal_link: u8,
    mut take: impl FnMut(&'a FeatureUnit) -> Result<UnitTake, E>,
) -> Result<VolumePathWalk<'a>, E> {
    let mut walk = VolumePathWalk {
        units: Vec::new(),
        conflict: None,
        uncovered: None,
    };
    let mut failed: Vec<(u8, String)> = Vec::new();
    // An OUT streaming terminal must be a USB input terminal, not capture.
    if !topology.input_terminals.iter().any(|terminal| {
        terminal.b_terminal_id == terminal_link && terminal.w_terminal_type == 0x0101
    }) {
        return Ok(walk);
    }
    let graph = PathGraph::new(topology);
    // VOL-11 (hearing safety): an invalid unit that feeds a non-USB Output
    // Terminal may carry the stream there, through inputs nothing could read.
    // No route that leaves it out is known to lower that output.
    if let Some(unit) = topology
        .invalid_units
        .iter()
        .find(|unit| graph.ancestors.contains(unit))
    {
        walk.conflict = Some(format!(
            "AudioControl unit {unit} feeds an output but its descriptor is invalid; the stream may reach that output through it"
        ));
        return Ok(walk);
    }
    let mut pending = vec![terminal_link];
    let mut visited = HashSet::new();

    while let Some(entity_id) = pending.pop() {
        if !visited.insert(entity_id) {
            continue;
        }

        if let Some(feature_unit) = graph.feature_unit(entity_id) {
            match crate::quirk::feature_unit_rule(
                device.vendor_id,
                device.product_id,
                feature_unit.b_unit_id,
            ) {
                // mixer_maps.c rows (quirk/mixer_units.rs): no request reaches
                // the unit; the walk goes on past it.
                Some(rule) => log_info!(
                    "[USB] Feature unit {} of {:04x}:{:04x} skipped for volume: {rule:?} (mixer_maps.c)",
                    feature_unit.b_unit_id,
                    device.vendor_id,
                    device.product_id
                ),
                None => match take(feature_unit)? {
                    // The first usable unit on these paths: nothing behind it.
                    UnitTake::Take => {
                        walk.units.push(feature_unit);
                        continue;
                    }
                    UnitTake::PassOver => {}
                    UnitTake::Failed(error) => failed.push((feature_unit.b_unit_id, error)),
                },
            }
        }

        pending.extend(graph.successors(entity_id));
    }

    // One unit per path where paths merge: drop a chosen unit every path of
    // which another chosen unit covers.
    let mut chosen: Vec<u8> = walk.units.iter().map(|unit| unit.b_unit_id).collect();
    while let Some(index) = chosen.iter().position(|&unit| {
        let others: Vec<u8> = chosen.iter().copied().filter(|&o| o != unit).collect();
        !graph.reaches_output_avoiding(unit, &others)
    }) {
        let dropped = chosen.remove(index);
        log_info!(
            "[USB] Feature unit {dropped} is not the volume unit: every path from it passes another unit of the route"
        );
    }
    walk.units.retain(|unit| chosen.contains(&unit.b_unit_id));
    // VOL-7: a unit that failed is passed through, so a usable unit behind it
    // on the same path covers that path. A failed unit with a path to an
    // output that no chosen unit covers leaves that branch at a level nothing
    // lowered or verified, and the route is not controlled (hearing-safety
    // rule of the 2026-11-28 grounding review; Task 3 concern 2).
    walk.uncovered = failed
        .into_iter()
        .find(|(unit, _)| graph.reaches_output_avoiding(*unit, &chosen));
    walk.conflict = chosen.iter().find_map(|&unit| {
        graph.reaches_any(unit, &chosen).map(|behind| {
            format!(
                "feature units {unit} and {behind} are both the only volume unit of a playback path and lie on one path; no set of units has exactly one on every path"
            )
        })
    });
    // Review fix round 1 (Task 4): a path from the IT that passes no chosen
    // unit (through a Mixer, a Selector input or a multi-input Processing or
    // Extension Unit fed straight from the IT) and merges into an output a
    // chosen unit also feeds would play there unlowered while the route
    // reports the cut. Such a route is not controlled.
    //
    // Final review ruling (hearing safety): an output that only bare paths
    // reach is still accepted when it is not a listener terminal (a line
    // connector, S/PDIF or other external or digital terminal, 0x06xx): its
    // fixed level feeds other equipment. A bare path to an Output Terminal of
    // type 0x0300-0x03FF (speaker, headphones, head-mounted display audio,
    // desktop, room, communication or LFE speaker: "audible signals that are
    // intended to be heard by the user", references/usb-if/text/
    // uac2_termt20.txt:319-323 §2.3, uac1_termt10.txt:253-259) would play into
    // the listener's ears at a level nothing lowered, so the route is not
    // controlled either. Follow-up F2: so would a bi-directional terminal
    // (headset, handset, speakerphone, 0x04xx) or a telephone set (0x0500,
    // 0x0502, 0x0503); `is_listener_output` cites the spec for each group.
    if walk.conflict.is_none() && !chosen.is_empty() {
        let bare = graph.outputs_reached_avoiding(terminal_link, &chosen);
        walk.conflict = bare
            .iter()
            .copied()
            .filter(|&output| graph.is_listener_output(output))
            .min()
            .map(|output| {
                format!(
                    "listener output terminal {output} is reached from the USB input by a path with no volume unit; the cut would not cover it"
                )
            });
    }
    if walk.conflict.is_none() && !chosen.is_empty() {
        let bare = graph.outputs_reached_avoiding(terminal_link, &chosen);
        walk.conflict = chosen.iter().find_map(|&unit| {
            graph
                .outputs_reached_avoiding(unit, &[])
                .intersection(&bare)
                .min()
                .map(|&output| {
                    format!(
                        "output terminal {output} is fed through feature unit {unit} and also by a path from the USB input with no volume unit; the cut would not cover it"
                    )
                })
        });
    }
    Ok(walk)
}

/// The units [`walk_volume_paths`] would make the route of `terminal_link`,
/// judged from the descriptors alone: a unit counts as usable when its
/// bmaControls (after the exact-ID channel rule) give a writable volume on its
/// master or on every one of its channels. No control transfer is sent. The
/// RANGE read can still find such a unit unusable (MIN == MAX), and discovery
/// then goes on past it; the list is a deterministic function of the
/// descriptors, which is what [`VolumeUnitSet`] needs.
#[cfg(test)]
pub(super) fn volume_unit_candidates<'a>(
    device: &UsbDevice,
    topology: &'a AudioControlTopology,
    terminal_link: u8,
) -> Vec<&'a FeatureUnit> {
    volume_unit_walk(device, topology, terminal_link).units
}

/// [`volume_unit_candidates`] with the walk's `conflict`: whether the
/// descriptors alone already refuse the route (a unit-free path merging into
/// a controlled output or reaching a listener output, or no set with exactly
/// one unit per path), whatever
/// the units' RANGE reads later find.
pub(super) fn volume_unit_walk<'a>(
    device: &UsbDevice,
    topology: &'a AudioControlTopology,
    terminal_link: u8,
) -> VolumePathWalk<'a> {
    let walk = walk_volume_paths(device, topology, terminal_link, |unit| {
        let usable = topology
            .protocol
            .volume_channels(&unit_controls(device, unit))
            .is_some();
        Ok::<_, std::convert::Infallible>(if usable {
            UnitTake::Take
        } else {
            UnitTake::PassOver
        })
    });
    match walk {
        Ok(walk) => walk,
        Err(never) => match never {},
    }
}

/// `unit`'s bmaControls after the exact-ID master and channel quirks of
/// parse_audio_feature_unit (references/linux/sound/usb/mixer.c:2265-2280),
/// keyed on the VID:PID read from the opened device. They apply under every
/// quirk policy: they keep the start-up step off a control that takes the write
/// but does nothing.
pub(super) fn unit_controls(device: &UsbDevice, unit: &FeatureUnit) -> Vec<u32> {
    match crate::quirk::feature_unit_channel_rule(device.vendor_id, device.product_id) {
        Some(rule) => rule.apply(&unit.bma_controls),
        None => unit.bma_controls.clone(),
    }
}

/// A volume discovery that failed, with the unit set the stream's terminal
/// resolved to if the descriptors got that far and the failure was a transfer
/// that may pass. A refusal the descriptors cause names no unit set, so it
/// never keeps an earlier route (Task 4 review, fix round 2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct VolumeDiscoveryError {
    pub(super) message: String,
    pub(super) unit_set: Option<VolumeUnitSet>,
}

impl From<String> for VolumeDiscoveryError {
    /// A failure before the unit set was known.
    fn from(message: String) -> Self {
        Self {
            message,
            unit_set: None,
        }
    }
}

impl From<HardwareVolumeControl> for HardwareVolumeRoute {
    fn from(unit: HardwareVolumeControl) -> Self {
        Self {
            unit_set: VolumeUnitSet {
                interface_number: unit.interface_number,
                unit_ids: vec![unit.feature_unit_id],
            },
            units: vec![unit],
        }
    }
}

impl HardwareVolumeRoute {
    /// `None` for no units: the route has no hardware volume.
    pub(super) fn new(units: Vec<HardwareVolumeControl>, unit_set: VolumeUnitSet) -> Option<Self> {
        (!units.is_empty()).then_some(Self { units, unit_set })
    }

    /// The descriptor-level unit set the route was built from.
    pub(super) fn unit_set(&self) -> &VolumeUnitSet {
        &self.unit_set
    }

    /// The unit whose range is the control's range and whose level is reported.
    pub(super) fn primary(&self) -> &HardwareVolumeControl {
        &self.units[0]
    }

    pub(super) fn units(&self) -> &[HardwareVolumeControl] {
        &self.units
    }

    /// Whether `other` drives the same units, in the same order, the same way.
    pub(super) fn same_route(&self, other: &HardwareVolumeRoute) -> bool {
        self.units.len() == other.units.len()
            && self
                .units
                .iter()
                .zip(&other.units)
                .all(|(unit, other)| unit.same_route(other))
    }

    /// Every unit has a writable master mute: muting the route mutes every
    /// branch, so a route with one unit that cannot mute has no mute.
    pub(super) fn has_mute(&self) -> bool {
        self.units.iter().all(|unit| unit.mute_channel.is_some())
    }

    /// The highest minimum of the route's units, in dB. Below it some unit
    /// cannot follow the primary, and its branch would be louder than the
    /// reported level, so the primary is never set below it.
    pub(super) fn floor_db(&self) -> f64 {
        self.units
            .iter()
            .map(|unit| {
                unit.curve()
                    .range_db(volume_bounds(&unit.ranges).0, &unit.ranges)
            })
            .fold(f64::NEG_INFINITY, f64::max)
    }

    /// The lowest step of the primary's lattice at or above `db` (its maximum
    /// if there is none): a primary level no unit that follows it exceeds.
    pub(super) fn primary_at_least(&self, db: f64) -> i16 {
        let curve = self.primary().curve();
        let ranges = &self.primary().ranges;
        let min = volume_bounds(ranges).0;
        if db == f64::NEG_INFINITY {
            return min;
        }
        let below = curve.floor_db(db, ranges).unwrap_or(min);
        if curve.db(below, ranges) >= db {
            below
        } else {
            crate::volume_control::adjacent_raw(below, 1, ranges)
        }
    }

    /// The quietest raw level the control sets on the primary: its own minimum
    /// on a one-unit route, else the step at or above [`Self::floor_db`]
    /// (review fix 2 of the 2026-11-28 grounding review: the reported level is
    /// an upper bound on every branch).
    pub(super) fn primary_floor_raw(&self) -> i16 {
        let own = volume_bounds(&self.primary().ranges).0;
        if self.units.len() == 1 {
            return own;
        }
        self.primary_at_least(self.floor_db()).max(own)
    }

    /// The raw level of every unit, in unit order, when the primary is set to
    /// `primary_raw`. A unit with the primary's ranges takes the same value, so
    /// units that match move in step. A unit with other ranges takes the
    /// primary's level in dB, rounded down on its own lattice and clamped to its
    /// own range ([`VolumeCurve::follow_db`]).
    pub(super) fn targets(&self, primary_raw: i16) -> Vec<i16> {
        let primary = self.primary();
        let db = primary.curve().db(primary_raw, &primary.ranges);
        self.units
            .iter()
            .enumerate()
            .map(|(index, unit)| {
                if index == 0 {
                    return primary_raw;
                }
                // A silent primary: the others go to their minimum, never the
                // silence code (follow_db of -inf).
                if unit.ranges == primary.ranges
                    && unit.curve() == primary.curve()
                    && primary_raw != crate::volume::RAW_SILENCE
                {
                    primary_raw
                } else {
                    unit.curve().follow_db(db, &unit.ranges)
                }
            })
            .collect()
    }
}
