//! Standalone PCM IN ownership. Duplex and implicit-feedback fan-out must join
//! this pool rather than opening a second owner of the same endpoint.
use super::*;
use crate::capture::{CaptureBuffer, CaptureFormat, CapturePacket, CaptureRequest, ChannelMap};
use crate::error::OrControl;
use std::collections::VecDeque;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CaptureEndpoint {
    pub(crate) configuration: u8,
    pub(crate) interface: u8,
    pub(crate) alternate: u8,
    pub(crate) address: u8,
    pub(crate) service_us: u32,
    pub(crate) packet_bytes: usize,
    pub(crate) format: CaptureFormat,
    pub(super) protocol: u8,
    pub(super) terminal: u8,
    pub(super) control: u8,
    pub(super) control_descriptors: Vec<u8>,
    endpoint_descriptors: Vec<u8>,
    sampling_control: bool,
    fixed_rate: bool,
    pub(super) vendor_pcm: Option<vendor_pcm::VendorPcm>,
    pub(super) adc3_route: Option<adc3::Adc3Route>,
    pub(super) standard_feedforward: Option<adc3::FeedforwardEndpoint>,
    /// An Adaptive IN that is its alternate's only endpoint, so it has no
    /// sync OUT pipe. ALSA streams it without one
    /// (references/linux/sound/usb/pcm.c:356-364); like an adaptive IN with
    /// a rate pipe it follows the host's timing.
    adaptive_untimed: bool,
    /// The device sends this alternate's PCM most-significant byte first
    /// (`encode::big_endian_pcm_alternate`); reads swap it back to the
    /// little-endian layout the capture API documents.
    pub(crate) pcm_big_endian: bool,
}

impl CaptureEndpoint {
    /// Variable UAC1 capture without endpoint rate control can be admitted only
    /// as host-paced adaptive capture (through its standard host-timing pipe,
    /// or as a sole adaptive IN without one) and a live PCM proof.
    pub(super) fn requires_host_rate_proof(&self) -> bool {
        self.protocol == 0
            && !self.sampling_control
            && !self.fixed_rate
            && (self.standard_feedforward.is_some() || self.adaptive_untimed)
    }

    pub(super) fn feedforward(&self) -> Option<adc3::FeedforwardEndpoint> {
        self.standard_feedforward
            .or_else(|| self.adc3_route.as_ref().and_then(|route| route.feedforward))
    }
}

#[derive(Clone)]
struct RawInterface<'a> {
    number: u8,
    alternate: u8,
    class: u8,
    subclass: u8,
    protocol: u8,
    declared_endpoints: u8,
    descriptors: Vec<&'a [u8]>,
}

fn raw_interfaces(raw: &[u8]) -> Result<Vec<RawInterface<'_>>, String> {
    let mut interfaces: Vec<RawInterface<'_>> = Vec::new();
    let mut offset = 0usize;
    while offset < raw.len() {
        let length = raw.get(offset).copied().map(usize::from).unwrap_or(0);
        if length < 2 || offset + length > raw.len() {
            return Err("truncated capture configuration descriptor".into());
        }
        let d = &raw[offset..offset + length];
        if d[1] == 4 {
            if length < 9 {
                return Err("short interface descriptor".into());
            }
            interfaces.push(RawInterface {
                number: d[2],
                alternate: d[3],
                class: d[5],
                subclass: d[6],
                // DESC-12: an AudioStreaming interface with an unknown
                // protocol is UAC1, as Linux assumes (stream.c:1178-1184).
                // An AudioControl interface likewise (mixer.c:3916-3926,
                // card.c:341-350, "assuming v1").
                protocol: if d[5] == USB_CLASS_AUDIO && d[6] == USB_SUBCLASS_AUDIOSTREAMING {
                    super::scan::alsa_as_protocol(d[7])
                } else if d[5] == USB_CLASS_AUDIO && d[6] == USB_SUBCLASS_AUDIOCONTROL {
                    super::scan::alsa_ac_protocol(d[7])
                } else {
                    d[7]
                },
                declared_endpoints: d[4],
                descriptors: Vec::new(),
            });
        } else if let Some(interface) = interfaces.last_mut() {
            interface.descriptors.push(d);
        }
        offset += length;
    }
    Ok(interfaces)
}

fn capture_control<'a, 'raw>(
    raw: &[u8],
    interfaces: &'a [RawInterface<'raw>],
    streaming: &RawInterface<'_>,
) -> Option<&'a RawInterface<'raw>> {
    let mut owners = interfaces.iter().filter(|ac| {
        if ac.class != USB_CLASS_AUDIO
            || ac.subclass != USB_SUBCLASS_AUDIOCONTROL
            || ac.alternate != 0
            || ac.protocol != streaming.protocol
        {
            return false;
        }
        if streaming.protocol == 0 {
            ac.descriptors.iter().any(|d| {
                d.len() >= 8
                    && d[1] == USB_DT_CS_INTERFACE
                    && d[2] == 1
                    && d.len() == 8 + usize::from(d[7])
                    && d[8..].contains(&streaming.number)
            })
        } else if streaming.protocol == 0x30 {
            let Ok(functions) = adc3::functions(raw) else {
                return false;
            };
            let owners: Vec<_> = functions
                .iter()
                .filter(|iad| {
                    u16::from(streaming.number) >= u16::from(iad.b_first_interface)
                        && u16::from(streaming.number)
                            < u16::from(iad.b_first_interface) + u16::from(iad.b_interface_count)
                })
                .collect();
            owners.len() == 1
                && owners[0].b_first_interface == ac.number
                && crate::descriptors::uac3::function_profile(owners[0], 0x30).is_ok()
        } else {
            audio_functions(raw)
                .iter()
                .any(|(control, ids)| *control == ac.number && ids.contains(&streaming.number))
        }
    });
    let owner = owners.next()?;
    if owners.next().is_some() {
        return None;
    }
    Some(owner)
}

// UAC1 capture links an Output Terminal, so follow source entities back to the
// terminal/mixer's explicit channel cluster. Never guess stereo from a count.
#[derive(Clone)]
enum ClusterCache {
    Unknown,
    Visiting,
    Failed,
    Resolved(ChannelMap, usize),
}

// One resolver belongs to one AC snapshot and one requested channel count.
// Cache subtree depth with successful maps so a cached result cannot bypass
// the independent recursion limit on a longer path.
struct Uac1ClusterResolver<'a> {
    index: [Option<&'a [u8]>; 256],
    duplicate: [bool; 256],
    cache: Vec<ClusterCache>,
    channels: u16,
    work: usize,
}

#[derive(Clone, Copy)]
enum ClusterFailure {
    Intrinsic,
    Cycle,
    Limit,
}

impl<'a> Uac1ClusterResolver<'a> {
    fn new(descriptors: &[&'a [u8]], channels: u16) -> Self {
        let mut index = [None; 256];
        let mut duplicate = [false; 256];
        let mut work = 0usize;
        for &d in descriptors {
            if d.len() >= 4 && d[1] == USB_DT_CS_INTERFACE && d[2] != 1 && d[3] != 0 {
                let id = usize::from(d[3]);
                duplicate[id] |= index[id].is_some();
                index[id] = Some(d);
                work = work.saturating_add(d.len());
            }
        }
        Self {
            index,
            duplicate,
            cache: vec![ClusterCache::Unknown; 256],
            channels,
            work: work.saturating_mul(32).max(1),
        }
    }

    fn resolve(&mut self, id: u8, depth: usize) -> Result<(ChannelMap, usize), ClusterFailure> {
        if depth >= 32 || self.work == 0 {
            return Err(ClusterFailure::Limit);
        }
        self.work -= 1;
        let key = usize::from(id);
        if id == 0 || self.duplicate[key] {
            return Err(ClusterFailure::Intrinsic);
        }
        match &self.cache[key] {
            ClusterCache::Visiting => return Err(ClusterFailure::Cycle),
            ClusterCache::Failed => return Err(ClusterFailure::Intrinsic),
            ClusterCache::Resolved(map, height) => {
                return if depth + height <= 32 {
                    Ok((map.clone(), *height))
                } else {
                    Err(ClusterFailure::Limit)
                }
            }
            ClusterCache::Unknown => {}
        }
        let Some(d) = self.index[key] else {
            return Err(ClusterFailure::Intrinsic);
        };
        self.cache[key] = ClusterCache::Visiting;
        let channels = self.channels;
        let cluster = |offset: usize| -> Result<(ChannelMap, usize), ClusterFailure> {
            if d.len() < offset + 4 || u16::from(d[offset]) != channels {
                return Err(ClusterFailure::Intrinsic);
            }
            ChannelMap::uac1_descriptor(
                channels,
                u16::from_le_bytes([d[offset + 1], d[offset + 2]]),
            )
            .map(|map| (map, 1))
            .map_err(|_| ClusterFailure::Intrinsic)
        };
        let result = match d[2] {
            2 if d.len() >= 12 => cluster(7),
            3 if d.len() >= 9 => self.resolve(d[7], depth + 1).map(|(m, h)| (m, h + 1)),
            6 if d.len() >= 7 => self.resolve(d[4], depth + 1).map(|(m, h)| (m, h + 1)),
            4 if d.len() >= 5 => cluster(5 + usize::from(d[4])),
            7 | 8 if d.len() >= 7 => cluster(7 + usize::from(d[6])),
            5 if d.len() >= 6 && d.len() == 6 + usize::from(d[4]) => {
                let mut result: Result<Option<(ChannelMap, usize)>, ClusterFailure> = Ok(None);
                for source in &d[5..5 + usize::from(d[4])] {
                    result = match (result, self.resolve(*source, depth + 1)) {
                        (Err(e), _) | (_, Err(e)) => Err(e),
                        (Ok(None), Ok((map, height))) => Ok(Some((map, height + 1))),
                        (Ok(Some((old, height))), Ok((map, child_height))) if old == map => {
                            Ok(Some((old, height.max(child_height + 1))))
                        }
                        _ => Err(ClusterFailure::Intrinsic),
                    };
                    if result.is_err() {
                        break;
                    }
                }
                result.and_then(|r| r.ok_or(ClusterFailure::Intrinsic))
            }
            _ => Err(ClusterFailure::Intrinsic),
        };
        self.cache[key] = match &result {
            Ok((map, height)) => ClusterCache::Resolved(map.clone(), *height),
            Err(ClusterFailure::Intrinsic) => ClusterCache::Failed,
            Err(ClusterFailure::Cycle | ClusterFailure::Limit) => ClusterCache::Unknown,
        };
        result
    }
}

/// Parse only standard linear Type I PCM; reject private/float/raw dialects.
fn capture_format(
    as_interface: &RawInterface<'_>,
    control: &RawInterface<'_>,
    rate: u32,
    usb_id: Option<(u16, u16)>,
) -> Option<(CaptureFormat, u8, bool)> {
    let mut generals = as_interface
        .descriptors
        .iter()
        .copied()
        .filter(|d| d.len() >= 3 && d[1] == USB_DT_CS_INTERFACE && d[2] == 1);
    let general = generals.next()?;
    if generals.next().is_some() {
        return None;
    }
    let terminal = *general.get(3)?;
    // DESC-9 / CAP-5: Linux's UAC1 terminal lookup is optional (it only reads
    // channels from an Input Terminal it finds, stream.c:753-759), and UAC2
    // takes the first Input Terminal (bLength >= 17) or Output Terminal
    // (bLength >= 12) with the linked ID, of any wTerminalType
    // (stream.c:650-684, 789-806; validate.c minimum lengths). The clock is
    // resolved from that terminal later, which refuses on its own if the
    // terminal carries no provable clock.
    if as_interface.protocol == 0x20
        && !control.descriptors.iter().any(|d| {
            d.len() >= 4
                && d[1] == USB_DT_CS_INTERFACE
                && d[3] == terminal
                && ((d[2] == 2 && d.len() >= 17) || (d[2] == 3 && d.len() >= 12))
        })
    {
        return None;
    }
    let mut formats = as_interface
        .descriptors
        .iter()
        .copied()
        .filter(|d| d.len() >= 4 && d[1] == USB_DT_CS_INTERFACE && d[2] == 2 && d[3] == 1);
    let pcm = formats.next()?;
    if formats.next().is_some() {
        return None;
    }
    if as_interface.protocol == 0 {
        // DESC-9 / CAP-5: minimum lengths, as Linux checks them: AS_GENERAL
        // `bLength < sizeof(*as)` (7, stream.c:743-748), Format Type
        // `bLength < 8` (stream.c:823-829) and the rate table
        // `fmt[0] < offset + 1 + 3 * n` (format.c:211-216).
        if general.len() < 7
            || uac1_type_i_format_tag(u16::from_le_bytes([general[5], general[6]]))
                != FORMAT_TAG_PCM
            || pcm.len() < 8
        {
            return None;
        }
        let channels = u16::from(pcm[4]);
        let rate_count = usize::from(pcm[7]);
        let read_rate =
            |offset| u32::from_le_bytes([pcm[offset], pcm[offset + 1], pcm[offset + 2], 0]);
        let table: Vec<SamplingFrequencySubrange> = if rate_count == 0 {
            if pcm.len() < 14 {
                return None;
            }
            let (min, max) = (read_rate(8), read_rate(11));
            if min == 0 || min > max {
                return None;
            }
            vec![SamplingFrequencySubrange { min, max, res: 1 }]
        } else {
            if pcm.len() < 8 + 3 * rate_count {
                return None;
            }
            (0..rate_count)
                .map(|i| {
                    let rate = read_rate(8 + i * 3);
                    SamplingFrequencySubrange {
                        min: rate,
                        max: rate,
                        res: 0,
                    }
                })
                .collect()
        };
        // DESC2-5: Linux's v1 rate-table device corrections, SourceBacked
        // (format.c:234-248, 266-272).
        let correction = super::rate_filters::Uac1RateCorrection::for_alternate(
            settings().config.quirk_policy == crate::quirk::QuirkPolicy::SourceBacked,
            usb_id,
            as_interface.alternate,
            as_interface
                .descriptors
                .iter()
                .find(|d| d.len() >= 7 && d[1] == 5)
                .map(|d| u16::from_le_bytes([d[4], d[5]])),
            &as_interface
                .descriptors
                .iter()
                .filter(|d| d.len() >= 2 && d[1] == USB_DT_CS_INTERFACE)
                .flat_map(|d| d.iter().copied())
                .collect::<Vec<_>>(),
        );
        let table = correction.map_or(table.clone(), |correction| correction.correct(&table));
        if !table
            .iter()
            .any(|range| rate >= range.min && rate <= range.max)
        {
            return None;
        }
        let fixed = match correction {
            Some(_) => table.len() == 1 && table[0].min == table[0].max,
            None if rate_count == 0 => table[0].min == table[0].max,
            None => rate_count == 1,
        };
        let map = Uac1ClusterResolver::new(&control.descriptors, channels)
            .resolve(general[3], 0)
            .ok()
            .map(|(map, _)| map)
            .or_else(|| ChannelMap::uac1(channels, 0).ok())?;
        Some((
            CaptureFormat::pcm(rate, container_bit_resolution(pcm[5], pcm[6]), pcm[5], map).ok()?,
            general[3],
            fixed,
        ))
    } else if as_interface.protocol == 0x20 {
        // Linux needs only minimum lengths: AS_GENERAL bLength >= 16 and
        // Format Type bLength >= 6 (references/linux/sound/usb/stream.c:774-779
        // and 823-829, snd_usb_get_audioformat_uac12). Bytes past them are an
        // extension: Focusrite's 10-byte Format Type carries a maximum rate in
        // bytes 6..9, which only the rate rule reads (format.c:328-329,
        // 368-369; rate_filters.rs). Playback parses the same way
        // (scan.rs parse_streaming_extra).
        if general.len() < 16 || general[5] != 1 || pcm.len() < 6 {
            return None;
        }
        let formats = uac2_type_i_formats(u32::from_le_bytes(general[6..10].try_into().ok()?));
        if formats & 1 == 0 {
            return None;
        }
        // FMT-5 / DESC-9: a mask with more bits than channels or a reserved
        // bit is truncated as Linux's convert_chmap does (stream.c:303-317),
        // never a reason to drop the alternate.
        let map = ChannelMap::uac2_descriptor(
            u16::from(general[10]),
            u32::from_le_bytes(general[11..15].try_into().ok()?),
        )
        .ok()?;
        Some((
            CaptureFormat::pcm(rate, container_bit_resolution(pcm[4], pcm[5]), pcm[4], map).ok()?,
            general[3],
            false,
        ))
    } else {
        None
    }
}

/// Keep endpoint extras scoped to this endpoint. In particular, a companion
/// belonging to another endpoint or alternate cannot qualify a capture pipe.
fn capture_input_geometry(
    interface: &RawInterface<'_>,
    index: usize,
    speed: Speed,
) -> Option<(usize, u32)> {
    let ep = *interface.descriptors.get(index)?;
    if ep.len() < 7
        || ep[1] != 5
        || ep[2] & 0x80 == 0
        || ep[2] & 0x0f == 0
        || ep[2] & 0x70 != 0
        || ep[3] & 3 != 1
        || !matches!((ep[3] >> 4) & 3, 0 | 2)
        || !(1..=16).contains(&ep[6])
    {
        return None;
    }
    iso_endpoint_geometry(interface, index, speed)
}

/// Shared packet geometry after the caller proves direction and endpoint role.
fn iso_endpoint_geometry(
    interface: &RawInterface<'_>,
    index: usize,
    speed: Speed,
) -> Option<(usize, u32)> {
    let ep = *interface.descriptors.get(index)?;
    if ep.len() < 7 || ep[1] != 5 || !(1..=16).contains(&ep[6]) {
        return None;
    }
    let packet = u16::from_le_bytes([ep[4], ep[5]]);
    if matches!(speed, Speed::Super | Speed::SuperPlus) {
        let extra: Vec<_> = interface.descriptors[index + 1..]
            .iter()
            .take_while(|d| d[1] != 5)
            .flat_map(|d| d.iter().copied())
            .collect();
        let (capacity, service, _) =
            super::endpoint_geometry::ss_endpoint_geometry(packet, ep[6], &extra, speed, true)
                .ok()?;
        return Some((capacity, service));
    }
    let base = packet & 0x7ff;
    if !matches!(speed, Speed::Full | Speed::High)
        || packet & 0xe000 != 0
        || base == 0
        || (speed == Speed::Full && (base > 1023 || packet & 0x1800 != 0))
        || (speed == Speed::High && (base > 1024 || (packet >> 11) & 3 == 3))
    {
        return None;
    }
    Some((
        effective_iso_packet_bytes(packet, speed),
        service_interval_micros(speed, ep[6]),
    ))
}

/// Adaptive UAC1/2 IN requires its same-alternate, explicit timing OUT pipe.
fn standard_capture_feedforward(
    interface: &RawInterface<'_>,
    index: usize,
    speed: Speed,
    disabled: bool,
) -> Result<Option<(adc3::FeedforwardEndpoint, usize)>, String> {
    let ep = interface.descriptors[index];
    if !matches!(interface.protocol, 0 | 0x20) || (ep[3] >> 2) & 3 != 2 {
        return Ok(None);
    }
    // The alternate's only endpoint has no sync pipe to pair with: ALSA
    // returns before looking for one (`bNumEndpoints < 2`,
    // references/linux/sound/usb/pcm.c:356-364, snd_usb_audioformat_set_sync_ep)
    // and streams the IN on its own, although UAC1 §3.7.2.2 expects a sync
    // OUT (references/usb-if/text/uac1_audio10.txt:1458-1459). A second
    // endpoint keeps the strict pairing below (pcm.c:378-390).
    if sole_endpoint(interface) {
        return Ok(None);
    }
    if disabled {
        return Err("adaptive capture requires enabled feedforward".into());
    }
    if interface.declared_endpoints != 2 {
        return Err("adaptive capture requires exactly two declared endpoints".into());
    }
    super::standard_feedforward::find_standard_capture_feedforward(
        interface.protocol,
        ep,
        &interface.descriptors,
        speed,
    )
    .map(Some)
}

/// The alternate declares and carries exactly one endpoint.
fn sole_endpoint(interface: &RawInterface<'_>) -> bool {
    interface.declared_endpoints == 1
        && interface
            .descriptors
            .iter()
            .filter(|d| d.len() >= 2 && d[1] == 5)
            .count()
            == 1
}

/// The CS_ENDPOINT descriptor that carries the EP_GENERAL record of an
/// alternate, searched where Linux searches (`parse_uac_endpoint_attributes`,
/// references/linux/sound/usb/stream.c:595-607) and in its order
/// (`clock::ep_general_places`): after the alternate's first endpoint in
/// descriptor order, then after its second ("Creamware Noah has this
/// descriptor after the 2nd endpoint"), then among the interface's
/// descriptors before its first endpoint ("Some devices have it directly
/// *before* the standard endpoint"). Linux does not ask which endpoint is the
/// data endpoint, so a sync endpoint listed first is searched first. The
/// first CS_ENDPOINT descriptor of the first place that has one is taken
/// (CAP-6).
fn uac1_capture_ep_general<'a>(interface: &RawInterface<'a>) -> Option<&'a [u8]> {
    let descriptors = &interface.descriptors[..];
    let endpoints: Vec<usize> = descriptors
        .iter()
        .enumerate()
        .filter(|(_, d)| d.len() >= 2 && d[1] == 5)
        .map(|(at, _)| at)
        .collect();
    // The descriptors after each endpoint, up to the next endpoint.
    let after: Vec<&[&'a [u8]]> = endpoints
        .iter()
        .enumerate()
        .map(|(n, &at)| {
            let end = endpoints.get(n + 1).copied().unwrap_or(descriptors.len());
            &descriptors[at + 1..end]
        })
        .collect();
    let before = &descriptors[..endpoints.first().copied().unwrap_or(descriptors.len())];
    ep_general_places(&after, before)
        .iter()
        .find_map(|place| place.iter().find(|d| d[1] == 0x25))
        .copied()
}

fn scoped_endpoint_descriptors<'a>(
    interface: &'a RawInterface<'_>,
    index: usize,
) -> impl Iterator<Item = u8> + 'a {
    interface.descriptors[index..]
        .iter()
        .take(1)
        .chain(
            interface.descriptors[index + 1..]
                .iter()
                .take_while(|d| d[1] != 5),
        )
        .flat_map(|d| d.iter().copied())
}

/// Claim discovery is structural: prove SS geometry without assuming a rate.
/// ADC3 retains its own descriptor admission and activation proof.
fn claimable_capture_input(interface: &RawInterface<'_>, speed: Speed) -> bool {
    interface.descriptors.iter().enumerate().any(|(index, ep)| {
        if ep.len() < 7 || ep[1] != 5 {
            return false;
        }
        if standard_capture_feedforward(interface, index, speed, false).is_err() {
            return false;
        }
        if interface.protocol != 0x30 && matches!(speed, Speed::Super | Speed::SuperPlus) {
            return capture_input_geometry(interface, index, speed).is_some();
        }
        ep.len() >= 7
            && ep[1] == 5
            && ep[2] & 0x80 != 0
            && ep[2] & 0x0f != 0
            && ep[3] & 3 == 1
            && matches!((ep[3] >> 4) & 3, 0 | 2)
    })
}

pub(super) fn capture_candidates(
    raw: &[u8],
    configuration: u8,
    speed: Speed,
    rate: u32,
    usb_id: Option<(u16, u16)>,
) -> Result<Vec<CaptureEndpoint>, String> {
    if !matches!(
        speed,
        Speed::Full | Speed::High | Speed::Super | Speed::SuperPlus
    ) {
        return Err("capture requires a recognized Full, High or SuperSpeed USB link".into());
    }
    let interfaces = raw_interfaces(raw)?;
    let mut candidates = Vec::new();
    for interface in &interfaces {
        if interface.class != USB_CLASS_AUDIO
            || interface.subclass != USB_SUBCLASS_AUDIOSTREAMING
            || interface.alternate == 0
            || !matches!(interface.protocol, 0 | 0x20)
        {
            continue;
        }
        let Some(control) = capture_control(raw, &interfaces, interface) else {
            continue;
        };
        let Some((format, terminal, fixed_rate)) = capture_format(interface, control, rate, usb_id)
        else {
            continue;
        };
        for (index, ep) in interface.descriptors.iter().enumerate() {
            let Some((packet_bytes, service_us)) = capture_input_geometry(interface, index, speed)
            else {
                continue;
            };
            if packet_bytes < required_max_packet_bytes(rate, service_us, format.bytes_per_frame())
            {
                continue;
            }
            let Ok(timing) = standard_capture_feedforward(interface, index, speed, false) else {
                continue;
            };
            if timing.is_some_and(|(pipe, _)| pipe.nominal(rate).is_err()) {
                continue;
            }
            let mut endpoint_descriptors: Vec<_> =
                scoped_endpoint_descriptors(interface, index).collect();
            // The UAC1 EP_GENERAL Linux finds (CAP-6, in descriptor order)
            // is recorded right after the data endpoint, where the activation
            // proof (`uac1_capture_sampling_control`) reads the endpoint's
            // record. When it is not the data endpoint's own first record
            // (none, or another endpoint listed first has one), the data
            // endpoint's own CS_ENDPOINT records give way to it.
            if interface.protocol == 0 {
                let own = interface.descriptors[index + 1..]
                    .iter()
                    .take_while(|d| d[1] != 5)
                    .find(|d| d[1] == 0x25)
                    .copied();
                let linux = uac1_capture_ep_general(interface);
                if linux.map(<[u8]>::as_ptr) != own.map(<[u8]>::as_ptr) {
                    endpoint_descriptors = std::iter::once(*ep)
                        .chain(linux)
                        .chain(
                            interface.descriptors[index + 1..]
                                .iter()
                                .take_while(|d| d[1] != 5)
                                .filter(|d| d[1] != 0x25)
                                .copied(),
                        )
                        .flat_map(|d| d.iter().copied())
                        .collect();
                }
            }
            if let Some((_, timing_index)) = timing {
                endpoint_descriptors.extend(scoped_endpoint_descriptors(interface, timing_index));
            }
            let sampling_control = uac1_capture_ep_general(interface)
                .is_some_and(|d| d.len() >= 7 && d[2] == 1 && d[3] & 1 != 0);
            let candidate = CaptureEndpoint {
                configuration,
                interface: interface.number,
                alternate: interface.alternate,
                address: ep[2],
                service_us,
                packet_bytes,
                format: format.clone(),
                protocol: interface.protocol,
                terminal,
                control: control.number,
                control_descriptors: control
                    .descriptors
                    .iter()
                    .filter(|d| d[1] == USB_DT_CS_INTERFACE)
                    .flat_map(|d| d.iter().copied())
                    .collect(),
                endpoint_descriptors,
                standard_feedforward: timing.map(|(pipe, _)| pipe),
                adaptive_untimed: (ep[3] >> 2) & 3 == 2 && sole_endpoint(interface),
                sampling_control,
                fixed_rate,
                adc3_route: None,
                vendor_pcm: None,
                // references/linux/sound/usb/quirks.c:1809-1831 has no
                // direction: the M-Audio capture alternates are big-endian too.
                pcm_big_endian: pcm_alternate_is_big_endian(
                    usb_id,
                    interface.alternate,
                    FORMAT_TAG_PCM,
                    format.subslot_bytes(),
                ),
            };
            // Refuse unqualified variable UAC1 alternates before selection so
            // they cannot hide a later, explicitly host-timed alternate.
            if candidate.protocol == 0
                && !candidate.sampling_control
                && !candidate.fixed_rate
                && uac1_capture_sampling_control(&candidate).is_err()
            {
                continue;
            }
            candidates.push(candidate);
        }
    }
    Ok(candidates)
}

/// Rebuild the selected standard pipe from fresh wire descriptors, including
/// records whose malformed duplicates would otherwise disappear during parsing.
fn reprove_standard_capture(
    raw: &[u8],
    speed: Speed,
    candidate: &CaptureEndpoint,
) -> Result<(), Error> {
    if raw.len() < 9
        || raw[0] != 9
        || raw[1] != 2
        || usize::from(u16::from_le_bytes([raw[2], raw[3]])) != raw.len()
        || raw[5] != candidate.configuration
    {
        return Err(Error::InvalidState(
            "standard capture configuration header changed".into(),
        ));
    }
    let interfaces = raw_interfaces(raw).map_err(Error::Control)?;
    let mut selected = interfaces.iter().filter(|interface| {
        interface.number == candidate.interface && interface.alternate == candidate.alternate
    });
    let interface = selected
        .next()
        .ok_or_else(|| Error::InvalidState("standard capture alternate disappeared".into()))?;
    if selected.next().is_some()
        || interfaces
            .iter()
            .filter(|interface| interface.number == candidate.control && interface.alternate == 0)
            .count()
            != 1
        || interface
            .descriptors
            .iter()
            .filter(|d| d.len() >= 3 && d[1] == 5 && d[2] == candidate.address)
            .count()
            != 1
    {
        return Err(Error::InvalidState(
            "standard capture descriptors are ambiguous".into(),
        ));
    }
    let rebuilt = capture_candidates(
        raw,
        candidate.configuration,
        speed,
        candidate.format.sample_rate(),
        None,
    )
    .map_err(Error::Control)?;
    let mut matching = rebuilt.iter().filter(|endpoint| {
        endpoint.interface == candidate.interface
            && endpoint.alternate == candidate.alternate
            && endpoint.address == candidate.address
    });
    // The byte order follows from the device ID (fixed for this handle), the
    // alternate and the subslot, which the comparison below already covers.
    let descriptors_only = CaptureEndpoint {
        pcm_big_endian: false,
        ..candidate.clone()
    };
    if matching.next() != Some(&descriptors_only) || matching.next().is_some() {
        return Err(Error::InvalidState(
            "standard capture descriptor profile changed".into(),
        ));
    }
    Ok(())
}

pub(super) fn verify_standard_capture(
    claimed: &ClaimedHandle,
    candidate: &CaptureEndpoint,
) -> Result<(), Error> {
    if candidate.vendor_pcm.is_some()
        || candidate.adc3_route.is_some()
        || !matches!(candidate.protocol, 0 | 0x20)
    {
        return Ok(());
    }
    if candidate.standard_feedforward.is_some() && settings().disable_feedback() {
        return Err(Error::Unsupported {
            reason: "adaptive capture requires enabled feedforward".into(),
            offered: vec![],
        });
    }
    claimed
        .ensure_interface_claimed(candidate.interface)
        .map_err(Error::Claim)?;
    claimed
        .ensure_interface_claimed(candidate.control)
        .map_err(Error::Claim)?;
    let map_control_error = |e: rusb::Error| {
        if e == rusb::Error::NoDevice {
            Error::DeviceLost
        } else {
            Error::Control(e.to_string())
        }
    };
    let active = claimed
        .handle
        .active_configuration()
        .map_err(map_control_error)?;
    let config = claimed
        .handle
        .device()
        .active_config_descriptor()
        .map_err(map_control_error)?;
    if active != candidate.configuration || config.number() != candidate.configuration {
        return Err(Error::InvalidState(
            "standard capture configuration changed".into(),
        ));
    }
    let raw = clock::read_active_configuration_bytes_checked(&claimed.handle, &config)?;
    if claimed
        .handle
        .active_configuration()
        .map_err(map_control_error)?
        != candidate.configuration
    {
        return Err(Error::InvalidState(
            "standard capture configuration changed during reproof".into(),
        ));
    }
    reprove_standard_capture(
        &raw,
        resolve_device_speed(&claimed.handle.device()),
        candidate,
    )
}

/// Host-timed and duplex activation need explicit endpoint control evidence. Discovery's bool
/// deliberately cannot distinguish a missing record from a bit-clear record.
pub(super) fn uac1_capture_sampling_control(capture: &CaptureEndpoint) -> Result<bool, Error> {
    let invalid = || Error::InvalidState("UAC1 capture sampling control is not proven".into());
    if capture.protocol != 0 || capture.vendor_pcm.is_some() || capture.adc3_route.is_some() {
        return Err(invalid());
    }
    let raw = &capture.endpoint_descriptors;
    let mut at = 0;
    let mut control = None;
    let mut max_packets_only = false;
    while at < raw.len() {
        let length = usize::from(raw[at]);
        if length < 2 || at + length > raw.len() {
            return Err(invalid());
        }
        let d = &raw[at..at + length];
        // The optional feedforward endpoint has its own control record.
        if at != 0 && d[1] == 5 {
            break;
        }
        if d[1] == 0x25 {
            // At least 7 bytes, as Linux reads it (stream.c:609) and as
            // capture discovery found it (CAP-6, DESC-9).
            if d.len() < 7 || d[2] != 1 || d[3] & !0x83 != 0 || d[4] > 2 || control.is_some() {
                return Err(invalid());
            }
            control = Some(d[3] & 1 != 0);
            max_packets_only = d[3] & 0x80 != 0;
        }
        at += length;
    }
    match control {
        Some(true) if capture.sampling_control => Ok(true),
        Some(false)
            if !capture.sampling_control
                && (capture.fixed_rate
                    || (capture.requires_host_rate_proof() && !max_packets_only)) =>
        {
            Ok(false)
        }
        _ => Err(invalid()),
    }
}

/// Return the unique UAC1 collection owning this exact selected AS alternate.
fn uac1_collection_owner<'a, 'raw>(
    interfaces: &'a [RawInterface<'raw>],
    streaming: &RawInterface<'_>,
) -> Result<&'a RawInterface<'raw>, Error> {
    let invalid = || {
        Error::InvalidState("UAC1 duplex AudioControl collection is ambiguous or malformed".into())
    };
    let mut owners = Vec::new();
    for ac in interfaces.iter().filter(|ac| {
        ac.class == USB_CLASS_AUDIO
            && ac.subclass == USB_SUBCLASS_AUDIOCONTROL
            && ac.protocol == 0
            && ac.alternate == 0
    }) {
        let headers: Vec<_> = ac
            .descriptors
            .iter()
            .copied()
            .filter(|d| d[1] == USB_DT_CS_INTERFACE && d.get(2) == Some(&1))
            .collect();
        // An unrelated malformed function cannot own this AS. A header that
        // actually names it must satisfy the complete collection contract.
        if !headers
            .iter()
            .any(|d| d.len() >= 8 && d[8..].contains(&streaming.number))
        {
            continue;
        }
        if headers.len() != 1 {
            return Err(invalid());
        }
        let header = headers[0];
        if header.len() < 8
            || header.len() != 8 + usize::from(header[7])
            || header[3..5] != [0, 1]
            || header[8..]
                .iter()
                .enumerate()
                .any(|(index, id)| header[8..8 + index].contains(id))
        {
            return Err(invalid());
        }
        if header[8..].contains(&streaming.number) {
            owners.push(ac);
        }
    }
    if owners.len() != 1
        || interfaces
            .iter()
            .filter(|interface| interface.number == owners[0].number && interface.alternate == 0)
            .count()
            != 1
    {
        return Err(invalid());
    }
    Ok(owners[0])
}

fn reprove_uac1_duplex_owners(
    raw: &[u8],
    speed: Speed,
    playback: &IsoStreamCandidate,
    capture: &CaptureEndpoint,
    playback_rate: u32,
) -> Result<(u8, bool, bool), Error> {
    let invalid =
        || Error::InvalidState("UAC1 duplex playback descriptor profile is not proven".into());
    if !playback.is_uac1
        || capture.protocol != 0
        || playback.configuration_number != capture.configuration
        || playback.usb_speed != speed
        || playback.alt_setting == 0
        || playback.interface_number == capture.interface
        || playback.native_dsd.is_some()
        || playback.uac2_formats.is_some()
        || playback.format_tag != 1
    {
        return Err(invalid());
    }
    reprove_standard_capture(raw, speed, capture)?;
    let interfaces = raw_interfaces(raw).map_err(Error::Control)?;
    let mut selected = interfaces.iter().filter(|interface| {
        interface.number == playback.interface_number && interface.alternate == playback.alt_setting
    });
    let output = selected.next().ok_or_else(invalid)?;
    if selected.next().is_some()
        || output.class != USB_CLASS_AUDIO
        || output.subclass != USB_SUBCLASS_AUDIOSTREAMING
        || output.protocol != 0
        || output.declared_endpoints as usize
            != output.descriptors.iter().filter(|d| d[1] == 5).count()
    {
        return Err(invalid());
    }
    let owner = uac1_collection_owner(&interfaces, output)?;
    let input = interfaces
        .iter()
        .find(|interface| {
            interface.number == capture.interface && interface.alternate == capture.alternate
        })
        .ok_or_else(invalid)?;
    if uac1_collection_owner(&interfaces, input)?.number != capture.control {
        return Err(invalid());
    }
    let generals: Vec<_> = output
        .descriptors
        .iter()
        .copied()
        .filter(|d| d[1] == USB_DT_CS_INTERFACE && d.get(2) == Some(&1))
        .collect();
    let formats: Vec<_> = output
        .descriptors
        .iter()
        .copied()
        .filter(|d| d[1] == USB_DT_CS_INTERFACE && d.get(2) == Some(&2))
        .collect();
    // AS_GENERAL is at least 7 bytes, as Linux reads it (`as->bLength <
    // sizeof(*as)`, references/linux/sound/usb/stream.c:744), and as the
    // playback rate profile reads it (`uac1_complete_rate_descriptor`).
    if generals.len() != 1 || generals[0].len() < 7 || formats.len() != 1 {
        return Err(invalid());
    }
    let general = generals[0];
    let format = formats[0];
    if playback.terminal_link != Some(general[3])
        || general[3] == 0
        || u16::from_le_bytes([general[5], general[6]]) != playback.format_tag
        || format.len() < 8
        || format[3] != 1
        || u16::from(format[4]) != playback.channels
        || format[5] != playback.subslot_size
        || format[6] != playback.bit_resolution
        || format.len()
            != if format[7] == 0 {
                14
            } else {
                8 + usize::from(format[7]) * 3
            }
    {
        return Err(invalid());
    }
    let rate = |at| u32::from_le_bytes([format[at], format[at + 1], format[at + 2], 0]);
    let requested = playback_rate;
    let valid_rate = |rate| (1..=0x7f_ffff).contains(&rate);
    if !valid_rate(requested) {
        return Err(invalid());
    }
    if format[7] == 0 {
        if !valid_rate(rate(8))
            || !valid_rate(rate(11))
            || rate(8) > rate(11)
            || requested < rate(8)
            || requested > rate(11)
        {
            return Err(invalid());
        }
    } else if (0..usize::from(format[7])).any(|index| !valid_rate(rate(8 + 3 * index)))
        || !(0..usize::from(format[7])).any(|index| rate(8 + 3 * index) == requested)
    {
        return Err(invalid());
    }
    let fixed_at_request = if format[7] == 0 {
        rate(8) == requested && rate(11) == requested
    } else {
        (0..usize::from(format[7])).all(|index| rate(8 + 3 * index) == requested)
    };
    let terminals: Vec<_> = owner
        .descriptors
        .iter()
        .copied()
        .filter(|d| d[1] == USB_DT_CS_INTERFACE && d.len() >= 4 && d[2] != 1 && d[3] == general[3])
        .collect();
    if terminals.len() != 1
        || terminals[0].len() != 12
        || terminals[0][2] != 2
        || terminals[0][4..6] != [1, 1]
        || u16::from(terminals[0][7]) != playback.channels
    {
        return Err(invalid());
    }
    let endpoints: Vec<_> = output
        .descriptors
        .iter()
        .enumerate()
        .filter(|(_, d)| d[1] == 5 && d.get(2) == Some(&playback.endpoint_address))
        .collect();
    if endpoints.len() != 1 {
        return Err(invalid());
    }
    let (index, ep) = endpoints[0];
    if ep.len() != 9
        || ep[2] & 0xf0 != 0
        || ep[2] & 15 == 0
        || ep[3] & 3 != 1
        || ep[6] != playback.endpoint_interval
        || ep[7] != playback.refresh
        || ep[8] != playback.synch_address
    {
        return Err(invalid());
    }
    let sync = match (ep[3] >> 2) & 3 {
        0 => SyncType::NoSync,
        1 => SyncType::Asynchronous,
        2 => SyncType::Adaptive,
        _ => SyncType::Synchronous,
    };
    let usage = match (ep[3] >> 4) & 3 {
        0 => UsageType::Data,
        2 => UsageType::FeedbackData,
        _ => return Err(invalid()),
    };
    if sync != playback.sync_type
        || usage != playback.usage_type
        || iso_endpoint_geometry(output, index, speed)
            != Some((playback.max_packet_bytes, playback.service_interval_us))
    {
        return Err(invalid());
    }
    // The playback endpoint's EP_GENERAL, found and read as the playback rate
    // profile (`clock::uac1_rate_profile`, CLK2-3) and Linux read it
    // (`parse_uac_endpoint_attributes`, references/linux/sound/usb/stream.c:595-610):
    // the first CS_ENDPOINT after the endpoint, else after the other
    // endpoint, else before the endpoints, at least 7 bytes. One that is
    // shorter, of another subtype, or missing means no rate control
    // (stream.c:638-642). A found record keeps the reserved-bit and
    // bLockDelayUnits checks capture applies (`uac1_capture_sampling_control`).
    let sampling_control = match uac1_capture_ep_general(output) {
        Some(d) if d.len() >= 7 && d[2] == 1 => {
            if d[3] & !0x83 != 0 || d[4] > 2 {
                return Err(invalid());
            }
            d[3] & 1 != 0
        }
        _ => false,
    };
    if let Some(feedback) = playback.feedback_endpoint.as_ref() {
        let feedbacks: Vec<_> = output
            .descriptors
            .iter()
            .enumerate()
            .filter(|(_, d)| d[1] == 5 && d.get(2) == Some(&feedback.address))
            .collect();
        if feedbacks.len() != 1 {
            return Err(invalid());
        }
        let (feedback_index, feedback_ep) = feedbacks[0];
        if feedback_ep.len() != 9
            || feedback_ep[2] & 0xf0 != 0x80
            || feedback_ep[2] & 15 == 0
            || !matches!(feedback_ep[3], 0x01 | 0x11)
            || feedback_ep[6] != feedback.interval
            || feedback_ep[7] != feedback.refresh
            || feedback_ep[8] != 0
            || feedback.transfer_type != TransferType::Isochronous
            || (ep[8] != feedback.address && !(ep[8] == 0 && feedback_ep[3] == 0x11))
            || iso_endpoint_geometry(output, feedback_index, speed)
                != Some((feedback.max_packet_bytes, feedback.service_interval_us))
        {
            return Err(invalid());
        }
    }
    Ok((owner.number, sampling_control, fixed_at_request))
}

/// Fresh descriptor proof only: this must never program either endpoint rate.
pub(super) fn uac1_duplex_owners(
    claimed: &ClaimedHandle,
    playback: &IsoStreamCandidate,
    capture: &CaptureEndpoint,
    playback_rate: u32,
) -> Result<u8, Error> {
    let map_error = |error: rusb::Error| {
        if error == rusb::Error::NoDevice {
            Error::DeviceLost
        } else {
            Error::Control(error.to_string())
        }
    };
    for interface in [
        playback.interface_number,
        capture.interface,
        capture.control,
    ] {
        claimed
            .ensure_interface_claimed(interface)
            .map_err(Error::Claim)?;
    }
    let config = claimed
        .handle
        .device()
        .active_config_descriptor()
        .map_err(map_error)?;
    if config.number() != capture.configuration
        || claimed.handle.active_configuration().map_err(map_error)? != capture.configuration
    {
        return Err(Error::InvalidState(
            "UAC1 duplex configuration changed".into(),
        ));
    }
    let raw = clock::read_active_configuration_bytes_checked(&claimed.handle, &config)?;
    let (owner, sampling_control, fixed_at_request) = reprove_uac1_duplex_owners(
        &raw,
        resolve_device_speed(&claimed.handle.device()),
        playback,
        capture,
        playback_rate,
    )?;
    let profile = clock::uac1_playback_rate_profile(claimed, playback, playback_rate)
        .map_err(Error::Control)?;
    if profile.sampling_control != Some(sampling_control)
        || profile.fixed_at_request != fixed_at_request
    {
        return Err(Error::InvalidState(
            "UAC1 duplex playback rate evidence changed".into(),
        ));
    }
    claimed
        .ensure_interface_claimed(owner)
        .map_err(Error::Claim)?;
    if claimed.handle.active_configuration().map_err(map_error)? != capture.configuration {
        return Err(Error::InvalidState(
            "UAC1 duplex configuration changed during reproof".into(),
        ));
    }
    Ok(owner)
}

/// Resolve active-configuration candidates while the caller owns USB claims.
pub(super) fn owned_capture_candidates(
    claimed: &ClaimedHandle,
    config: &ConfigDescriptor,
    rate: u32,
    planned_clock: bool,
) -> Result<Vec<CaptureEndpoint>, String> {
    let speed = resolve_device_speed(&claimed.handle.device());
    if let Some(profile) = vendor_pcm::discover(&claimed.handle, config, speed)? {
        return vendor_capture_candidates(config.number(), profile, rate);
    }
    class_capture_candidates(claimed, config, rate, planned_clock)
}

fn class_capture_candidates(
    claimed: &ClaimedHandle,
    config: &ConfigDescriptor,
    rate: u32,
    planned_clock: bool,
) -> Result<Vec<CaptureEndpoint>, String> {
    let raw = read_active_configuration_bytes(&claimed.handle, config)
        .ok_or("cannot read active capture configuration")?;
    let device = claimed.handle.device();
    let speed = resolve_device_speed(&device);
    let usb_id = device
        .device_descriptor()
        .ok()
        .map(|d| (d.vendor_id(), d.product_id()));
    let mut candidates = capture_candidates(&raw, config.number(), speed, rate, usb_id)?;
    retain_capture_alternate_rates(
        &mut candidates,
        &raw,
        usb_id,
        rate,
        settings().config.quirk_policy == crate::quirk::QuirkPolicy::SourceBacked,
        |candidate| {
            strict_implicit_clock(
                config,
                &claimed.handle,
                candidate.control,
                Some(candidate.terminal),
            )
            .and_then(|clock| {
                clock::get_wire_frequency_ranges(
                    &claimed.handle,
                    AudioControlClock {
                        interface_number: clock.control_interface,
                        clock_id: clock.source_id,
                    },
                    Some(&clock),
                )
                .ok()
            })
            .unwrap_or_default()
        },
    );
    if settings().disable_feedback() {
        candidates.retain(|candidate| candidate.standard_feedforward.is_none());
    }
    for (candidate, route) in
        adc3::adc3_capture_candidates(claimed, config, speed, rate, planned_clock)?
    {
        candidates.push(adc3_capture_endpoint(
            config.number(),
            rate,
            candidate,
            route,
        )?);
    }
    Ok(candidates)
}

/// Linux's per-alternate rate rules (CLK-4, `transport/rate_filters.rs`) on
/// the UAC2 capture alternates, as playback discovery applies them
/// (`scan::alternate_rate_ranges`). Linux runs them in its UAC2 RANGE parser
/// for every audioformat, capture included
/// (references/linux/sound/usb/format.c:421-480): a PreSonus Studio
/// 1810c/1824c/1824 alternate carries only its own rates (format.c:450-461,
/// `s1810c_valid_sample_rate` at 278-305) and a Focusrite alternate only the
/// pair its descriptors name (format.c:463-466, `focusrite_valid_sample_rate`
/// at 322-406). An alternate whose rule leaves out `rate` is not offered for
/// it. A clock that reports a continuous RANGE (RES = 1) builds no rate
/// table, so no rule applies to it (format.c:436-446); `clock_ranges` is read
/// only for an alternate a rule would drop. SourceBacked only, as on playback.
/// UAC1 alternates carry their own rate table and take no rule.
pub(super) fn retain_capture_alternate_rates(
    candidates: &mut Vec<CaptureEndpoint>,
    raw: &[u8],
    usb_id: Option<(u16, u16)>,
    rate: u32,
    source_backed: bool,
    mut clock_ranges: impl FnMut(&CaptureEndpoint) -> Vec<SamplingFrequencySubrange>,
) {
    if !source_backed {
        return;
    }
    let Ok(interfaces) = raw_interfaces(raw) else {
        return;
    };
    candidates.retain(|candidate| {
        if candidate.protocol != 0x20 {
            return true;
        }
        let Some(interface) = interfaces
            .iter()
            .find(|i| i.number == candidate.interface && i.alternate == candidate.alternate)
        else {
            return true;
        };
        // `iface->num_altsetting` and the alternate's class-specific
        // interface descriptors, as `scan` passes them.
        let alt_count = interfaces
            .iter()
            .filter(|i| i.number == candidate.interface)
            .count();
        let extra: Vec<u8> = interface
            .descriptors
            .iter()
            .filter(|d| d[1] == USB_DT_CS_INTERFACE)
            .flat_map(|d| d.iter().copied())
            .collect();
        let Some(rule) = super::rate_filters::AlternateRateRule::for_alternate(
            source_backed,
            usb_id,
            candidate.alternate,
            alt_count,
            &extra,
        ) else {
            return true;
        };
        if rule.allows(rate) || clock_ranges(candidate).iter().any(|range| range.res == 1) {
            return true;
        }
        log_info!(
            "[USB] Capture interface {} alternate {} rate rule {:?}: {} Hz not carried",
            candidate.interface,
            candidate.alternate,
            rule,
            rate
        );
        false
    });
}

/// A proven timing-only IN pipe must never fall through to class capture.
pub(super) fn require_vendor_capture_pcm(profile: &vendor_pcm::VendorPcm) -> Result<(), String> {
    if !profile.input_carries_pcm {
        return Err("capture is unsupported: vendor IN stream carries playback timing only".into());
    }
    Ok(())
}

fn vendor_capture_candidates(
    configuration: u8,
    profile: vendor_pcm::VendorPcm,
    rate: u32,
) -> Result<Vec<CaptureEndpoint>, String> {
    if require_vendor_capture_pcm(&profile).is_err() || !profile.supports_rate(rate) {
        return Ok(vec![]);
    }
    Ok(vec![vendor_capture_endpoint(configuration, profile, rate)?])
}

fn vendor_capture_endpoint(
    configuration: u8,
    profile: vendor_pcm::VendorPcm,
    rate: u32,
) -> Result<CaptureEndpoint, String> {
    require_vendor_capture_pcm(&profile)?;
    if !profile.supports_rate(rate) {
        return Err("unsupported vendor capture rate".into());
    }
    let format = CaptureFormat::pcm(
        rate,
        profile.input.subslot_bytes * 8,
        profile.input.subslot_bytes,
        ChannelMap::uac2(profile.input.channels, 0)
            .map_err(|e| format!("vendor channel map: {e:?}"))?,
    )
    .map_err(|e| format!("vendor capture format: {e:?}"))?;
    Ok(CaptureEndpoint {
        configuration,
        interface: profile.input_interface_number,
        alternate: profile.input_alt_setting,
        address: profile.input.address,
        service_us: profile.input.service_us,
        packet_bytes: profile.input.max_packet_bytes,
        format,
        protocol: 0xff,
        terminal: 0,
        control: profile.input_interface_number,
        control_descriptors: vec![],
        endpoint_descriptors: vec![],
        sampling_control: false,
        fixed_rate: !profile.rate_control,
        adc3_route: None,
        standard_feedforward: None,
        adaptive_untimed: false,
        vendor_pcm: Some(profile),
        pcm_big_endian: false,
    })
}

pub(super) fn verify_active_capture_alt(
    claimed: &ClaimedHandle,
    interface: u8,
    expected: u8,
) -> Result<(), Error> {
    claimed
        .ensure_interface_claimed(interface)
        .map_err(Error::Claim)?;
    let mut alternate = [0u8];
    let read = claimed
        .handle
        .read_control(
            0x81,
            0x0a,
            0,
            u16::from(interface),
            &mut alternate,
            Duration::from_millis(500),
        )
        .map_err(|e| {
            if e == rusb::Error::NoDevice {
                Error::DeviceLost
            } else {
                Error::Control(e.to_string())
            }
        })?;
    if read != 1 || alternate[0] != expected {
        return Err(Error::InvalidState(
            "streaming alternate did not verify".into(),
        ));
    }
    Ok(())
}

/// Preserve the vendor activation call sites while sharing standard GET_INTERFACE.
pub(super) fn verify_vendor_interface_alternate(
    claimed: &ClaimedHandle,
    interface: u8,
    expected: u8,
) -> Result<(), Error> {
    verify_active_capture_alt(claimed, interface, expected)
}

pub(super) fn verify_vendor_capture_alternate(
    claimed: &ClaimedHandle,
    candidate: &CaptureEndpoint,
    expected: u8,
) -> Result<(), Error> {
    verify_vendor_interface_alternate(claimed, candidate.interface, expected)
}

/// Rediscover the exact fixed duplex profile without sending class clock or power requests.
pub(super) fn verify_vendor_capture(
    claimed: &ClaimedHandle,
    candidate: &CaptureEndpoint,
) -> Result<(), Error> {
    let expected = candidate
        .vendor_pcm
        .as_ref()
        .ok_or_else(|| Error::InvalidState("missing vendor capture profile".into()))?;
    require_vendor_capture_pcm(expected).map_err(|reason| Error::Unsupported {
        reason,
        offered: vec![],
    })?;
    for interface in expected.claimed_interfaces() {
        claimed
            .ensure_interface_claimed(interface)
            .map_err(Error::Claim)?;
    }
    let config = claimed
        .handle
        .device()
        .active_config_descriptor()
        .map_err(|e| Error::Claim(e.to_string()))?;
    if config.number() != candidate.configuration {
        return Err(Error::InvalidState(
            "vendor capture configuration changed".into(),
        ));
    }
    let actual = vendor_pcm::discover(
        &claimed.handle,
        &config,
        resolve_device_speed(&claimed.handle.device()),
    )
    .map_err(Error::Control)?;
    let reproven = vendor_capture_endpoint(
        candidate.configuration,
        *expected,
        candidate.format.sample_rate(),
    )
    .map_err(Error::Control)?;
    if actual.as_ref() != Some(expected) || &reproven != candidate {
        return Err(Error::InvalidState(
            "vendor capture wire profile changed".into(),
        ));
    }
    Ok(())
}

fn adc3_capture_endpoint(
    configuration: u8,
    rate: u32,
    candidate: IsoStreamCandidate,
    route: adc3::Adc3Route,
) -> Result<CaptureEndpoint, String> {
    let format = CaptureFormat::pcm(
        rate,
        candidate.bit_resolution,
        candidate.subslot_size,
        adc3::capture_channel_map(&route)?,
    )
    .map_err(|e| format!("ADC3 capture format: {e:?}"))?;
    Ok(CaptureEndpoint {
        configuration,
        interface: candidate.interface_number,
        alternate: candidate.alt_setting,
        address: candidate.endpoint_address,
        service_us: candidate.service_interval_us,
        packet_bytes: candidate.max_packet_bytes,
        format,
        protocol: 0x30,
        terminal: candidate.terminal_link.unwrap_or(0),
        control: route.control,
        control_descriptors: vec![],
        endpoint_descriptors: vec![],
        sampling_control: false,
        fixed_rate: route.clock.is_none(),
        adc3_route: Some(route),
        standard_feedforward: None,
        adaptive_untimed: false,
        vendor_pcm: None,
        pcm_big_endian: false,
    })
}

/// The interfaces an explicit capture registration may claim in `raw`, and
/// whether `ids` holds a capture input: every claimable PCM IN interface
/// with its owning AudioControl interface.
fn capture_claim_allowance(
    raw: &[u8],
    interfaces: &[RawInterface<'_>],
    speed: Speed,
    ids: &HashSet<u8>,
) -> Result<(HashSet<u8>, bool), String> {
    let mut allowed = HashSet::new();
    let mut claimed_inputs = Vec::new();
    for interface in interfaces {
        if interface.class != USB_CLASS_AUDIO
            || interface.subclass != USB_SUBCLASS_AUDIOSTREAMING
            || !matches!(interface.protocol, 0 | 0x20 | 0x30)
        {
            continue;
        }
        let Some(control) = capture_control(raw, interfaces, interface) else {
            continue;
        };
        if claimable_capture_input(interface, speed) {
            allowed.insert(interface.number);
            allowed.insert(control.number);
            if ids.contains(&interface.number) {
                if !ids.contains(&control.number) {
                    return Err("capture's owning AudioControl interface is not claimed".into());
                }
                claimed_inputs.push(interface.number);
            }
        }
    }
    // The other interfaces of a claimed input's audio function (CAP2-1).
    allowed.extend(capture_function_interfaces(
        raw,
        interfaces,
        &claimed_inputs,
    ));
    Ok((allowed, !claimed_inputs.is_empty()))
}

/// Explicit capture registration has its own narrow claim policy. Playback's
/// optional-feedback claims remain unchanged. Exact vendor pairs can require OUT.
pub(super) fn validate_capture_registration(
    device: &UsbDevice,
    expected_configuration: Option<u8>,
) -> Result<(), String> {
    let claimed = wrap_android_usb_handle(device)?;
    let config = claimed
        .handle
        .device()
        .active_config_descriptor()
        .map_err(|e| e.to_string())?;
    if expected_configuration.is_some_and(|id| id != config.number()) {
        return Err("capture configuration changed since host claim handoff".into());
    }
    if let Some(profile) = vendor_pcm::discover(
        &claimed.handle,
        &config,
        resolve_device_speed(&claimed.handle.device()),
    )? {
        require_vendor_capture_pcm(&profile)?;
        let identity = claimed
            .handle
            .device()
            .device_descriptor()
            .map_err(|e| e.to_string())?;
        if identity.vendor_id() != device.vendor_id || identity.product_id() != device.product_id {
            return Err("capture host and actual USB identities differ".into());
        }
        if !profile.claims_match(&device.claimed_interfaces) {
            return Err(
                "vendor capture requires its exact proven streaming interface claim set".into(),
            );
        }
        return Ok(());
    }
    let raw = read_active_configuration_bytes(&claimed.handle, &config)
        .ok_or("cannot read active capture configuration")?;
    let interfaces = raw_interfaces(&raw)?;
    let speed = resolve_device_speed(&claimed.handle.device());
    let ids: HashSet<u8> = device.claimed_interfaces.iter().copied().collect();
    if ids.len() != device.claimed_interfaces.len() || ids.is_empty() {
        return Err("capture claims are empty or contain duplicates".into());
    }
    let (mut allowed, has_input) = capture_claim_allowance(&raw, &interfaces, speed, &ids)?;
    // Explicit host opt-in may add only this exact actual-device vendor interface.
    // It never substitutes for a PCM IN interface and its owning AudioControl.
    let identity = claimed
        .handle
        .device()
        .device_descriptor()
        .map_err(|e| e.to_string())?;
    if identity.vendor_id() != device.vendor_id || identity.product_id() != device.product_id {
        return Err("capture host and actual USB identities differ".into());
    }
    if let Some(interface) = super::routing_hw::scarlett_claim_interface(
        &config,
        identity.vendor_id(),
        identity.product_id(),
    ) {
        allowed.insert(interface);
    }
    if !has_input || !ids.is_subset(&allowed) {
        return Err("capture claims must contain only explicit IN interfaces, their owning AudioControl interfaces and the other interfaces of their audio function".into());
    }
    Ok(())
}

/// `(controls, inputs, function)`: see [`capture_function_preflight`].
type CaptureClaimSets = (Vec<u8>, Vec<u8>, Vec<u8>);

/// Standard descriptor requests only: resolve the explicit capture claim set
/// before Android detaches any interface. No stream or class write is started.
pub(crate) fn capture_claim_preflight(
    device: &UsbDevice,
) -> Result<(u8, Vec<u8>, Vec<u8>), String> {
    capture_function_preflight(device)
        .map(|(configuration, controls, inputs, _)| (configuration, controls, inputs))
}

/// [`capture_claim_preflight`] plus the other interfaces of each UAC2 or UAC3
/// audio function that owns a capture input: `(configuration, controls,
/// inputs, function)`.
pub(crate) fn capture_function_preflight(
    device: &UsbDevice,
) -> Result<crate::CaptureFunctionPreflight, String> {
    let claimed = wrap_android_usb_handle(device)?;
    let config = claimed
        .handle
        .device()
        .active_config_descriptor()
        .map_err(|e| e.to_string())?;
    if let Some(profile) = vendor_pcm::discover(
        &claimed.handle,
        &config,
        resolve_device_speed(&claimed.handle.device()),
    )? {
        require_vendor_capture_pcm(&profile)?;
        return Ok((
            config.number(),
            vec![],
            vec![profile.input_interface_number],
            vec![],
        ));
    }
    let raw = read_active_configuration_bytes(&claimed.handle, &config)
        .ok_or("cannot read active capture configuration")?;
    let (controls, inputs, function) =
        capture_claim_sets(&raw, resolve_device_speed(&claimed.handle.device()))?;
    Ok((config.number(), controls, inputs, function))
}

/// The explicit capture claim sets of an active configuration's raw bytes.
fn capture_claim_sets(raw: &[u8], speed: Speed) -> Result<CaptureClaimSets, String> {
    let interfaces = raw_interfaces(raw)?;
    let mut controls = Vec::new();
    let mut inputs = Vec::new();
    for interface in &interfaces {
        if interface.class != USB_CLASS_AUDIO
            || interface.subclass != USB_SUBCLASS_AUDIOSTREAMING
            || interface.alternate == 0
            || !matches!(interface.protocol, 0 | 0x20 | 0x30)
        {
            continue;
        }
        let Some(control) = capture_control(raw, &interfaces, interface) else {
            continue;
        };
        let probe_rate =
            if interface.protocol == 0 {
                let Some(format) = interface.descriptors.iter().find(|d| {
                    d.len() >= 11 && d[1] == USB_DT_CS_INTERFACE && d[2] == 2 && d[3] == 1
                }) else {
                    continue;
                };
                u32::from_le_bytes([format[8], format[9], format[10], 0])
            } else {
                48_000
            };
        if interface.protocol != 0x30
            && capture_format(interface, control, probe_rate, None).is_none()
        {
            continue;
        }
        if claimable_capture_input(interface, speed) {
            controls.push(control.number);
            inputs.push(interface.number);
        }
    }
    controls.sort_unstable();
    controls.dedup();
    inputs.sort_unstable();
    inputs.dedup();
    if inputs.is_empty() {
        return Err("active configuration has no supported PCM capture interface".into());
    }
    let function = capture_function_interfaces(raw, &interfaces, &inputs);
    Ok((controls, inputs, function))
}

/// The other interfaces of each UAC2 or UAC3 audio function (its IAD, which
/// UAC2 §4.6 and ADC3 require; `audio_functions`, `uac3_audio_functions`)
/// that owns one of `inputs` (CAP2-1). Linux probes both through the same
/// IAD walk (references/linux/sound/usb/card.c:397-441, `case UAC_VERSION_2:
/// case UAC_VERSION_3`). Only those snd-usb-audio binds to its card as
/// secondaries when it probes the AudioControl interface: AUDIO or vendor
/// class, AudioStreaming or MIDIStreaming subclass
/// (references/linux/sound/usb/card.c:287-322, `snd_usb_create_stream`). A
/// UAC2 capture clock change is made only when the session owns every
/// interface of the function (`clock::stop_complete_capture_clock_function`),
/// and an ADC3 selector transaction, or a current-route rate change on a
/// clock another streaming interface of the function shares (ruling 54), only
/// when it owns every interface of the IAD (`adc3::adc3_function_streams`,
/// `adc3::guard_adc3_capture_rate_change`), as Linux programs a capture-only
/// clock that no other open endpoint holds
/// (references/linux/sound/usb/endpoint.c:1335-1355, 1438-1460). On Android
/// the AudioControl claim already tore the whole card down, these interfaces
/// included (card.c:1112-1119), so claiming them takes nothing more from
/// Android; the host claims them as optional.
fn capture_function_interfaces(
    raw: &[u8],
    interfaces: &[RawInterface<'_>],
    inputs: &[u8],
) -> Vec<u8> {
    let mut functions = audio_functions(raw);
    functions.extend(uac3_audio_functions(raw, interfaces));
    let mut members: Vec<u8> = interfaces
        .iter()
        .filter(|interface| {
            matches!(interface.class, USB_CLASS_AUDIO | 0xff)
                && matches!(interface.subclass, USB_SUBCLASS_AUDIOSTREAMING | 3)
                && !inputs.contains(&interface.number)
                && functions.iter().any(|(_, ids)| {
                    ids.contains(&interface.number) && inputs.iter().any(|id| ids.contains(id))
                })
        })
        .map(|interface| interface.number)
        .collect();
    members.sort_unstable();
    members.dedup();
    members
}

/// UAC3 audio functions as `(AudioControl interface, member interfaces)`:
/// each IAD that is an ADC3 function (class AUDIO, protocol 0x30, the full
/// or a BADD profile, `uac3::function_profile`) whose first interface is a
/// UAC3 AudioControl interface (alternate 0, protocol 0x30). That is the
/// ownership `capture_control` and `adc3::owning_function` use. Linux takes
/// the AudioControl interface's own IAD for UAC3 as for UAC2 (card.c:397-400);
/// its next-interface fallback is UAC2-only (`bFunctionProtocol ==
/// UAC_VERSION_2`, card.c:402-415), so a UAC3 control interface outside its
/// IAD has no function here.
fn uac3_audio_functions(raw: &[u8], interfaces: &[RawInterface<'_>]) -> Vec<(u8, Vec<u8>)> {
    let Ok(iads) = adc3::functions(raw) else {
        return Vec::new();
    };
    iads.iter()
        .filter(|iad| crate::descriptors::uac3::function_profile(iad, 0x30).is_ok())
        .filter(|iad| {
            interfaces.iter().any(|interface| {
                interface.number == iad.b_first_interface
                    && interface.alternate == 0
                    && interface.class == USB_CLASS_AUDIO
                    && interface.subclass == USB_SUBCLASS_AUDIOCONTROL
                    && interface.protocol == 0x30
            })
        })
        .map(|iad| {
            let first = iad.b_first_interface;
            let ids = (u16::from(first)..u16::from(first) + u16::from(iad.b_interface_count))
                .filter_map(|id| u8::try_from(id).ok())
                .collect();
            (first, ids)
        })
        .collect()
}

struct CaptureUsbOwner {
    claimed: Option<ClaimedHandle>,
    keep_locked: bool,
    clock_route: Option<clock::CaptureClockRoute>,
}
impl CaptureUsbOwner {
    fn claimed(&self) -> &ClaimedHandle {
        self.claimed.as_ref().expect("live capture owner")
    }
}
impl Drop for CaptureUsbOwner {
    fn drop(&mut self) {
        if let Some(claimed) = self.claimed.take() {
            // The worker's transfer pools have retired before this owner drops.
            // Hand the local clock back at alt zero, before cleanup releases any
            // ADC3 power leases or returns the handle to the idle lock.
            let mut keep_locked = self.keep_locked;
            if let Some(route) = self.clock_route.take() {
                let active = claimed.active_interfaces.lock().clone();
                let idle = active
                    .into_iter()
                    .try_for_each(|interface| claimed.set_alternate_setting(interface, 0));
                let restored =
                    idle.and_then(|()| clock::restore_capture_clock_route(&claimed, &route));
                if let Err(error) = restored {
                    keep_locked = false;
                    claimed.adc3_power.disarm();
                    set_last_error(Some(format!("capture clock hand-back failed: {error}")));
                    log_warn!("[USB] Capture clock hand-back failed: {error}");
                }
            }
            cleanup_claimed_handle(claimed, None, keep_locked);
        }
    }
}

/// Build only from the active, strictly resolved capture route after activation.
pub(super) fn status_target(
    claimed: &ClaimedHandle,
    endpoint: &CaptureEndpoint,
    rate_verified: bool,
) -> Result<Option<audio_status::StreamStatusTarget>, Error> {
    if endpoint.vendor_pcm.is_some() {
        return Ok(None);
    }
    if endpoint.protocol == 0 {
        // Standard capture admission already proved this collection and
        // terminal. Only controllable endpoints required an exact positive
        // activation readback; fixed and host-paced rates are not CUR proof,
        // and a rate-unverified endpoint has no read-back to watch (as
        // playback tags only an exact activation read-back).
        if !claimed.claimed_interfaces.contains(&endpoint.control) {
            return Ok(None);
        }
        let rate = endpoint.format.sample_rate();
        return Ok(Some(audio_status::StreamStatusTarget::uac1(
            endpoint.control,
            endpoint.interface,
            endpoint.alternate,
            endpoint.address,
            (endpoint.sampling_control && rate_verified && rate > 0).then_some(rate),
            Some(endpoint.terminal),
        )));
    }
    if !matches!(endpoint.protocol, 0x20 | 0x30) {
        return Ok(None);
    }
    // A rate-unverified clock (a SWAP_RATES device, whose raw read-back is
    // no proof, references/linux/sound/usb/clock.c:672-677) gets no CUR
    // expectation to watch, as playback watches only a verified clock.
    let proven = if !rate_verified {
        None
    } else if let Some(route) = endpoint.adc3_route.as_ref() {
        let Some(choice) = route.choice.as_ref() else {
            return Ok(None);
        }; // BADD
        route
            .source_rate(endpoint.format.sample_rate())
            .ok()
            .map(|rate| (choice.clone(), rate))
    } else {
        claimed
            .handle
            .device()
            .active_config_descriptor()
            .ok()
            .and_then(|config| {
                let choice = strict_implicit_clock(
                    &config,
                    &claimed.handle,
                    endpoint.control,
                    Some(endpoint.terminal),
                )?;
                let rate = uac2_clock_ratio(Some(&choice))
                    .ok()?
                    .source_rate(endpoint.format.sample_rate())?;
                Some((choice, rate))
            })
    };
    // Optional monitoring never turns an inconclusive extra snapshot into a
    // new startup gate. The completed configuration owns initial verification.
    let mut target = audio_status::StreamStatusTarget::new(
        endpoint.protocol,
        endpoint.control,
        endpoint.interface,
        endpoint.alternate,
        proven.as_ref().map(|(choice, rate)| (choice, *rate)),
    );
    if let Some(route) = endpoint.adc3_route.as_ref() {
        for (interface, expected_mask) in route.active_format_expectations() {
            target.add_adc3_active_format(interface, expected_mask);
        }
    }
    target.add_data_endpoint(endpoint.interface, endpoint.alternate, endpoint.address);
    Ok(Some(target))
}

/// How a capture alternate came up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CaptureActivation {
    /// The alternate was cleanly unavailable; nothing else was tried.
    Unavailable,
    /// Active. `rate_verified` is false in the rate-unverified tier, and for
    /// a vendor rate request that has no standard read-back.
    Active { rate_verified: bool },
}

/// `expected_source` is the clock its owner (a capture route transaction,
/// or playback for a shared root) proved, with the source rate it then
/// read; `owner_programmed` is whether that owner sent the source an
/// acknowledged SET, which the UAC2 rate gate counts as attempted (CAP2-2).
pub(super) fn configure_capture_endpoint_guarded(
    claimed: &ClaimedHandle,
    candidate: &CaptureEndpoint,
    expected_source: Option<(&ClockChoice, u32)>,
    owner_programmed: bool,
) -> Result<CaptureActivation, Error> {
    // Every caller checks earlier; kept here so no path reaches the clock
    // writes below on a SWAP_RATES device without it.
    swap_rates_capture_preflight(candidate)?;
    verify_standard_capture(claimed, candidate)?;
    if let Some(profile) = candidate.vendor_pcm.as_ref() {
        verify_vendor_capture(claimed, candidate)?;
        for interface in profile.claimed_interfaces() {
            claimed
                .ensure_interface_claimed(interface)
                .map_err(Error::Claim)?;
        }
        // The card interface carries no stream; only the PCM interfaces move.
        for interface in profile.stream_interfaces() {
            claimed
                .set_alternate_setting(interface, 0)
                .map_err(Error::Claim)?;
            verify_vendor_interface_alternate(claimed, interface, 0)?;
        }
        if profile.requires_output_for_capture {
            claimed
                .set_alternate_setting(profile.interface_number, profile.alt_setting)
                .map_err(Error::Claim)?;
            verify_vendor_interface_alternate(
                claimed,
                profile.interface_number,
                profile.alt_setting,
            )?;
        }
        claimed
            .set_alternate_setting(candidate.interface, candidate.alternate)
            .map_err(Error::Claim)?;
        verify_vendor_capture(claimed, candidate)?;
        verify_vendor_capture_alternate(claimed, candidate, candidate.alternate)?;
        if profile.requires_output_for_capture {
            verify_vendor_interface_alternate(
                claimed,
                profile.interface_number,
                profile.alt_setting,
            )?;
        }
        if profile.rate_control {
            vendor_pcm::program_rate(claimed, profile, candidate.format.sample_rate())?;
        }
        // A vendor rate request has no standard read-back.
        return Ok(CaptureActivation::Active {
            rate_verified: false,
        });
    }
    if candidate.protocol == 0 && !candidate.sampling_control && !candidate.fixed_rate {
        // Prove the explicit bit-clear descriptor before any alternate writes.
        // Topology discovery alone cannot distinguish missing control evidence.
        uac1_capture_sampling_control(candidate)?;
    }
    claimed
        .ensure_interface_claimed(candidate.control)
        .map_err(Error::Claim)?;
    claimed
        .set_alternate_setting(candidate.interface, 0)
        .map_err(Error::Claim)?;
    let rate = candidate.format.sample_rate();
    // Fixed, host-proven (published only after the live rate proof) and
    // read-back rates are verified; only the UAC1 unverified tier is not.
    let mut rate_verified = true;
    if candidate.protocol == 0 {
        claimed
            .set_alternate_setting(candidate.interface, candidate.alternate)
            .map_err(Error::Claim)?;
        if candidate.sampling_control {
            let set = set_uac1_sampling_frequency(
                &claimed.handle,
                candidate.interface,
                candidate.address,
                rate,
            )
            .or_control();
            if let Err(Error::DeviceLost) = set {
                return Err(Error::DeviceLost);
            }
            // A read-only endpoint may stall SET_CUR. Its active rate still
            // needs an exact positive readback before capture can proceed.
            let reported = match get_uac1_sampling_frequency(
                &claimed.handle,
                candidate.interface,
                candidate.address,
            )
            .or_control()
            {
                Ok(reported) => Some(reported),
                Err(Error::DeviceLost) => return Err(Error::DeviceLost),
                Err(_) => None,
            };
            rate_verified = uac1_capture_rate_admission(set.is_ok(), reported, rate)?;
            if !rate_verified {
                log_warn!(
                    "[USB] UAC1 capture endpoint 0x{:02x} rate {} Hz not read back (reported={:?}, SET succeeded={}): admitted in the unverified tier",
                    candidate.address,
                    rate,
                    reported,
                    set.is_ok(),
                );
            }
        } else if !candidate.fixed_rate && !candidate.requires_host_rate_proof() {
            return Err(Error::ClockUnverified {
                requested_hz: rate,
                reported_hz: None,
            });
        }
    } else if let Some(route) = &candidate.adc3_route {
        let config = claimed
            .handle
            .device()
            .active_config_descriptor()
            .map_err(|e| Error::Claim(e.to_string()))?;
        let actual = adc3::adc3_capture_route_for_endpoint(
            claimed,
            &config,
            candidate.interface,
            candidate.alternate,
            route,
        )
        .map_err(Error::Control)?;
        if &actual != route {
            return Err(Error::InvalidState(
                "ADC3 capture route changed; negotiate again".into(),
            ));
        }
        if let Some((expected, expected_raw_rate)) = expected_source {
            if actual.choice.as_ref() != Some(expected)
                || route.source_rate(rate).map_err(Error::Control)? != expected_raw_rate
            {
                return Err(Error::InvalidState(
                    "ADC3 capture clock differs from the proven playback source".into(),
                ));
            }
        }
        // UAC3 capture takes the gate UAC2 capture takes (CAP2-2): Linux runs
        // UAC3 through UAC2's set_sample_rate_v2v3
        // (references/linux/sound/usb/clock.c:709-718), so the read-back and
        // a Clock Validity FALSE reading, before and after the switch, admit
        // rate-unverified under the host's opt-outs, with the owner's
        // acknowledged SET as the attempt.
        let mut programmed = owner_programmed;
        let verified_before = if expected_source.is_some() {
            // A shared playback source is already programmed and active.
            // Verify it read-only before IN activation instead of programming
            // its rate.
            adc3::adc3_capture_clock(&claimed.handle, &actual, rate, false, programmed)?.verified
        } else {
            let admission =
                adc3::adc3_capture_clock(&claimed.handle, route, rate, true, programmed)?;
            programmed |= admission.reading.programmed;
            admission.verified
        };
        // Full ADC3 owns an explicit clock choice; BADD retains its existing
        // activation/error contract and must not authorize a retry.
        if route.choice.is_some() {
            if !claimed
                .try_set_alternate_setting(candidate.interface, candidate.alternate)
                .map_err(|error| {
                    if crate::error::is_device_gone(&error) {
                        Error::DeviceLost
                    } else {
                        Error::Claim(error)
                    }
                })?
            {
                return Ok(CaptureActivation::Unavailable);
            }
        } else {
            claimed
                .set_alternate_setting(candidate.interface, candidate.alternate)
                .map_err(Error::Claim)?;
        }
        let actual = adc3::adc3_capture_route_for_endpoint(
            claimed,
            &config,
            candidate.interface,
            candidate.alternate,
            route,
        )
        .map_err(Error::Control)?;
        if &actual != route {
            return Err(Error::InvalidState(
                "ADC3 capture route changed during activation".into(),
            ));
        }
        adc3::verify_adc3_active_formats(&claimed.handle, &actual).or_control()?;
        let verified_after =
            adc3::adc3_capture_clock(&claimed.handle, &actual, rate, false, programmed)?.verified;
        rate_verified = verified_before && verified_after;
    } else {
        let config = claimed
            .handle
            .device()
            .active_config_descriptor()
            .map_err(|e| Error::Claim(e.to_string()))?;
        let choice = strict_implicit_clock(
            &config,
            &claimed.handle,
            candidate.control,
            Some(candidate.terminal),
        )
        .ok_or_else(|| Error::Unsupported {
            reason: "capture clock topology cannot prove the terminal's current source".into(),
            offered: vec![],
        })?;
        let source = uac2_clock_source_descriptor(&candidate.control_descriptors, choice.source_id)
            .ok_or_else(|| Error::Control("capture Clock Source descriptor is missing".into()))?;
        if source[5] & 1 == 0 {
            return Err(Error::ClockUnverified {
                requested_hz: rate,
                reported_hz: None,
            });
        }
        let ratio = uac2_clock_ratio(Some(&choice)).map_err(Error::Control)?;
        let source_rate = ratio.source_rate(rate).ok_or_else(|| Error::Unsupported {
            reason: "capture wire rate has no exact representable root source rate".into(),
            offered: vec![],
        })?;
        let clock = AudioControlClock {
            interface_number: candidate.control,
            clock_id: choice.source_id,
        };
        verify_uac2_clock_factors(&claimed.handle, &choice).map_err(Error::Control)?;
        if clock::swap_base_rates() {
            // SWAP_RATES: the clock's owner (the capture route transaction, or
            // the duplex attachment, or playback for a shared root) has sent
            // the source its one swapped SET; nothing here writes the rate or
            // compares a raw read-back with it (clock.c:612-613, 672-677).
            if expected_source.map(|(expected, _)| expected) != Some(&choice) {
                return Err(Error::InvalidState(
                    "SWAP_RATES capture clock is not the source its owner programmed".into(),
                ));
            }
            let multiplied = clock::has_multiplier(Some(&choice));
            let activation = activate_swap_capture(
                &mut UsbSwapCaptureActivation {
                    claimed,
                    config: &config,
                    candidate,
                    choice: &choice,
                    source,
                },
                rate,
                multiplied,
            )?;
            if matches!(activation, CaptureActivation::Active { .. }) {
                verify_standard_capture(claimed, candidate)?;
            }
            return Ok(activation);
        }
        // CAP2-2: a failed or zero GET_CUR is no evidence (Linux only warns,
        // references/linux/sound/usb/clock.c:542-546); the rate gate below
        // decides what an unusable read-back admits, as on playback.
        let usable = |read: Option<u32>| read.filter(|rate| *rate > 0);
        let multiplied = clock::has_multiplier(Some(&choice));
        let pass_through = clock::has_pass_through_multiplier(Some(&choice));
        let original_source = usable(
            get_sampling_frequency(&claimed.handle, candidate.control, choice.source_id).ok(),
        );
        if expected_source.is_some_and(|(expected, original)| {
            expected != &choice || original_source.is_some_and(|current| current != original)
        }) {
            return Err(Error::InvalidState(
                "capture clock changed since its rollback snapshot".into(),
            ));
        }
        let reported = usable(get_wire_frequency(&claimed.handle, clock, Some(&choice)).ok());
        // A caller that already proved the target source rate expects a
        // read-only verification during activation.
        let proven = expected_source.is_some_and(|(_, proven)| proven == source_rate);
        // An unusable read-back of a source its owner already proved, or of a
        // read-only source, is not programmed again: the gate decides on it
        // with the owner's SET (`owner_programmed`) as the attempt.
        let gate_only = reported.is_none() && (proven || source[5] & 3 != 3);
        let mut attempted = owner_programmed;
        // Raw equality decides whether to SET, as Linux does
        // (references/linux/sound/usb/clock.c:654-660). Never reached on a
        // SWAP_RATES device, where raw equality means the clock runs at the
        // partner rate, so the SET is never skipped there
        // (`clock::program_swap_source`, a deliberate deviation).
        if reported != Some(rate) && !gate_only {
            // A positive mismatch on a proven or read-only source refuses.
            if proven || source[5] & 3 != 3 {
                return Err(Error::ClockUnverified {
                    requested_hz: rate,
                    reported_hz: reported,
                });
            }
            let ranges = clock::get_uac2_sampling_frequency_ranges(
                &claimed.handle,
                candidate.control,
                choice.source_id,
            )
            .map_err(Error::Control)?;
            if !sampling_frequency_ranges_support_rate(&ranges, source_rate) {
                return Err(Error::Unsupported {
                    reason: "capture source does not support the exact requested rate".into(),
                    offered: vec![],
                });
            }
            // A multiplier-backed source belongs to the complete function;
            // never change it while an unowned sibling can consume that root.
            if choice.path.iter().any(|hop| {
                matches!(
                    hop.kind,
                    crate::clock_resolution::ClockHopKind::RateMultiplier { .. }
                        | crate::clock_resolution::ClockHopKind::PassThroughMultiplier
                )
            }) && !clock::stop_complete_capture_clock_function(claimed, candidate.interface)
                .map_err(Error::Control)?
            {
                return Err(Error::Control(
                    "capture multiplier programming requires complete idle function ownership"
                        .into(),
                ));
            }
            verify_uac2_clock_factors(&claimed.handle, &choice).map_err(Error::Control)?;
            if strict_implicit_clock(
                &config,
                &claimed.handle,
                candidate.control,
                Some(candidate.terminal),
            )
            .as_ref()
                != Some(&choice)
            {
                return Err(Error::InvalidState(
                    "capture clock route changed before source programming".into(),
                ));
            }
            if usable(
                get_sampling_frequency(&claimed.handle, candidate.control, choice.source_id).ok(),
            ) != original_source
            {
                return Err(Error::InvalidState(
                    "capture source changed before programming".into(),
                ));
            }
            set_sampling_frequency(
                &claimed.handle,
                candidate.control,
                choice.source_id,
                source_rate,
            )
            .map_err(Error::Control)?;
            attempted = true;
        }
        verify_uac2_clock_factors(&claimed.handle, &choice).map_err(Error::Control)?;
        let reported = usable(get_wire_frequency(&claimed.handle, clock, Some(&choice)).ok());
        // Clock Validity before the switch, with ALSA's single-rate
        // exception as on playback (CLK2-1, clock.c:197-207, 692-694). A
        // failed read refuses (clock.c:279-287); a FALSE reading goes to the
        // gate with the read-back, as on playback (ruling 7).
        let valid = capture_validity_evidence(claimed, candidate, &choice, source, rate, reported)?;
        let verified_before = v2v3_capture_rate_admission(
            rate,
            reported,
            attempted,
            !valid,
            multiplied,
            pass_through,
        )?;
        if !claimed
            .try_set_alternate_setting(candidate.interface, candidate.alternate)
            .map_err(|error| {
                if crate::error::is_device_gone(&error) {
                    Error::DeviceLost
                } else {
                    Error::Claim(error)
                }
            })?
        {
            return Ok(CaptureActivation::Unavailable);
        }
        // Re-read route after activation; no fallback clock can authorize IN.
        if strict_implicit_clock(
            &config,
            &claimed.handle,
            candidate.control,
            Some(candidate.terminal),
        )
        .as_ref()
            != Some(&choice)
        {
            return Err(Error::InvalidState(
                "capture clock route changed during activation".into(),
            ));
        }
        // Activation can change clock controls without changing a selector.
        // Prove both the exact factor snapshot and terminal wire cadence again.
        verify_uac2_clock_factors(&claimed.handle, &choice).map_err(Error::Control)?;
        let reported = usable(get_wire_frequency(&claimed.handle, clock, Some(&choice)).ok());
        // The same rules after the switch (CLK2-1, CAP2-2).
        let valid = capture_validity_evidence(claimed, candidate, &choice, source, rate, reported)?;
        let verified_after = v2v3_capture_rate_admission(
            rate,
            reported,
            attempted,
            !valid,
            multiplied,
            pass_through,
        )?;
        rate_verified = verified_before && verified_after;
        if !rate_verified {
            log_warn!(
                "[USB] UAC2 capture clock {} at {} Hz: read-back {:?}, Clock Validity {}; admitted rate-unverified by the host's opt-outs",
                choice.source_id,
                rate,
                reported,
                if valid { "valid" } else { "FALSE" }
            );
        }
    }
    verify_standard_capture(claimed, candidate)?;
    Ok(CaptureActivation::Active { rate_verified })
}

/// The SWAP_RATES check capture and duplex input run before any clock or
/// alternate write (`open_capture`, `duplex::prepare_endpoint` and the
/// activation itself). On such a device (NUX NAI-24 3703:2000, applied only
/// under `QuirkPolicy::SourceBacked`) Linux sends the partner rate in the
/// SAM_FREQ SET_CUR (references/linux/sound/usb/clock.c:612-613) and only
/// logs a raw GET_CUR mismatch (clock.c:672-677). A UAC2 capture takes the
/// same honest path as playback: one swapped SET by the clock's owner (the
/// capture route transaction, or the duplex attachment), no read-back proof,
/// the rate-unverified tier (`swap_capture_gate`), and the original restored
/// raw on close. What refuses either way still refuses here, before any
/// write: `Quirk::RequireVerifiedRate`. UAC3 capture is still refused: the
/// ADC3 clock writer (`adc3::configure_adc3`) does not swap and proves the
/// rate by raw read-back, which is not honest on such a device. UAC1
/// endpoints (no clock entity, no swap in clock.c set_sample_rate_v1) and
/// vendor PCM are unaffected.
pub(super) fn swap_rates_capture_preflight(endpoint: &CaptureEndpoint) -> Result<(), Error> {
    if endpoint.protocol == 0 || endpoint.vendor_pcm.is_some() || !clock::swap_base_rates() {
        return Ok(());
    }
    if endpoint.protocol != 0x20 {
        return Err(Error::Unsupported {
            reason: "SWAP_RATES device: the UAC3 capture clock path cannot program the partner rate and proves the rate by read-back, so UAC3 capture and duplex input are refused".into(),
            offered: vec![],
        });
    }
    swap_capture_gate(endpoint.format.sample_rate(), false)
}

/// [`SwapCaptureActivation`] over the device handle.
struct UsbSwapCaptureActivation<'a> {
    claimed: &'a ClaimedHandle,
    config: &'a ConfigDescriptor,
    candidate: &'a CaptureEndpoint,
    choice: &'a ClockChoice,
    /// The Clock Source descriptor (UAC2 §4.7.2.1, Table 4-6).
    source: &'a [u8],
}

impl SwapCaptureActivation for UsbSwapCaptureActivation<'_> {
    /// Read only where the source advertises Clock Validity (bmControls
    /// D2). A FALSE reading takes ALSA's single-rate exception, as on
    /// playback (CLK2-1, clock.c:197-207).
    fn validity(&mut self) -> Option<Result<bool, String>> {
        (self.source[5] & 0x04 != 0).then(|| {
            capture_source_validity(self.claimed, self.candidate, self.choice, self.source)
        })
    }
    fn read_raw(&mut self) -> Result<u32, String> {
        get_sampling_frequency(
            &self.claimed.handle,
            self.candidate.control,
            self.choice.source_id,
        )
    }
    fn activate(&mut self) -> Result<bool, Error> {
        self.claimed
            .try_set_alternate_setting(self.candidate.interface, self.candidate.alternate)
            .map_err(|error| {
                if crate::error::is_device_gone(&error) {
                    Error::DeviceLost
                } else {
                    Error::Claim(error)
                }
            })
    }
    fn route_unchanged(&mut self) -> bool {
        strict_implicit_clock(
            self.config,
            &self.claimed.handle,
            self.candidate.control,
            Some(self.candidate.terminal),
        )
        .as_ref()
            == Some(self.choice)
            && verify_uac2_clock_factors(&self.claimed.handle, self.choice).is_ok()
    }
}

/// Clock Validity of a UAC2 capture alternate's source during activation
/// (`clock::capture_clock_validity`, CLK2-1): `source` is its Clock Source
/// descriptor, whose bmAttributes (byte 4) and bmControls (byte 5) the rule
/// reads; RANGE is read only after a FALSE reading.
fn capture_source_validity(
    claimed: &ClaimedHandle,
    candidate: &CaptureEndpoint,
    choice: &ClockChoice,
    source: &[u8],
) -> Result<bool, String> {
    clock::capture_clock_validity(
        clock::Uac2ClockSource {
            attributes: source[4],
            controls: u32::from(source[5]),
        },
        Some(choice),
        || {
            clock::get_uac2_sampling_frequency_ranges(
                &claimed.handle,
                candidate.control,
                choice.source_id,
            )
        },
        || get_clock_validity(&claimed.handle, candidate.control, choice.source_id),
    )
}

/// Whether a UAC2 capture alternate's source reads valid during activation:
/// `true` where it has no Clock Validity control (bmControls D2) or reads
/// TRUE (or ALSA's single-rate exception holds), `false` for a FALSE
/// reading, which the caller takes to the rate gate (CAP2-2). A failed read
/// refuses, as Linux does (clock.c:279-287, 692-694).
fn capture_validity_evidence(
    claimed: &ClaimedHandle,
    candidate: &CaptureEndpoint,
    choice: &ClockChoice,
    source: &[u8],
    rate: u32,
    reported: Option<u32>,
) -> Result<bool, Error> {
    if source[5] & 0x04 == 0 {
        return Ok(true);
    }
    capture_source_validity(claimed, candidate, choice, source).map_err(|_| {
        Error::ClockUnverified {
            requested_hz: rate,
            reported_hz: reported,
        }
    })
}

/// The UAC2 Clock Source descriptor (CLOCK_SOURCE, subtype 0x0A, UAC2
/// §4.7.2.1) for `source_id` among an AudioControl interface's class-specific
/// descriptors. Its bmControls (byte 5) D1..0 is the SAM_FREQ control:
/// 0b01 read-only, 0b11 host-programmable.
pub(super) fn uac2_clock_source_descriptor(
    control_descriptors: &[u8],
    source_id: u8,
) -> Option<&[u8]> {
    DescriptorIter::new(control_descriptors)
        .find(|d| d.len() == 8 && d[1] == USB_DT_CS_INTERFACE && d[2] == 0x0a && d[3] == source_id)
}

/// A SWAP_RATES capture rate through the playback open's admission gate
/// (`stream_open::rate_gate`): an acknowledged SET with no usable read-back,
/// as on playback. Admitted in the unverified tier (`rate_verified` false),
/// also with `require_verified_rate` on (ruling 9, the opt-in row); refused
/// under `Quirk::RequireVerifiedRate` and for a multiplied clock.
pub(super) fn swap_capture_gate(requested: u32, multiplied: bool) -> Result<(), Error> {
    match stream_open::rate_gate(
        &stream_open::ClockEvidence {
            is_uac1: false,
            clock_present: true,
            attempted: true,
            succeeded: true,
            verified: false,
            reported: None,
            requested,
            post_alt_mismatch: false,
            multiplied,
            pass_through: false,
            dsd: false,
        },
        false,
    ) {
        stream_open::ClockGate::Unverified => Ok(()),
        stream_open::ClockGate::Verified | stream_open::ClockGate::Refused => {
            Err(Error::ClockUnverified {
                requested_hz: requested,
                reported_hz: None,
            })
        }
    }
}

/// The steps a UAC2 capture alternate's activation takes on a SWAP_RATES
/// device, after its clock owner sent the source its one swapped SET.
pub(super) trait SwapCaptureActivation {
    /// Clock Validity GET_CUR, or None where the source has no validity control.
    fn validity(&mut self) -> Option<Result<bool, String>>;
    /// SAM_FREQ GET_CUR, raw: logged, never compared.
    fn read_raw(&mut self) -> Result<u32, String>;
    /// SET_INTERFACE to the capture alternate; `Ok(false)` when the
    /// alternate is cleanly unavailable.
    fn activate(&mut self) -> Result<bool, Error>;
    /// Whether the terminal still resolves to the programmed clock path.
    fn route_unchanged(&mut self) -> bool;
}

/// A UAC2 capture alternate's activation on a SWAP_RATES device, after the
/// clock's owner sent the source its one swapped SET (`clock::program_swap_source`).
/// Clock Validity FALSE refuses before and after the alternate switch, as
/// Linux returns -ENXIO for an invalid clock after programming
/// (references/linux/sound/usb/clock.c:692-694), except where ALSA's
/// single-rate exception holds (`clock::capture_clock_validity`, CLK2-1); the raw GET_CUR is logged
/// and never compared (clock.c:672-677). The stream is rate-unverified
/// through the playback gate (`swap_capture_gate`), which refuses a
/// multiplied clock and `Quirk::RequireVerifiedRate` before any switch.
pub(super) fn activate_swap_capture(
    io: &mut impl SwapCaptureActivation,
    rate: u32,
    multiplied: bool,
) -> Result<CaptureActivation, Error> {
    swap_capture_gate(rate, multiplied)?;
    let invalid = || Error::ClockUnverified {
        requested_hz: rate,
        reported_hz: None,
    };
    if !matches!(io.validity(), None | Some(Ok(true))) {
        return Err(invalid());
    }
    let raw = io.read_raw();
    log_info!(
        "[USB] SWAP_RATES: capture clock raw read-back {raw:?} for {rate} Hz is not rate proof; capture is rate-unverified"
    );
    if !io.activate()? {
        return Ok(CaptureActivation::Unavailable);
    }
    if !io.route_unchanged() {
        return Err(Error::InvalidState(
            "capture clock route changed during activation".into(),
        ));
    }
    if !matches!(io.validity(), None | Some(Ok(true))) {
        return Err(invalid());
    }
    Ok(CaptureActivation::Active {
        rate_verified: false,
    })
}

/// A UAC1 endpoint's rate evidence through the playback open's admission
/// gate (`stream_open::rate_gate`), so capture and duplex admit exactly what
/// playback admits. UAC1 has no clock entity: the endpoint is the clock.
pub(super) fn uac1_endpoint_rate_gate(
    attempted: bool,
    succeeded: bool,
    reported: Option<u32>,
    requested: u32,
    verified: bool,
) -> stream_open::ClockGate {
    stream_open::rate_gate(
        &stream_open::ClockEvidence {
            is_uac1: true,
            clock_present: false,
            attempted,
            succeeded,
            verified,
            reported,
            requested,
            post_alt_mismatch: false,
            multiplied: false,
            pass_through: false,
            dsd: false,
        },
        false,
    )
}

/// Admission of a UAC1 capture endpoint's rate after its SET_CUR and one
/// GET_CUR (`reported` is `None` when the read failed or was skipped).
/// `Ok(true)` is a verified rate, `Ok(false)` the rate-unverified tier.
///
/// Linux treats the endpoint GET_CUR as advisory: it skips it for
/// GET_SAMPLE_RATE devices, and a failed read, a zero reply or a different
/// rate never stop the stream (references/linux/sound/usb/clock.c:495-525,
/// set_sample_rate_v1); a failed SET does (clock.c:485-493). UAC1
/// §5.2.3.2.3.1 lets the Sampling Frequency Control support CUR, not
/// requires it (references/usb-if/text/uac1_audio10.txt:5041-5045). Capture
/// follows the playback tier rather than Linux in full: an acknowledged SET
/// with an unusable read-back opens rate-unverified where
/// `Settings::allow_unusable_clock_readback` admits it (GET_SAMPLE_RATE rows
/// by default, the host's opt-outs otherwise); a failed SET without an exact
/// read-back and a different positive rate refuse.
pub(super) fn uac1_capture_rate_admission(
    set_succeeded: bool,
    reported: Option<u32>,
    rate: u32,
) -> Result<bool, Error> {
    let verified = rate > 0 && reported == Some(rate);
    match uac1_endpoint_rate_gate(true, set_succeeded, reported, rate, verified) {
        stream_open::ClockGate::Verified => Ok(true),
        stream_open::ClockGate::Unverified => Ok(false),
        stream_open::ClockGate::Refused => Err(Error::ClockUnverified {
            requested_hz: rate,
            reported_hz: reported.filter(|rate| *rate > 0),
        }),
    }
}

/// CAP2-2: a UAC2 or full UAC3 capture clock's evidence through the
/// playback open's admission gate (`stream_open::source_reading_gate`,
/// `clock_admission`, `rate_gate`), so capture and duplex input admit
/// exactly what playback admits. Linux runs UAC3 through UAC2's
/// `set_sample_rate_v2v3` (references/linux/sound/usb/clock.c:709-718).
///
/// `requested` and `reported` are in the same units (the wire rate, or the
/// raw source rate of a route transaction); a failed or zero read is
/// `None`. `attempted` is whether a SAM_FREQ SET_CUR was sent and
/// acknowledged for this rate (a refused SET never reaches here: it fails
/// the transaction or activation, as Linux fails it, clock.c:625-632).
/// `invalid` is a Clock Validity FALSE reading.
///
/// Linux only warns on a failed or zero GET_CUR (references/linux/sound/usb/clock.c:542-546)
/// and continues on a mismatch (clock.c:669-677). Like playback, this is
/// stricter: an exact read-back is verified; an acknowledged SET with an
/// unusable read-back, or a Clock Validity FALSE reading, is the
/// rate-unverified tier only where the host opted out
/// (`requireVerifiedRate = false`, `AllowUnusableAfterSuccessfulSet`,
/// `SkipClockValidation`, ruling 7); a positive mismatch, a multiplied clock
/// without exact evidence and `Quirk::RequireVerifiedRate` refuse.
/// `Ok(true)` is verified, `Ok(false)` the unverified tier.
pub(super) fn v2v3_capture_rate_admission(
    requested: u32,
    reported: Option<u32>,
    attempted: bool,
    invalid: bool,
    multiplied: bool,
    pass_through: bool,
) -> Result<bool, Error> {
    let path = stream_open::SourcePath {
        multiplied,
        pass_through,
        dsd: false,
    };
    match stream_open::source_reading_gate(requested, reported, attempted, invalid, path) {
        stream_open::ClockGate::Verified => Ok(true),
        stream_open::ClockGate::Unverified => Ok(false),
        stream_open::ClockGate::Refused => Err(Error::ClockUnverified {
            requested_hz: requested,
            reported_hz: reported.filter(|rate| *rate > 0),
        }),
    }
}

/// Deferred metadata has fixed size and is never locked by a reader. Capture
/// presentation may hold its queue mutex for a long copy; USB completion work
/// must still classify packets, feed implicit timing and retire every endpoint.
#[derive(Default)]
pub(crate) struct DeferredCapture {
    reordered_completions: AtomicU64,
    captured_frames: AtomicU64,
    delivered_frames: AtomicU64,
    overrun_frames: AtomicU64,
    contention_frames: AtomicU64,
    proof_suppressed_frames: AtomicU64,
    empty_packets: AtomicU64,
    short_packets: AtomicU64,
    failed_packets: AtomicU64,
    malformed_packets: AtomicU64,
    malformed_completions: AtomicU64,
    failed_transfers: AtomicU64,
    missing_frames: AtomicU64,
    terminal: AtomicU32,
}
impl DeferredCapture {
    pub(super) fn record(&self, stats: crate::capture::CaptureStats) {
        self.reordered_completions
            .fetch_add(stats.reordered_completions, Ordering::Relaxed);
        self.captured_frames
            .fetch_add(stats.captured_frames, Ordering::Relaxed);
        self.delivered_frames
            .fetch_add(stats.delivered_frames, Ordering::Relaxed);
        self.overrun_frames
            .fetch_add(stats.overrun_frames, Ordering::Relaxed);
        self.contention_frames
            .fetch_add(stats.contention_frames, Ordering::Relaxed);
        self.proof_suppressed_frames
            .fetch_add(stats.proof_suppressed_frames, Ordering::Relaxed);
        self.empty_packets
            .fetch_add(stats.empty_packets, Ordering::Relaxed);
        self.short_packets
            .fetch_add(stats.short_packets, Ordering::Relaxed);
        self.failed_packets
            .fetch_add(stats.failed_packets, Ordering::Relaxed);
        self.malformed_packets
            .fetch_add(stats.malformed_packets, Ordering::Relaxed);
        self.malformed_completions
            .fetch_add(stats.malformed_completions, Ordering::Relaxed);
        self.failed_transfers
            .fetch_add(stats.failed_transfers, Ordering::Relaxed);
        self.missing_frames
            .fetch_add(stats.missing_frames, Ordering::Relaxed);
    }
    pub(super) fn finish(&self, failed: bool) {
        self.terminal
            .fetch_max(if failed { 2 } else { 1 }, Ordering::Release);
    }
    pub(super) fn is_finished(&self) -> bool {
        self.terminal.load(Ordering::Acquire) != 0
    }
    fn take_delta(&self) -> crate::capture::CaptureStats {
        crate::capture::CaptureStats {
            reordered_completions: self.reordered_completions.swap(0, Ordering::Relaxed),
            captured_frames: self.captured_frames.swap(0, Ordering::Relaxed),
            delivered_frames: self.delivered_frames.swap(0, Ordering::Relaxed),
            overrun_frames: self.overrun_frames.swap(0, Ordering::Relaxed),
            contention_frames: self.contention_frames.swap(0, Ordering::Relaxed),
            proof_suppressed_frames: self.proof_suppressed_frames.swap(0, Ordering::Relaxed),
            empty_packets: self.empty_packets.swap(0, Ordering::Relaxed),
            short_packets: self.short_packets.swap(0, Ordering::Relaxed),
            failed_packets: self.failed_packets.swap(0, Ordering::Relaxed),
            malformed_packets: self.malformed_packets.swap(0, Ordering::Relaxed),
            malformed_completions: self.malformed_completions.swap(0, Ordering::Relaxed),
            failed_transfers: self.failed_transfers.swap(0, Ordering::Relaxed),
            missing_frames: self.missing_frames.swap(0, Ordering::Relaxed),
        }
    }
    fn state(&self) -> crate::capture::CaptureState {
        match self.terminal.load(Ordering::Acquire) {
            2 => crate::capture::CaptureState::Failed,
            1 => crate::capture::CaptureState::Stopped,
            _ => crate::capture::CaptureState::Active,
        }
    }
}

/// One USB-worker producer and serialized consumers. Cursor publication also
/// transfers ownership of the corresponding atomic bytes between them.
pub(crate) struct CaptureSpsc {
    bytes: Box<[std::sync::atomic::AtomicU8]>,
    frame_bytes: usize,
    capacity: usize,
    period: usize,
    write_seq: std::sync::atomic::AtomicUsize,
    read_seq: std::sync::atomic::AtomicUsize,
    pub(super) consumer: Mutex<crate::capture::CaptureStats>,
    pub(super) deferred: Arc<DeferredCapture>,
}
impl CaptureSpsc {
    pub(super) fn new(
        capacity: usize,
        frame_bytes: usize,
    ) -> Result<Self, crate::capture::CaptureError> {
        use crate::capture::CaptureError;
        let period = capacity
            .checked_mul(2)
            .filter(|_| capacity != 0)
            .ok_or(CaptureError::InvalidCapacity)?;
        let size = capacity
            .checked_mul(frame_bytes)
            .filter(|size| *size != 0)
            .ok_or(CaptureError::InvalidCapacity)?;
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(size)
            .map_err(|_| CaptureError::AllocationFailed)?;
        bytes.resize_with(size, || std::sync::atomic::AtomicU8::new(0));
        Ok(Self {
            bytes: bytes.into_boxed_slice(),
            frame_bytes,
            capacity,
            period,
            write_seq: std::sync::atomic::AtomicUsize::new(0),
            read_seq: std::sync::atomic::AtomicUsize::new(0),
            consumer: Mutex::new(Default::default()),
            deferred: Arc::new(DeferredCapture::default()),
        })
    }
    fn distance(&self, write: usize, read: usize) -> usize {
        if write >= read {
            write - read
        } else {
            self.period - read + write
        }
    }
    fn advance(&self, seq: usize, frames: usize) -> usize {
        let remaining = self.period - seq;
        if frames >= remaining {
            frames - remaining
        } else {
            seq + frames
        }
    }
    fn active(&self) -> Result<(), crate::capture::CaptureError> {
        use crate::capture::{CaptureError, CaptureState};
        match self.deferred.state() {
            CaptureState::Active => Ok(()),
            CaptureState::Stopped => Err(CaptureError::Stopped),
            CaptureState::Failed => Err(CaptureError::Failed),
        }
    }
    // Sole producer is the USB worker; only complete, classified frames enter.
    pub(super) fn push_packet(&self, data: &[u8]) -> Result<usize, crate::capture::CaptureError> {
        self.active()?;
        if data.len() % self.frame_bytes != 0 {
            return Err(crate::capture::CaptureError::PartialFrame);
        }
        let write = self.write_seq.load(Ordering::Relaxed);
        let read = self.read_seq.load(Ordering::Acquire);
        let occupied = self.distance(write, read);
        debug_assert!(occupied <= self.capacity);
        let accepted = (data.len() / self.frame_bytes).min(self.capacity - occupied);
        let start = (write % self.capacity) * self.frame_bytes;
        let bytes = &data[..accepted * self.frame_bytes];
        let first = bytes.len().min(self.bytes.len() - start);
        for (slot, byte) in self.bytes[start..start + first]
            .iter()
            .chain(self.bytes[..bytes.len() - first].iter())
            .zip(bytes)
        {
            slot.store(*byte, Ordering::Relaxed);
        }
        self.write_seq
            .store(self.advance(write, accepted), Ordering::Release);
        Ok(accepted)
    }
    fn read(&self, dst: &mut [u8]) -> Result<usize, crate::capture::CaptureError> {
        let mut stats = self.consumer.lock();
        self.active()?;
        if dst.len() % self.frame_bytes != 0 {
            return Err(crate::capture::CaptureError::PartialFrame);
        }
        let read = self.read_seq.load(Ordering::Relaxed);
        let write = self.write_seq.load(Ordering::Acquire);
        let available = self.distance(write, read);
        debug_assert!(available <= self.capacity);
        let frames = available.min(dst.len() / self.frame_bytes);
        let start = (read % self.capacity) * self.frame_bytes;
        let bytes = &mut dst[..frames * self.frame_bytes];
        let first = bytes.len().min(self.bytes.len() - start);
        let remaining = bytes.len() - first;
        for (byte, slot) in bytes.iter_mut().zip(
            self.bytes[start..start + first]
                .iter()
                .chain(self.bytes[..remaining].iter()),
        ) {
            *byte = slot.load(Ordering::Relaxed);
        }
        self.read_seq
            .store(self.advance(read, frames), Ordering::Release);
        stats.delivered_frames = stats.delivered_frames.saturating_add(frames as u64);
        Ok(frames)
    }
    fn available_frames(&self) -> usize {
        let _guard = self.consumer.lock();
        self.distance(
            self.write_seq.load(Ordering::Acquire),
            self.read_seq.load(Ordering::Relaxed),
        )
    }
    fn stats(&self) -> crate::capture::CaptureStats {
        let mut stats = self.consumer.lock();
        stats.merge(self.deferred.take_delta());
        *stats
    }
}

pub(crate) enum CapturePresentation {
    Standalone(Arc<Mutex<CaptureBuffer>>),
    Duplex(Arc<CaptureSpsc>),
}
pub(crate) struct CaptureHandle {
    pub(crate) endpoint: CaptureEndpoint,
    pub(crate) presentation: CapturePresentation,
    pub(crate) error: Arc<Mutex<Option<Error>>>,
    pub(crate) stop: Arc<AtomicBool>,
    pub(crate) worker: Option<JoinHandle<()>>,
    pub(crate) paired: bool,
    pub(crate) retired: Option<Arc<AtomicBool>>,
    pub(crate) isolated_failure: Option<Arc<AtomicBool>>,
    pub(crate) capture_retired: Option<Arc<AtomicBool>>,
    /// The device read back the requested rate, or descriptors or the live
    /// rate proof fix it. False in the rate-unverified tier.
    pub(crate) rate_verified: bool,
}
impl CaptureHandle {
    pub(crate) fn available_frames(&self) -> usize {
        match &self.presentation {
            CapturePresentation::Standalone(buffer) => buffer.lock().available_frames(),
            CapturePresentation::Duplex(ring) => ring.available_frames(),
        }
    }
    pub(crate) fn read(&self, dst: &mut [u8]) -> Result<usize, crate::capture::CaptureError> {
        let frames = match &self.presentation {
            CapturePresentation::Standalone(buffer) => buffer.lock().read(dst),
            CapturePresentation::Duplex(ring) => ring.read(dst),
        }?;
        // M-Audio big-endian alternates (encode::big_endian_pcm_alternate): the
        // queues hold wire bytes, the host reads little-endian samples.
        if self.endpoint.pcm_big_endian {
            let bytes = frames * self.endpoint.format.bytes_per_frame();
            swap_pcm_subslots(&mut dst[..bytes], self.endpoint.format.subslot_bytes());
        }
        Ok(frames)
    }
    pub(crate) fn stats(&self) -> crate::capture::CaptureStats {
        match &self.presentation {
            CapturePresentation::Standalone(buffer) => buffer.lock().stats(),
            CapturePresentation::Duplex(ring) => ring.stats(),
        }
    }
    pub(crate) fn state(&self) -> crate::capture::CaptureState {
        match &self.presentation {
            CapturePresentation::Standalone(buffer) => buffer.lock().state(),
            CapturePresentation::Duplex(ring) => ring.deferred.state(),
        }
    }
    pub(crate) fn stop(&mut self) -> Result<(), Error> {
        if self
            .isolated_failure
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Acquire))
        {
            let retired = self
                .capture_retired
                .as_ref()
                .expect("isolated capture retirement signal");
            let deadline = Instant::now() + Duration::from_secs(3);
            while !retired.load(Ordering::Acquire) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
            }
            return if retired.load(Ordering::Acquire) {
                Ok(())
            } else {
                Err(Error::Transfer(
                    "USB capture is still retiring; retain host claims and FD".into(),
                ))
            };
        }
        self.stop.store(true, Ordering::Release);
        match &self.presentation {
            CapturePresentation::Standalone(buffer) => {
                let mut buffer = buffer.lock();
                if buffer.state() == crate::capture::CaptureState::Active {
                    buffer.stop();
                }
            }
            CapturePresentation::Duplex(ring) => ring.deferred.finish(false),
        }
        if let Some(worker) = self.worker.take() {
            let deadline = Instant::now() + Duration::from_secs(3);
            while !worker.is_finished() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
            }
            if !worker.is_finished() {
                self.worker = Some(worker);
                return Err(Error::Transfer(
                    "USB capture is still retiring cancelled transfers; retain host claims and FD"
                        .into(),
                ));
            }
            worker
                .join()
                .map_err(|_| Error::Transfer("USB capture worker panicked".into()))?;
        }
        if self.paired {
            let retired = self
                .retired
                .as_ref()
                .expect("paired capture retirement signal");
            let deadline = Instant::now() + Duration::from_secs(3);
            while !retired.load(Ordering::Acquire) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
            }
            if !retired.load(Ordering::Acquire) {
                return Err(Error::Transfer(
                    "USB duplex is still retiring; retain host claims and FD".into(),
                ));
            }
        }
        Ok(())
    }
}
impl Drop for CaptureHandle {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

pub(crate) fn open_capture(
    request: &CaptureRequest,
    capacity_frames: usize,
    events: EventSink,
) -> Result<CaptureHandle, Error> {
    if request.sample_rate == 0
        || request.channels == 0
        || request.valid_bits == 0
        || request.valid_bits > 32
    {
        return Err(Error::InvalidArgument(
            "capture needs a nonzero exact PCM rate/channels and 1..32 valid bits".into(),
        ));
    }
    let session_gate = USB_SESSION_GATE.lock();
    if USB_SESSION_CLEAR_PENDING.load(Ordering::SeqCst) || is_usb_session_active() {
        return Err(Error::Busy);
    }
    let device = SESSION_STATE
        .lock()
        .as_ref()
        .map(|state| state.device.clone())
        .ok_or_else(|| Error::InvalidState("no DAC is open".into()))?;
    let session = Arc::new(SessionGuard::start_locked());
    drop(session_gate);
    // This owner is created before transfer pools, so all callbacks retire
    // before an alternate is reset or the existing idle handle is returned.
    let claimed = open_claimed_usb_handle(&device).map_err(Error::Claim)?;
    let mut owner = CaptureUsbOwner {
        claimed: Some(claimed),
        keep_locked: current_lock_requested_for_fd(device.fd),
        clock_route: None,
    };
    let usb = owner.claimed().handle.device();
    let config = usb
        .active_config_descriptor()
        .map_err(|e| Error::Claim(e.to_string()))?;
    let vendor_profile =
        vendor_pcm::discover(&owner.claimed().handle, &config, resolve_device_speed(&usb))
            .map_err(Error::Claim)?;
    let mut candidates = if let Some(profile) = vendor_profile {
        require_vendor_capture_pcm(&profile).map_err(|reason| Error::Unsupported {
            reason,
            offered: vec![],
        })?;
        vendor_capture_candidates(config.number(), profile, request.sample_rate)
    } else {
        class_capture_candidates(owner.claimed(), &config, request.sample_rate, false)
    }
    .map_err(Error::Claim)?;
    candidates.retain(|candidate| {
        candidate.format.satisfies(request)
            && device.claimed_interfaces.contains(&candidate.interface)
            && device.claimed_interfaces.contains(&candidate.control)
    });
    candidates.sort_by_key(|candidate| {
        (
            candidate.format.subslot_bytes(),
            candidate.interface,
            candidate.alternate,
            candidate.address,
        )
    });
    let current = candidates.first().cloned();
    // An acknowledged SET the ADC3 selection sent, which the activation's
    // read-only check after the switch counts as the attempt (as UAC2 counts
    // its route owner's, CAP2-2).
    let mut adc3_selection_programmed = false;
    let mut endpoint = if vendor_profile.is_some() || current.as_ref().is_some_and(|candidate| candidate.protocol != 0x30) {
        current
    } else {
        adc3::select_standalone_adc3_capture(owner.claimed(), &config, request)
            .map_err(Error::Control)?
            .map(|(candidate, route, programmed)| {
                adc3_selection_programmed = programmed;
                adc3_capture_endpoint(config.number(), request.sample_rate, candidate, route)
            })
            .transpose().map_err(Error::Control)?
    }.ok_or_else(|| Error::Unsupported {
        reason: "no claimed standard PCM IN alternate matches the exact capture rate, width and channel map".into(), offered: vec![] })?;
    // Live UAC2 alternate validity may reject the preferred descriptor match.
    // Keep retries inside that same capture route; never switch function,
    // terminal, interface or protocol because its first alternate is invalid.
    // Before any clock or alternate write.
    swap_rates_capture_preflight(&endpoint)?;
    // CAP2-3: the silent companion OUT Linux runs with this capture, chosen
    // from the descriptors before any write; refused here if it cannot run.
    let mut class_companion = capture_sync::plan(
        owner.claimed(),
        &config,
        &endpoint,
        &device.claimed_interfaces,
    )?;
    let standard_uac2 =
        endpoint.protocol == 0x20 && endpoint.vendor_pcm.is_none() && endpoint.adc3_route.is_none();
    let input = (
        endpoint.configuration,
        endpoint.interface,
        endpoint.control,
        endpoint.terminal,
    );
    let mut siblings = candidates.into_iter().skip(1).filter(move |candidate| {
        standard_uac2
            && candidate.protocol == 0x20
            && candidate.vendor_pcm.is_none()
            && candidate.adc3_route.is_none()
            && (
                candidate.configuration,
                candidate.interface,
                candidate.control,
                candidate.terminal,
            ) == input
    });
    let (buffer, geometry) = loop {
        // Reject invalid capacity/transfer geometry before touching clocks.
        let buffer = Arc::new(Mutex::new(
            CaptureBuffer::new(endpoint.format.clone(), capacity_frames)
                .map_err(|e| Error::InvalidArgument(format!("capture buffer: {e:?}")))?,
        ));
        let geometry = IsoQueueGeometry::for_config(endpoint.service_us, &settings().config);
        capture_queue_bytes(endpoint.packet_bytes, geometry)?;
        if standard_uac2 {
            verify_standard_capture(owner.claimed(), &endpoint)?;
            let mut route = None;
            let result = clock::select_capture_clock_route(
                owner.claimed(),
                endpoint.interface,
                endpoint.alternate,
                endpoint.terminal,
                endpoint.control,
                endpoint.format.sample_rate(),
                &mut route,
            );
            // Preserve the owning rollback lease even when selection aborts.
            owner.clock_route = route;
            if !result.or_control()? {
                // False promises successful hand-back and no saved lease.
                // Every other failure aborts without trying another route.
                endpoint = siblings.next().ok_or_else(|| Error::Unsupported {
                    reason: "no matching UAC2 PCM IN alternate is currently available at the verified capture rate".into(),
                    offered: vec![],
                })?;
                continue;
            }
        }
        break (buffer, geometry);
    };
    if class_companion.is_some() {
        // A sibling alternate may carry another sample format.
        class_companion = capture_sync::plan(
            owner.claimed(),
            &config,
            &endpoint,
            &device.claimed_interfaces,
        )?;
    }
    if let Some(output) = class_companion.as_ref() {
        // Linux prepares the sync endpoint before the capture's (pcm.c:690-695).
        capture_sync::activate(owner.claimed(), output)?;
    }
    let CaptureActivation::Active { rate_verified } = configure_capture_endpoint_guarded(
        owner.claimed(),
        &endpoint,
        owner
            .clock_route
            .as_ref()
            .map(|route| route.expected_active_source()),
        adc3_selection_programmed
            || owner
                .clock_route
                .as_ref()
                .is_some_and(|route| route.programmed()),
    )?
    else {
        // The owner still holds the clock lease and retires it normally. A
        // late clean rejection does not start a worker or retry another route.
        return Err(Error::Unsupported {
            reason: "the selected PCM IN alternate became unavailable before capture activation"
                .into(),
            offered: vec![],
        });
    };
    let error = Arc::new(Mutex::new(None));
    let stop = Arc::new(AtomicBool::new(false));
    let worker_buffer = buffer.clone();
    let worker_error = error.clone();
    let worker_stop = stop.clone();
    let worker_endpoint = endpoint.clone();
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
    let worker_context = context::current();
    let worker = thread::Builder::new()
        .name("usbdac-capture".into())
        .spawn(move || {
            let _owner_scope = worker_context.enter();
            // Explicit local drop order keeps the guard/FD alive through retiring
            // transfer Drops, including unwinding and a failed initial submission.
            let _session = session;
            let _device = device;
            let owner = owner;
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                run_capture(
                    &owner,
                    &worker_endpoint,
                    class_companion,
                    rate_verified,
                    geometry,
                    &worker_buffer,
                    &worker_stop,
                    &ready_tx,
                )
            }))
            .unwrap_or_else(|_| Err(Error::Transfer("USB capture worker panicked".into())));
            if let Err(failure) = result {
                if failure == Error::DeviceLost {
                    events.emit_dac_or_hold(crate::DacEvent::DeviceLost);
                }
                *worker_error.lock() = Some(failure.clone());
                worker_buffer.lock().fail();
                let _ = ready_tx.try_send(Err(failure));
            } else {
                let mut buffer = worker_buffer.lock();
                if buffer.state() == crate::capture::CaptureState::Active {
                    buffer.stop();
                }
            }
        })
        .map_err(|e| Error::Transfer(format!("cannot start capture worker: {e}")))?;
    let mut handle = CaptureHandle {
        endpoint,
        presentation: CapturePresentation::Standalone(buffer),
        error,
        stop,
        worker: Some(worker),
        paired: false,
        retired: None,
        isolated_failure: None,
        capture_retired: None,
        rate_verified,
    };
    match ready_rx.recv() {
        Ok(Ok(())) => Ok(handle),
        Ok(Err(failure)) => {
            let _ = handle.stop();
            Err(failure)
        }
        Err(_) => {
            let _ = handle.stop();
            Err(Error::Transfer(
                "capture worker stopped before startup".into(),
            ))
        }
    }
}

/// Inspect immutable submission geometry before using descriptors or payload.
/// Device removal is recognized even when presentation has stopped or is busy.
pub(super) fn inspect_slot<'a>(
    slot: &'a IsoTransferSlot,
    status: i32,
    scratch: &mut [CapturePacket],
) -> Result<(&'a [u8], bool), Error> {
    if status != LIBUSB_TRANSFER_COMPLETED {
        return Err(if status == LIBUSB_TRANSFER_NO_DEVICE {
            Error::DeviceLost
        } else {
            Error::Transfer(format!(
                "capture transfer failed: {}",
                iso_transfer_status_label(status)
            ))
        });
    }
    let transfer = unsafe { slot.transfer.as_ref() };
    let data = unsafe { &*slot.user_data };
    if transfer.num_iso_packets != scratch.len() as i32
        || transfer.length < 0
        || transfer.length as usize != slot.submitted_bytes
        || slot.submitted_bytes > data.buffer.len()
        || (slot.submitted_endpoint & 0x80 != 0 && slot.submitted_bytes != data.buffer.len())
        || transfer.endpoint != slot.submitted_endpoint
        || transfer.buffer != data.buffer.as_ptr().cast_mut()
    {
        return Err(Error::Transfer("capture transfer geometry changed".into()));
    }
    let descriptors =
        unsafe { std::slice::from_raw_parts(transfer.iso_packet_desc.as_ptr(), scratch.len()) };
    for (destination, source) in scratch.iter_mut().zip(descriptors) {
        *destination = CapturePacket {
            requested_bytes: source.length as usize,
            actual_bytes: source.actual_length as usize,
            succeeded: source.status == LIBUSB_TRANSFER_COMPLETED,
        };
    }
    Ok((
        &data.buffer[..slot.submitted_bytes],
        descriptors
            .iter()
            .any(|p| p.status == LIBUSB_TRANSFER_NO_DEVICE),
    ))
}

pub(super) fn ingest_slot(
    slot: &IsoTransferSlot,
    status: i32,
    buffer: &mut CaptureBuffer,
    scratch: &mut [CapturePacket],
) -> Result<(), Error> {
    let (data, detached) = match inspect_slot(slot, status, scratch) {
        Ok(completion) => completion,
        Err(error) => {
            if status != LIBUSB_TRANSFER_COMPLETED {
                let _ = buffer.ingest_completion(&[], &[], &[], false, 0);
            } else {
                buffer.note_malformed_completion();
            }
            return Err(error);
        }
    };
    let result = buffer
        .ingest_completion(data, &slot.packet_sizes, scratch, true, 0)
        .map_err(|e| Error::Transfer(format!("capture completion: {e:?}")));
    if detached {
        Err(Error::DeviceLost)
    } else {
        result
    }
}

/// Keep retiring/rearming IN during feedforward startup without presenting
/// audio produced before the host's nominal rate has a verified OUT send.
pub(super) fn discard_unprimed_capture(
    slot: &IsoTransferSlot,
    status: i32,
    scratch: &mut [CapturePacket],
    frame_bytes: usize,
) -> (crate::capture::CaptureStats, Result<(), Error>) {
    let mut stats = crate::capture::CaptureStats::default();
    let result = (|| {
        let (data, detached) = inspect_slot(slot, status, scratch)?;
        if detached {
            return Err(Error::DeviceLost);
        }
        stats
            .record_completion(
                data.len(),
                &slot.packet_sizes,
                scratch,
                true,
                0,
                frame_bytes,
            )
            .map_err(|e| Error::Transfer(format!("capture startup completion: {e:?}")))
    })();
    stats.proof_suppressed_frames = stats.captured_frames;
    (stats, result)
}

/// Consume a complete startup URB without publishing its payload, including
/// the URB that satisfies the endpoint's declared lock promise. A failed or
/// malformed service interval breaks the contiguous proof without changing
/// capture's existing packet classification or typed detach behavior.
pub(super) fn discard_lock_delay_capture(
    slot: &IsoTransferSlot,
    status: i32,
    scratch: &mut [CapturePacket],
    frame_bytes: usize,
    service_us: u32,
    timing_allowed: bool,
    gate: &mut endpoint_lock::LockDelayGate,
) -> (crate::capture::CaptureStats, Result<(), Error>) {
    let mut stats = crate::capture::CaptureStats::default();
    let result = match inspect_slot(slot, status, scratch) {
        Ok((data, detached)) => {
            let result = stats
                .record_completion(
                    data.len(),
                    &slot.packet_sizes,
                    scratch,
                    true,
                    0,
                    frame_bytes,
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
    let accepted = timing_allowed
        && result.is_ok()
        && stats.failed_packets == 0
        && stats.malformed_packets == 0
        && stats.malformed_completions == 0;
    gate.observe(
        accepted,
        u64::from(service_us).saturating_mul(scratch.len() as u64),
        stats.captured_frames,
    );
    // Pre-lock payload contributes to device position but is not presented.
    stats.proof_suppressed_frames = stats.captured_frames;
    (stats, result)
}

fn oldest_ready_capture(order: &VecDeque<usize>, slots: &[IsoTransferSlot]) -> Option<usize> {
    order
        .front()
        .copied()
        .filter(|index| slots[*index].completion_ready())
}

/// Prove libusb integer widths and total backing storage before class writes
/// or allocating a capture queue, including SSP payloads above u16::MAX.
pub(super) fn capture_queue_bytes(
    packet_bytes: usize,
    geometry: IsoQueueGeometry,
) -> Result<usize, Error> {
    let invalid = || Error::Unsupported {
        reason: "capture packet/queue geometry exceeds libusb or host allocation bounds".into(),
        offered: vec![],
    };
    if packet_bytes == 0
        || packet_bytes > u32::MAX as usize
        || geometry.packets_per_transfer == 0
        || geometry.packets_per_transfer > i32::MAX as usize
        || geometry.transfer_slots == 0
    {
        return Err(invalid());
    }
    let per_transfer = packet_bytes
        .checked_mul(geometry.packets_per_transfer)
        .ok_or_else(invalid)?;
    let total = per_transfer
        .checked_mul(geometry.transfer_slots)
        .ok_or_else(invalid)?;
    let packets = geometry
        .packets_per_transfer
        .checked_mul(geometry.transfer_slots)
        .ok_or_else(invalid)?;
    if packets >= crate::iso_packet_scheduler::PACKET_FLIGHT_LIMIT
        || geometry.packets_per_transfer > crate::iso_packet_scheduler::MAX_PACKETS_PER_TRANSFER
        || per_transfer > i32::MAX as usize
        || total > isize::MAX as usize
    {
        return Err(invalid());
    }
    Ok(per_transfer)
}

/// Two bounded periodic OUT URBs share the data IN worker's event owner and
/// callback retirement. No second event thread or playback clock is involved.
pub(super) struct FeedforwardPool {
    pub(super) slots: Vec<IsoTransferSlot>,
    pipe: adc3::FeedforwardEndpoint,
    nominal_word: Vec<u8>,
    packets: usize,
    cadence: FeedforwardCadence,
    scratch: Vec<CapturePacket>,
    first_valid_send: Option<Instant>,
    requires_post_proof_submission: bool,
    deadline: Duration,
}
/// usbfs schedules every descriptor service slot using bInterval. UAC1's
/// bRefresh selects which of those slots carries a word; intervening slots
/// carry zero-length transactions (USB 2.0 sections 5.6 and 5.12.4.2).
#[derive(Debug, Clone, Copy)]
struct FeedforwardCadence {
    period: usize,
    phase: usize,
}
impl FeedforwardCadence {
    fn new(refresh: Option<u8>) -> Result<Self, String> {
        let period = match refresh {
            None => 1,
            Some(refresh @ 1..=9) => 1usize << refresh,
            Some(_) => return Err("invalid capture feedforward refresh".into()),
        };
        Ok(Self { period, phase: 0 })
    }
    fn plan(self, packets: usize, bytes: usize) -> (Vec<usize>, Self) {
        let lengths = (0..packets)
            .map(|offset| {
                if (self.phase + offset) % self.period == 0 {
                    bytes
                } else {
                    0
                }
            })
            .collect();
        (
            lengths,
            Self {
                phase: (self.phase + packets) % self.period,
                ..self
            },
        )
    }
}
impl FeedforwardPool {
    pub(super) fn for_endpoint(endpoint: &CaptureEndpoint) -> Result<Option<Self>, String> {
        let Some(pipe) = endpoint.feedforward() else {
            return Ok(None);
        };
        let nominal = pipe.nominal(endpoint.format.sample_rate())?;
        if nominal.len() != pipe.bytes {
            return Err("capture feedforward word width mismatch".into());
        }
        // Target 8 ms per URB, capped at 32 service slots.
        // bInterval schedules the transfers; it never rescales the rate value.
        let packets = 8_000usize
            .div_ceil(pipe.service_us as usize)
            .clamp(1, crate::iso_packet_scheduler::MAX_PACKETS_PER_TRANSFER);
        let cadence = FeedforwardCadence::new(pipe.refresh)?;
        let nominal_word = nominal;
        let mut slots = Vec::with_capacity(2);
        for index in 0..2 {
            slots.push(IsoTransferSlot::new(index, packets, packets * pipe.bytes)?);
        }
        Ok(Some(Self {
            slots,
            pipe,
            nominal_word,
            packets,
            cadence,
            scratch: vec![
                CapturePacket {
                    requested_bytes: 0,
                    actual_bytes: 0,
                    succeeded: false
                };
                packets
            ],
            first_valid_send: None,
            requires_post_proof_submission: endpoint.standard_feedforward.is_some(),
            deadline: Duration::from_millis(100).max(Duration::from_micros(
                u64::from(pipe.service_us) * packets as u64 * 4,
            )),
        }))
    }
    fn submit(&mut self, index: usize, handle: &DeviceHandle<Context>) -> Result<(), Error> {
        let (packet_sizes, next_cadence) = self.cadence.plan(self.packets, self.pipe.bytes);
        let transfer_buffer = packet_sizes
            .iter()
            .filter(|&&bytes| bytes != 0)
            .flat_map(|_| self.nominal_word.iter().copied())
            .collect();
        self.slots[index]
            .submit_with_timeout(
                handle,
                self.pipe.address,
                IsoTransferPayload {
                    packet_sizes,
                    packet_samples: vec![],
                    transfer_buffer,
                    underrun: false,
                    held: false,
                    frame_count: 0,
                    music_frames: 0,
                    epoch: 0,
                    dop_span: None,
                },
                self.deadline.as_millis().min(u128::from(u32::MAX)) as u32,
            )
            .map_err(|e| {
                if crate::error::is_device_gone(&e) {
                    Error::DeviceLost
                } else {
                    Error::Transfer(format!("capture feedforward submission: {e}"))
                }
            })?;
        self.cadence = next_cadence;
        Ok(())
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
        for index in 0..self.slots.len() {
            if usb_stop_requested(stop) {
                break;
            }
            self.submit(index, handle)?;
        }
        Ok(())
    }
    pub(super) fn primed(&self) -> bool {
        self.first_valid_send.is_some()
    }
    pub(super) fn accepts_capture(&self, completed: Instant) -> bool {
        self.first_valid_send
            .is_some_and(|first| completed >= first)
    }
    pub(super) fn accepts_capture_transfer(
        &self,
        completed: Instant,
        submitted_at: Option<Instant>,
    ) -> bool {
        self.accepts_capture(completed)
            && (!self.requires_post_proof_submission
                || submitted_at.is_some_and(|submitted| self.accepts_capture(submitted)))
    }
    pub(super) fn pump(
        &mut self,
        handle: &DeviceHandle<Context>,
        stop: &AtomicBool,
    ) -> Result<(), Error> {
        if usb_stop_requested(stop) {
            return Ok(());
        }
        for index in 0..self.slots.len() {
            if let Some((status, completed, _)) = self.slots[index].take_completion() {
                let Some(completed) = completed else {
                    self.slots[index].mark_completed();
                    return Err(Error::Transfer(
                        "feedforward callback timestamp missing".into(),
                    ));
                };
                let result = validate_feedforward_slot(
                    &self.slots[index],
                    status,
                    completed,
                    self.deadline,
                    self.pipe.bytes,
                    &self.nominal_word,
                    &mut self.scratch,
                );
                self.slots[index].mark_completed();
                if result? {
                    self.first_valid_send = Some(
                        self.first_valid_send
                            .map_or(completed, |first| first.min(completed)),
                    );
                }
                self.submit(index, handle)?;
            } else if self.slots[index].in_flight
                && self.slots[index]
                    .submitted_at
                    .is_some_and(|start| start.elapsed() >= self.deadline)
            {
                return Err(Error::Transfer(
                    "capture feedforward deadline missed".into(),
                ));
            }
        }
        Ok(())
    }
    pub(super) fn cancel(&mut self) {
        for slot in &mut self.slots {
            slot.cancel();
        }
    }
    pub(super) fn drain(&mut self, context: &Context) {
        self.cancel();
        drain_iso_transfer_slots(context, &mut self.slots);
    }
}
impl Drop for FeedforwardPool {
    fn drop(&mut self) {
        self.cancel();
    }
}
fn validate_feedforward_slot(
    slot: &IsoTransferSlot,
    status: i32,
    completed: Instant,
    deadline: Duration,
    bytes: usize,
    nominal_word: &[u8],
    scratch: &mut [CapturePacket],
) -> Result<bool, Error> {
    let (data, detached) = inspect_slot(slot, status, scratch).map_err(|error| match error {
        Error::DeviceLost => Error::DeviceLost,
        other => Error::Transfer(format!("capture feedforward completion: {other}")),
    })?;
    if detached {
        return Err(Error::DeviceLost);
    }
    if !slot
        .submitted_at
        .is_some_and(|start| completed.saturating_duration_since(start) < deadline)
    {
        return Err(Error::Transfer(
            "capture feedforward deadline missed".into(),
        ));
    }
    let sent_word = validate_feedforward_packets(bytes, &slot.packet_sizes, scratch)?;
    let expected_bytes: usize = slot.packet_sizes.iter().sum();
    if nominal_word.len() != bytes
        || data.len() != expected_bytes
        || data.chunks(bytes.max(1)).any(|word| word != nominal_word)
    {
        return Err(Error::Transfer(
            "capture feedforward payload changed".into(),
        ));
    }
    Ok(sent_word)
}
fn validate_feedforward_packets(
    bytes: usize,
    planned: &[usize],
    packets: &[CapturePacket],
) -> Result<bool, Error> {
    if bytes == 0
        || packets.is_empty()
        || planned.len() != packets.len()
        || planned.iter().zip(packets).any(|(&expected, packet)| {
            (expected != 0 && expected != bytes)
                || !packet.succeeded
                || packet.requested_bytes != expected
                || packet.actual_bytes != expected
        })
    {
        return Err(Error::Transfer(
            "capture feedforward short or failed isochronous packet".into(),
        ));
    }
    Ok(planned.iter().any(|&length| length != 0))
}

/// Roland capture, and a class capture Linux synchronises to an OUT endpoint
/// (CAP2-3, [`capture_sync`]), have no application playback provider.
/// Service the companion OUT with nominal digital silence under this same
/// event owner. Duplex never constructs this pool: its real OUT already owns
/// the endpoint.
struct NominalCapturePool {
    slots: Vec<IsoTransferSlot>,
    output: capture_sync::CompanionOutput,
    scheduler: IsoPacketScheduler,
    acceptance: PacketAcceptance,
    first_valid: Option<Instant>,
    latest_valid: Option<Instant>,
    deadline: Duration,
}
impl NominalCapturePool {
    /// The vendor profile's companion, else the class companion
    /// [`capture_sync::plan`] chose for this capture.
    fn for_capture(
        endpoint: &CaptureEndpoint,
        class_companion: Option<capture_sync::CompanionOutput>,
    ) -> Result<Option<Self>, String> {
        let output = match endpoint.vendor_pcm {
            Some(profile) => {
                if !profile.requires_output_for_capture || profile.rate_control {
                    return Ok(None);
                }
                capture_sync::CompanionOutput::vendor(&profile)
            }
            None => match class_companion {
                Some(output) => output,
                None => return Ok(None),
            },
        };
        let geometry = IsoQueueGeometry::for_config(output.service_us, &settings().config);
        let stride = output.stride();
        let transfer_bytes = output
            .max_packet_bytes
            .checked_mul(geometry.packets_per_transfer)
            .ok_or("capture companion allocation overflow")?;
        let mut slots = Vec::with_capacity(geometry.transfer_slots);
        for index in 0..geometry.transfer_slots {
            slots.push(IsoTransferSlot::new(
                index,
                geometry.packets_per_transfer,
                transfer_bytes,
            )?);
        }
        Ok(Some(Self {
            slots,
            output,
            scheduler: IsoPacketScheduler::with_geometry(
                endpoint.format.sample_rate(),
                stride,
                output.service_us,
                geometry,
            ),
            acceptance: PacketAcceptance::new(
                endpoint.format.sample_rate(),
                output.service_us,
                stride,
            ),
            first_valid: None,
            latest_valid: None,
            deadline: Duration::from_millis(100).max(Duration::from_micros(
                u64::from(output.service_us) * geometry.packets_in_flight() as u64 * 4,
            )),
        }))
    }
    fn submit(&mut self, index: usize, handle: &DeviceHandle<Context>) -> Result<(), Error> {
        let payload = output::nominal_pcm_silence(
            &mut self.scheduler,
            self.output.max_packet_bytes,
            self.output.stride(),
            0,
            // Companions are signed PCM (vendor profiles, and the class
            // companion's FORMAT_TAG_PCM): silence is zero bytes.
            0,
        )
        .map_err(Error::Transfer)?;
        self.slots[index]
            .submit_with_timeout(
                handle,
                self.output.address,
                payload,
                self.deadline.as_millis().min(u128::from(u32::MAX)) as u32,
            )
            .map_err(|error| {
                if crate::error::is_device_gone(&error) {
                    Error::DeviceLost
                } else {
                    Error::Transfer(error)
                }
            })
    }
    fn start(&mut self, claimed: &ClaimedHandle, stop: &AtomicBool) -> Result<(), Error> {
        let owner = claimed.transfer_owner();
        for slot in &mut self.slots {
            slot.retain_owner(owner.clone());
        }
        let handle = &claimed.handle;
        for index in 0..self.slots.len() {
            if usb_stop_requested(stop) {
                break;
            }
            self.submit(index, handle)?;
        }
        Ok(())
    }
    fn pump(&mut self, handle: &DeviceHandle<Context>, stop: &AtomicBool) -> Result<(), Error> {
        if usb_stop_requested(stop) {
            return Ok(());
        }
        for index in 0..self.slots.len() {
            // Bound missing callbacks before retiring: successful late completions
            // cannot revive a companion that has stopped providing cadence.
            if self.slots[index].in_flight
                && self.slots[index]
                    .submitted_at
                    .is_some_and(|start| start.elapsed() >= self.deadline)
            {
                return Err(Error::Transfer(
                    "capture companion OUT deadline missed".into(),
                ));
            }
            if let Some(completed) =
                output::retire_bootstrap_completion(&mut self.slots[index], self.acceptance)?
            {
                self.first_valid = Some(
                    self.first_valid
                        .map_or(completed, |first| first.min(completed)),
                );
                self.latest_valid = Some(
                    self.latest_valid
                        .map_or(completed, |latest| latest.max(completed)),
                );
                self.submit(index, handle)?;
            }
        }
        if self
            .latest_valid
            .is_some_and(|latest| latest.elapsed() >= self.deadline)
        {
            return Err(Error::Transfer(
                "capture companion OUT cadence expired".into(),
            ));
        }
        Ok(())
    }
    fn primed(&self) -> bool {
        self.first_valid.is_some()
    }
    fn accepts_capture(&self, completed: Instant) -> bool {
        self.first_valid.is_some_and(|first| completed >= first)
            && self
                .latest_valid
                .is_some_and(|latest| completed.saturating_duration_since(latest) < self.deadline)
    }
}
impl Drop for NominalCapturePool {
    fn drop(&mut self) {
        for slot in &mut self.slots {
            slot.cancel();
        }
    }
}

/// Keep the USB owner borrowed until every callback has retired. Cancel every
/// endpoint first, including on partial startup and unwinding, before pumping.
struct CaptureTransferBatch<'a> {
    context: &'a Context,
    slots: Vec<IsoTransferSlot>,
    companion: Option<NominalCapturePool>,
    feedforward: Option<FeedforwardPool>,
}
impl Drop for CaptureTransferBatch<'_> {
    fn drop(&mut self) {
        for slot in &mut self.slots {
            slot.cancel();
        }
        if let Some(pool) = self.companion.as_mut() {
            for slot in &mut pool.slots {
                slot.cancel();
            }
        }
        if let Some(pool) = self.feedforward.as_mut() {
            pool.cancel();
        }
        output::retire_cancelled_iso_transfer_slots(self.context, &mut self.slots);
        if let Some(pool) = self.companion.as_mut() {
            output::retire_cancelled_iso_transfer_slots(self.context, &mut pool.slots);
        }
        if let Some(pool) = self.feedforward.as_mut() {
            output::retire_cancelled_iso_transfer_slots(self.context, &mut pool.slots);
        }
    }
}

/// Qualify programmed vendor capture without publishing pre-rate audio. Service
/// time comes from validated whole-frame packets, never callback wall spacing.
struct VendorCaptureRateGate {
    window: implicit::VendorRateWindow,
    pattern: Vec<usize>,
    started: Instant,
    latest: Option<Instant>,
    startup: Duration,
    stale: Duration,
    qualified: bool,
    ever_qualified: bool,
    last_proof: Option<Instant>,
    bad_windows: u8,
}
impl VendorCaptureRateGate {
    fn new(endpoint: &CaptureEndpoint, geometry: IsoQueueGeometry) -> Self {
        let queue_time = Duration::from_micros(
            u64::from(endpoint.service_us) * geometry.packets_in_flight() as u64 * 4,
        );
        Self {
            window: implicit::VendorRateWindow::new(endpoint.format.sample_rate()),
            pattern: vec![0; geometry.packets_per_transfer],
            started: Instant::now(),
            latest: None,
            startup: Duration::from_millis(500).max(queue_time),
            stale: Duration::from_millis(100).max(queue_time),
            qualified: false,
            ever_qualified: false,
            last_proof: None,
            bad_windows: 0,
        }
    }
    fn check(&self, now: Instant) -> Result<(), Error> {
        if (!self.ever_qualified && now.saturating_duration_since(self.started) >= self.startup)
            || self
                .last_proof
                .is_some_and(|proof| now.saturating_duration_since(proof) >= self.startup)
            || self
                .latest
                .is_some_and(|latest| now.saturating_duration_since(latest) >= self.stale)
        {
            return Err(Error::Transfer(
                "vendor capture rate qualification or cadence deadline missed".into(),
            ));
        }
        Ok(())
    }
    fn observe(
        &mut self,
        endpoint: &CaptureEndpoint,
        slot: &IsoTransferSlot,
        status: i32,
        completed: Instant,
        scratch: &mut [CapturePacket],
    ) -> Result<bool, Error> {
        self.check(completed)?;
        let (_, detached) = inspect_slot(slot, status, scratch)?;
        if detached {
            return Err(Error::DeviceLost);
        }
        let stride = endpoint.format.bytes_per_frame();
        let valid = implicit::capture_pattern(
            scratch.iter().map(|packet| {
                (
                    if packet.succeeded {
                        LIBUSB_TRANSFER_COMPLETED
                    } else {
                        -1
                    },
                    packet.actual_bytes,
                    packet.requested_bytes,
                )
            }),
            stride,
            stride,
            endpoint.packet_bytes,
            &mut self.pattern,
        )
        .unwrap_or(false);
        if !valid {
            self.window.reset();
            self.qualified = false;
            return Ok(false);
        }
        self.latest = Some(
            self.latest
                .map_or(completed, |latest| latest.max(completed)),
        );
        let publish = self.qualified;
        let frames = self
            .pattern
            .iter()
            .map(|bytes| (bytes / stride) as u64)
            .sum();
        let service_us = u64::from(endpoint.service_us) * self.pattern.len() as u64;
        if let Some(valid_rate) = self.window.observe(frames, service_us) {
            if valid_rate {
                self.bad_windows = 0;
                self.qualified = true;
                self.ever_qualified = true;
                self.last_proof = Some(completed);
            } else {
                self.qualified = false;
                self.bad_windows += 1;
                if self.bad_windows >= 2 {
                    return Err(Error::ClockUnverified {
                        requested_hz: endpoint.format.sample_rate(),
                        reported_hz: None,
                    });
                }
                return Ok(false);
            }
        }
        Ok(publish)
    }
}

fn run_capture(
    owner: &CaptureUsbOwner,
    endpoint: &CaptureEndpoint,
    class_companion: Option<capture_sync::CompanionOutput>,
    rate_verified: bool,
    geometry: IsoQueueGeometry,
    buffer: &Mutex<CaptureBuffer>,
    stop: &AtomicBool,
    ready: &std::sync::mpsc::SyncSender<Result<(), Error>>,
) -> Result<(), Error> {
    let delay = if endpoint.vendor_pcm.is_some() {
        None
    } else {
        endpoint_lock::selected_delay(
            owner.claimed(),
            endpoint.interface,
            endpoint.alternate,
            endpoint.address,
            true,
        )
        .or_control()?
    };
    let mut lock_delay = endpoint_lock::LockDelayGate::new(delay);
    let mut host_rate = capture_rate::CaptureRateProof::for_endpoint(endpoint, geometry, delay);
    let targets: Vec<_> = status_target(owner.claimed(), endpoint, rate_verified)?
        .into_iter()
        .collect();
    // Declared after the owner and before data transfers: all failure/unwind
    // paths retire the status request before resetting an alternate or handle.
    let mut audio_status = audio_status::AudioStatus::start(owner.claimed(), &targets)?;
    let transfer_bytes = capture_queue_bytes(endpoint.packet_bytes, geometry)?;
    let mut slots = Vec::with_capacity(geometry.transfer_slots);
    let mut order = VecDeque::with_capacity(geometry.transfer_slots);
    let mut reordered_seen = vec![false; geometry.transfer_slots];
    let mut scratch = vec![
        CapturePacket {
            requested_bytes: 0,
            actual_bytes: 0,
            succeeded: false
        };
        geometry.packets_per_transfer
    ];
    for index in 0..geometry.transfer_slots {
        slots.push(
            IsoTransferSlot::new(index, geometry.packets_per_transfer, transfer_bytes)
                .map_err(Error::Transfer)?,
        );
    }
    let companion =
        NominalCapturePool::for_capture(endpoint, class_companion).map_err(Error::Transfer)?;
    let feedforward = FeedforwardPool::for_endpoint(endpoint).map_err(Error::Transfer)?;
    let mut batch = CaptureTransferBatch {
        context: &owner.claimed().context,
        slots,
        companion,
        feedforward,
    };
    let CaptureTransferBatch {
        slots,
        companion,
        feedforward,
        ..
    } = &mut batch;
    if let Some(pool) = companion.as_mut() {
        pool.start(owner.claimed(), stop)?;
    }
    if let Some(pool) = feedforward.as_mut() {
        pool.start(owner.claimed(), stop)?;
    }
    if usb_stop_requested(stop) {
        return Ok(());
    }
    audio_status.arm_endpoint(owner.claimed(), endpoint.address)?;
    let transfer_owner = owner.claimed().transfer_owner();
    for (index, slot) in slots.iter_mut().enumerate() {
        if usb_stop_requested(stop) {
            return Ok(());
        }
        slot.retain_owner(transfer_owner.clone());
        slot.submit_capture(
            &owner.claimed().handle,
            endpoint.address,
            endpoint.packet_bytes,
            None,
        )
        .map_err(|e| {
            if crate::error::is_device_gone(&e) {
                Error::DeviceLost
            } else {
                Error::Transfer(e)
            }
        })?;
        order.push_back(index);
    }
    let mut vendor_rate = endpoint
        .vendor_pcm
        .as_ref()
        .filter(|profile| profile.rate_control)
        .map(|_| VendorCaptureRateGate::new(endpoint, geometry));
    let input_started = Instant::now();
    let mut latest_input: Option<Instant> = None;
    let mut announced = false;
    if feedforward.is_none() && companion.is_none() && vendor_rate.is_none() && host_rate.is_none()
    {
        let _ = ready.send(Ok(()));
        announced = true;
    }
    while !usb_stop_requested(stop) {
        owner
            .claimed()
            .context
            .handle_events(Some(Duration::from_millis(
                if audio_status.is_revalidating() {
                    1
                } else {
                    10
                },
            )))
            .map_err(|e| {
                if e == rusb::Error::NoDevice {
                    Error::DeviceLost
                } else {
                    Error::Transfer(format!("capture event pump: {e}"))
                }
            })?;
        if usb_stop_requested(stop) {
            break;
        }
        audio_status.poll(owner.claimed())?;
        if let Some(pool) = feedforward.as_mut() {
            pool.pump(&owner.claimed().handle, stop)?;
        }
        if let Some(pool) = companion.as_mut() {
            pool.pump(&owner.claimed().handle, stop)?;
        }
        if !announced
            && companion.is_none()
            && vendor_rate.is_none()
            && host_rate.is_none()
            && feedforward.as_ref().map_or(true, |pool| pool.primed())
        {
            let _ = ready.send(Ok(()));
            announced = true;
        }
        if let Some(&head) = order.front() {
            if !slots[head].completion_ready() {
                for &index in order.iter().skip(1) {
                    if slots[index].completion_ready() && !reordered_seen[index] {
                        reordered_seen[index] = true;
                        buffer.lock().note_reordered_completion();
                    }
                }
            }
        }
        // Callback order is not sample order. Hold later completed buffers
        // until the oldest submitted transfer comes back, then re-arm in order.
        while let Some(index) = oldest_ready_capture(&order, slots) {
            if usb_stop_requested(stop) {
                break;
            }
            let Some((status, completed, _)) = slots[index].take_completion() else {
                break;
            };
            order.pop_front();
            reordered_seen[index] = false;
            let Some(completed) = completed else {
                slots[index].mark_completed();
                return Err(Error::Transfer("capture callback timestamp missing".into()));
            };
            let mut queue = buffer.lock();
            if usb_stop_requested(stop) {
                slots[index].mark_completed();
                break;
            }
            let vendor_allowed = if let Some(gate) = vendor_rate.as_mut() {
                match gate.observe(endpoint, &slots[index], status, completed, &mut scratch) {
                    Ok(allowed) => allowed,
                    Err(error) => {
                        // take_completion consumed this callback. Retire its
                        // in-flight ownership before cancellation can drain.
                        drop(queue);
                        slots[index].mark_completed();
                        return Err(error);
                    }
                }
            } else {
                true
            };
            let capture_allowed = vendor_allowed
                && feedforward.as_ref().map_or(true, |pool| {
                    pool.accepts_capture_transfer(completed, slots[index].submitted_at)
                })
                && companion
                    .as_ref()
                    .map_or(true, |pool| pool.accepts_capture(completed));
            let captured_before = companion.as_ref().map(|_| queue.stats().captured_frames);
            let lock_pending = lock_delay.pending();
            let host_allowed = if !lock_pending && capture_allowed {
                if let Some(gate) = host_rate.as_mut() {
                    match gate.observe(endpoint, &slots[index], status, completed, &mut scratch) {
                        Ok(allowed) => allowed,
                        Err(error) => {
                            drop(queue);
                            slots[index].mark_completed();
                            return Err(error);
                        }
                    }
                } else {
                    true
                }
            } else {
                host_rate.is_none()
            };
            let result = if lock_pending {
                let timing_allowed = capture_allowed
                    && slots[index].submitted_at.is_some_and(|submitted| {
                        feedforward
                            .as_ref()
                            .map_or(true, |pool| pool.accepts_capture(submitted))
                            && companion
                                .as_ref()
                                .map_or(true, |pool| pool.accepts_capture(submitted))
                    });
                let (stats, result) = discard_lock_delay_capture(
                    &slots[index],
                    status,
                    &mut scratch,
                    endpoint.format.bytes_per_frame(),
                    endpoint.service_us,
                    timing_allowed,
                    &mut lock_delay,
                );
                queue.merge_stats(stats);
                result
            } else if capture_allowed && host_allowed {
                ingest_slot(&slots[index], status, &mut queue, &mut scratch)
            } else {
                let (stats, result) = discard_unprimed_capture(
                    &slots[index],
                    status,
                    &mut scratch,
                    endpoint.format.bytes_per_frame(),
                );
                queue.merge_stats(stats);
                result
            };
            let captured_input = capture_allowed
                && host_allowed
                && !lock_pending
                && captured_before.is_some_and(|before| queue.stats().captured_frames > before);
            drop(queue);
            slots[index].mark_completed();
            result?;
            if captured_input {
                latest_input = Some(latest_input.map_or(completed, |latest| latest.max(completed)));
            }
            if !usb_stop_requested(stop) {
                slots[index]
                    .submit_capture(
                        &owner.claimed().handle,
                        endpoint.address,
                        endpoint.packet_bytes,
                        None,
                    )
                    .map_err(|e| {
                        if crate::error::is_device_gone(&e) {
                            Error::DeviceLost
                        } else {
                            Error::Transfer(e)
                        }
                    })?;
                order.push_back(index);
            }
        }
        if let Some(gate) = host_rate.as_ref() {
            gate.check(Instant::now())?;
            if !announced && gate.qualified() {
                let _ = ready.send(Ok(()));
                announced = true;
            }
        }
        if let Some(gate) = vendor_rate.as_ref() {
            gate.check(Instant::now())?;
            if !announced && gate.qualified {
                let _ = ready.send(Ok(()));
                announced = true;
            }
        }
        if let Some(pool) = companion.as_ref() {
            if latest_input.unwrap_or(input_started).elapsed() >= pool.deadline {
                return Err(Error::Transfer(
                    "vendor capture IN cadence deadline missed".into(),
                ));
            }
            if !announced && pool.primed() && latest_input.is_some() {
                let _ = ready.send(Ok(()));
                announced = true;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
pub(super) mod tests {
    #[test]
    fn uac1_topology_resolves_shared_inputs_and_rejects_ambiguity() {
        use super::*;
        let input = [12, 0x24, 2, 1, 0, 0, 0, 2, 3, 0, 0, 0];
        let feature = [7, 0x24, 6, 2, 1, 0, 0];
        let selector = [8, 0x24, 5, 3, 2, 1, 2, 0];
        let descriptors: Vec<&[u8]> = vec![&input, &feature, &selector];
        let mut resolver = Uac1ClusterResolver::new(&descriptors, 2);
        assert!(resolver.resolve(3, 0).is_ok());
        assert!(resolver.resolve(3, 0).is_ok());
        let duplicates: Vec<&[u8]> = vec![&input, &input, &selector];
        assert!(Uac1ClusterResolver::new(&duplicates, 2)
            .resolve(3, 0)
            .is_err());
        let cycle = [7, 0x24, 6, 2, 2, 0, 0];
        let cyclic: Vec<&[u8]> = vec![&cycle];
        assert!(Uac1ClusterResolver::new(&cyclic, 2).resolve(2, 0).is_err());
    }
    use super::*;
    #[test]
    fn vendor_capture_preserves_fixed_packed_pcm_and_unnamed_channel_order() {
        for channels in [8u16, 12] {
            let endpoint = vendor_pcm::VendorEndpoint {
                address: 0x82,
                interval: 1,
                service_us: 125,
                max_packet_bytes: usize::from(channels) * 3 * 7,
                channels,
                subslot_bytes: 3,
            };
            let profile = vendor_pcm::VendorPcm {
                vendor_id: 0x1686,
                product_id: 0xf00c,
                configuration_number: 1,
                interface_number: 0,
                alt_setting: 1,
                input_interface_number: 0,
                input_alt_setting: 1,
                requires_output_for_capture: false,
                input_carries_pcm: true,
                card_interface: None,
                rates: &[48_000],
                rate_control: false,
                speed: Speed::High,
                output: vendor_pcm::VendorEndpoint {
                    address: 1,
                    ..endpoint
                },
                input: endpoint,
            };
            let capture = vendor_capture_endpoint(1, profile, profile.rates[0]).unwrap();
            assert_eq!(capture.format.sample_rate(), 48_000);
            assert_eq!(capture.format.valid_bits(), 24);
            assert_eq!(capture.format.subslot_bytes(), 3);
            assert_eq!(capture.format.channels(), channels);
            assert_eq!(capture.format.bytes_per_frame(), usize::from(channels) * 3);
            assert!(capture
                .format
                .channel_map()
                .positions()
                .iter()
                .enumerate()
                .all(|(index, position)| *position
                    == crate::capture::ChannelPosition::Unspecified {
                        index: index as u16
                    }));
            assert_eq!(capture.control, capture.interface);
            assert!(capture.control_descriptors.is_empty());
            assert!(!capture.sampling_control);
            assert!(capture.fixed_rate);
        }
    }

    pub(super) fn roland_capture_profile() -> vendor_pcm::VendorPcm {
        let output = vendor_pcm::VendorEndpoint {
            address: 0x05,
            interval: 1,
            service_us: 125,
            max_packet_bytes: 7 * 4 * 4,
            channels: 4,
            subslot_bytes: 4,
        };
        vendor_pcm::VendorPcm {
            vendor_id: 0x0582,
            product_id: 0x012f,
            configuration_number: 1,
            interface_number: 0,
            alt_setting: 1,
            input_interface_number: 1,
            input_alt_setting: 1,
            requires_output_for_capture: true,
            input_carries_pcm: true,
            card_interface: None,
            rates: &[44_100],
            rate_control: false,
            speed: Speed::High,
            output,
            input: vendor_pcm::VendorEndpoint {
                address: 0x85,
                ..output
            },
        }
    }
    #[test]
    fn timing_only_vendor_input_is_never_a_capture_candidate() {
        let mut profile = roland_capture_profile();
        profile.input_carries_pcm = false;
        assert!(require_vendor_capture_pcm(&profile)
            .unwrap_err()
            .contains("capture is unsupported"));
        assert!(vendor_capture_candidates(1, profile, profile.rates[0])
            .unwrap()
            .is_empty());
        assert!(vendor_capture_endpoint(1, profile, profile.rates[0]).is_err());
    }

    #[test]
    fn ordinary_vendor_input_remains_capture_pcm_at_its_fixed_rate() {
        let profile = roland_capture_profile();
        assert!(require_vendor_capture_pcm(&profile).is_ok());
        assert_eq!(
            vendor_capture_candidates(1, profile, profile.rates[0])
                .unwrap()
                .len(),
            1
        );
        assert!(vendor_capture_candidates(1, profile, 48_000)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn roland_capture_requires_exact_pair_and_preserves_separate_input_format() {
        let profile = roland_capture_profile();
        assert!(profile.claims_match(&[0, 1]));
        assert!(profile.claims_match(&[1, 0]));
        for claims in [&[1][..], &[0][..], &[0, 1, 1][..], &[0, 1, 2][..]] {
            assert!(!profile.claims_match(claims));
        }
        let endpoint = vendor_capture_endpoint(1, profile, profile.rates[0]).unwrap();
        assert_eq!(
            (endpoint.interface, endpoint.alternate, endpoint.address),
            (1, 1, 0x85)
        );
        assert_eq!(
            (
                endpoint.format.sample_rate(),
                endpoint.format.valid_bits(),
                endpoint.format.subslot_bytes()
            ),
            (44_100, 32, 4)
        );
        assert!(endpoint.control_descriptors.is_empty());
        assert!(!endpoint.sampling_control);
    }
    fn programmed_capture_endpoint() -> CaptureEndpoint {
        let mut profile = roland_capture_profile();
        profile.vendor_id = 0x2b73;
        profile.product_id = 0x001a;
        profile.rates = &[44_100, 48_000, 96_000];
        profile.rate_control = true;
        profile.requires_output_for_capture = false;
        profile.output.service_us = 1_000;
        profile.output.max_packet_bytes = 128 * 16;
        profile.input.service_us = 1_000;
        profile.input.max_packet_bytes = 128 * 16;
        vendor_capture_endpoint(1, profile, 48_000).unwrap()
    }
    // CAP-1 reporting: a duplex capture claims a verified rate only after
    // its configuration proved one.
    #[test]
    fn an_unconfigured_duplex_capture_reports_an_unverified_rate() {
        let attachment = duplex::Attachment::new(programmed_capture_endpoint(), false, 32).unwrap();
        assert!(!attachment.rate_verified());
        assert!(
            !attachment
                .reader(Arc::new(AtomicBool::new(false)))
                .rate_verified
        );
    }
    #[test]
    fn isolated_capture_waits_for_each_callback_without_stopping_pair() {
        let endpoint = programmed_capture_endpoint();
        let attachment = Arc::new(duplex::Attachment::new(endpoint, false, 32).unwrap());
        let stop = Arc::new(AtomicBool::new(false));
        let mut reader = attachment.reader(stop.clone());
        let mut pool = duplex::InputPool::new(attachment.clone()).unwrap();
        pool.test_allow_isolation();
        assert!(pool.slots.len() >= 2);
        assert!(pool.isolate_status_failure(
            reader.endpoint.control,
            Error::Transfer("capture fault".into())
        ));
        // These slots simulate callbacks already outstanding when cancellation
        // was requested; no native transfer was submitted by this test.
        for slot in &mut pool.slots[..2] {
            slot.in_flight = true;
            unsafe { &(*slot.user_data).completion }.reset();
        }
        let completion = unsafe { &(*pool.slots[0].user_data).completion };
        *completion.status.lock().unwrap() = Some(LIBUSB_TRANSFER_CANCELLED);
        completion.publish_for_test();
        pool.poll_retirement().unwrap();
        assert!(!reader
            .capture_retired
            .as_ref()
            .unwrap()
            .load(Ordering::Acquire));
        assert!(!reader.retired.as_ref().unwrap().load(Ordering::Acquire));
        assert!(!stop.load(Ordering::Acquire));
        let completion = unsafe { &(*pool.slots[1].user_data).completion };
        *completion.status.lock().unwrap() = Some(LIBUSB_TRANSFER_CANCELLED);
        completion.publish_for_test();
        pool.poll_retirement().unwrap();
        assert!(reader
            .capture_retired
            .as_ref()
            .unwrap()
            .load(Ordering::Acquire));
        assert!(!reader.retired.as_ref().unwrap().load(Ordering::Acquire));
        reader.stop().unwrap();
        assert!(!stop.load(Ordering::Acquire));
    }

    #[test]
    fn programmed_capture_uses_requested_rate_without_a_companion() {
        let endpoint = programmed_capture_endpoint();
        assert_eq!(endpoint.format.sample_rate(), 48_000);
        assert!(!endpoint.fixed_rate);
        assert!(NominalCapturePool::for_capture(&endpoint, None)
            .unwrap()
            .is_none());
        let profile = endpoint.vendor_pcm.unwrap();
        assert_eq!(
            vendor_capture_candidates(1, profile, 96_000).unwrap()[0]
                .format
                .sample_rate(),
            96_000
        );
        assert!(vendor_capture_candidates(1, profile, 88_200)
            .unwrap()
            .is_empty());
    }
    #[test]
    fn programmed_capture_keeps_the_complete_proof_window_unpublished() {
        let endpoint = programmed_capture_endpoint();
        let geometry = IsoQueueGeometry::for_stream(1_000, 8, 4);
        let mut gate = VendorCaptureRateGate::new(&endpoint, geometry);
        gate.pattern = vec![0];
        let slot = completed_slot(0, &[0; 48 * 16]);
        let mut scratch = [CapturePacket {
            requested_bytes: 0,
            actual_bytes: 0,
            succeeded: false,
        }];
        let start = gate.started;
        for millis in 1..=100 {
            assert!(!gate
                .observe(
                    &endpoint,
                    &slot,
                    LIBUSB_TRANSFER_COMPLETED,
                    start + Duration::from_millis(millis),
                    &mut scratch
                )
                .unwrap());
        }
        assert!(gate.qualified);
        assert!(gate
            .observe(
                &endpoint,
                &slot,
                LIBUSB_TRANSFER_COMPLETED,
                start + Duration::from_millis(101),
                &mut scratch
            )
            .unwrap());
        assert!(gate.check(start + Duration::from_millis(601)).is_err());
    }
    #[test]
    fn programmed_capture_requires_a_contiguous_whole_frame_window() {
        let endpoint = programmed_capture_endpoint();
        let geometry = IsoQueueGeometry::for_stream(1_000, 8, 4);
        let mut gate = VendorCaptureRateGate::new(&endpoint, geometry);
        gate.pattern = vec![0];
        let mut slot = completed_slot(0, &[0; 48 * 16]);
        let mut scratch = [CapturePacket {
            requested_bytes: 0,
            actual_bytes: 0,
            succeeded: false,
        }];
        let start = gate.started;
        for millis in 1..50 {
            assert!(!gate
                .observe(
                    &endpoint,
                    &slot,
                    LIBUSB_TRANSFER_COMPLETED,
                    start + Duration::from_millis(millis),
                    &mut scratch
                )
                .unwrap());
        }
        unsafe {
            (*slot.transfer.as_mut().iso_packet_desc.as_mut_ptr()).actual_length -= 1;
        }
        assert!(!gate
            .observe(
                &endpoint,
                &slot,
                LIBUSB_TRANSFER_COMPLETED,
                start + Duration::from_millis(50),
                &mut scratch
            )
            .unwrap());
        unsafe {
            (*slot.transfer.as_mut().iso_packet_desc.as_mut_ptr()).actual_length += 1;
        }
        for millis in 51..=150 {
            assert!(!gate
                .observe(
                    &endpoint,
                    &slot,
                    LIBUSB_TRANSFER_COMPLETED,
                    start + Duration::from_millis(millis),
                    &mut scratch
                )
                .unwrap());
        }
        assert!(gate.qualified);
        assert!(gate
            .observe(
                &endpoint,
                &slot,
                LIBUSB_TRANSFER_COMPLETED,
                start + Duration::from_millis(151),
                &mut scratch
            )
            .unwrap());
    }

    #[test]
    fn programmed_capture_stops_after_two_invalid_windows_or_startup_expiry() {
        let endpoint = programmed_capture_endpoint();
        let geometry = IsoQueueGeometry::for_stream(1_000, 8, 4);
        let mut gate = VendorCaptureRateGate::new(&endpoint, geometry);
        gate.pattern = vec![0];
        let slot = completed_slot(0, &[0; 44 * 16]);
        let mut scratch = [CapturePacket {
            requested_bytes: 0,
            actual_bytes: 0,
            succeeded: false,
        }];
        let start = gate.started;
        for millis in 1..200 {
            assert!(!gate
                .observe(
                    &endpoint,
                    &slot,
                    LIBUSB_TRANSFER_COMPLETED,
                    start + Duration::from_millis(millis),
                    &mut scratch
                )
                .unwrap());
        }
        assert!(gate
            .observe(
                &endpoint,
                &slot,
                LIBUSB_TRANSFER_COMPLETED,
                start + Duration::from_millis(200),
                &mut scratch
            )
            .is_err());
        let fresh = VendorCaptureRateGate::new(&endpoint, geometry);
        assert!(fresh.check(fresh.started + fresh.startup).is_err());
    }

    #[test]
    fn companion_input_progress_requires_accepted_whole_frames() {
        let endpoint = vendor_capture_endpoint(1, roland_capture_profile(), 44_100).unwrap();
        let mut buffer = CaptureBuffer::new(endpoint.format, 8).unwrap();
        let mut slot = completed_slot(0, &[0; 16]);
        let mut scratch = [CapturePacket {
            requested_bytes: 0,
            actual_bytes: 0,
            succeeded: false,
        }];
        for actual_bytes in [17, 15, 0] {
            unsafe {
                (*slot.transfer.as_mut().iso_packet_desc.as_mut_ptr()).actual_length = actual_bytes;
            }
            let before = buffer.stats().captured_frames;
            ingest_slot(&slot, LIBUSB_TRANSFER_COMPLETED, &mut buffer, &mut scratch).unwrap();
            assert_eq!(buffer.stats().captured_frames, before);
        }
        unsafe {
            (*slot.transfer.as_mut().iso_packet_desc.as_mut_ptr()).actual_length = 16;
        }
        ingest_slot(&slot, LIBUSB_TRANSFER_COMPLETED, &mut buffer, &mut scratch).unwrap();
        assert_eq!(buffer.stats().captured_frames, 1);
    }
    #[test]
    fn companion_capture_gate_requires_verified_monotonic_and_fresh_output() {
        let profile = roland_capture_profile();
        let geometry = IsoQueueGeometry::for_stream(125, 8, 4);
        let mut pool = NominalCapturePool {
            slots: vec![],
            output: capture_sync::CompanionOutput::vendor(&profile),
            scheduler: IsoPacketScheduler::with_geometry(44_100, 16, 125, geometry),
            acceptance: PacketAcceptance::new(44_100, 125, 16),
            first_valid: None,
            latest_valid: None,
            deadline: Duration::from_millis(100),
        };
        let at = Instant::now();
        assert!(!pool.primed());
        assert!(!pool.accepts_capture(at));
        pool.first_valid = Some(at + Duration::from_millis(1));
        pool.latest_valid = pool.first_valid;
        assert!(!pool.accepts_capture(at));
        assert!(pool.accepts_capture(at + Duration::from_millis(2)));
        assert!(!pool.accepts_capture(at + Duration::from_millis(101)));
        pool.latest_valid = Some(at + Duration::from_millis(100));
        assert!(pool.accepts_capture(at + Duration::from_millis(101)));
    }

    use crate::capture::{CaptureState, ChannelPosition};

    fn configuration(protocol: u8) -> Vec<u8> {
        let mut raw = vec![9, 2, 0, 0, 2, 1, 0, 0x80, 50];
        if protocol == 0x20 {
            raw.extend_from_slice(&[8, 11, 0, 2, 1, 0, 0x20, 0]);
        }
        raw.extend_from_slice(&[9, 4, 0, 0, 0, 1, 1, protocol, 0]);
        if protocol == 0 {
            raw.extend_from_slice(&[9, 0x24, 1, 0, 1, 39, 0, 1, 1]);
            raw.extend_from_slice(&[12, 0x24, 2, 1, 1, 2, 0, 2, 3, 0, 0, 0]);
            raw.extend_from_slice(&[9, 0x24, 6, 2, 1, 1, 0, 0, 0]);
            raw.extend_from_slice(&[9, 0x24, 3, 3, 1, 1, 0, 2, 0]);
        } else {
            raw.extend_from_slice(&[9, 0x24, 1, 0, 2, 0, 29, 0, 0]);
            raw.extend_from_slice(&[8, 0x24, 10, 10, 3, 7, 0, 0]);
            raw.extend_from_slice(&[12, 0x24, 3, 3, 1, 1, 0, 1, 10, 0, 0, 0]);
        }
        raw.extend_from_slice(&[9, 4, 1, 0, 0, 1, 2, protocol, 0]);
        raw.extend_from_slice(&[9, 4, 1, 1, 1, 1, 2, protocol, 0]);
        if protocol == 0 {
            raw.extend_from_slice(&[7, 0x24, 1, 3, 1, 1, 0]);
            raw.extend_from_slice(&[11, 0x24, 2, 1, 2, 3, 24, 1, 0x80, 0xbb, 0]);
        } else {
            raw.extend_from_slice(&[16, 0x24, 1, 3, 0, 1, 1, 0, 0, 0, 2, 3, 0, 0, 0, 0]);
            raw.extend_from_slice(&[6, 0x24, 2, 1, 4, 24]);
        }
        raw.extend_from_slice(&[9, 5, 0x81, 5, 0, 2, 1, 0, 0]);
        raw.extend_from_slice(&[7, 0x25, 1, 1, 0, 0, 0]);
        let length = raw.len() as u16;
        raw[2..4].copy_from_slice(&length.to_le_bytes());
        raw
    }

    /// The UAC2 capture endpoint discovery parses from `configuration(0x20)`:
    /// Clock Source 10 on interface 0, bmControls 0b0111 (SAM_FREQ
    /// host-programmable, Clock Validity readable), 48 kHz.
    pub(in crate::transport) fn uac2_capture_endpoint() -> CaptureEndpoint {
        capture_candidates(&configuration(0x20), 1, Speed::Full, 48_000, None)
            .unwrap()
            .remove(0)
    }

    fn superspeed_configuration(protocol: u8, packet: u16, extra: &[u8]) -> Vec<u8> {
        let mut raw = configuration(protocol);
        let endpoint = raw.windows(4).position(|w| w == [9, 5, 0x81, 5]).unwrap();
        raw[endpoint + 4..endpoint + 6].copy_from_slice(&packet.to_le_bytes());
        raw.splice(endpoint + 9..endpoint + 9, extra.iter().copied());
        let length = raw.len() as u16;
        raw[2..4].copy_from_slice(&length.to_le_bytes());
        raw
    }

    fn update_configuration_length(raw: &mut [u8]) {
        let length = raw.len() as u16;
        raw[2..4].copy_from_slice(&length.to_le_bytes());
    }

    // CLK-4: Linux runs its per-alternate rate rules for every audioformat
    // its UAC2 RANGE parser builds, capture included
    // (references/linux/sound/usb/format.c:421-480, the PreSonus Studio rows
    // at 450-461 with s1810c_valid_sample_rate at 278-305, Focusrite at
    // 463-466). Alternate 2 of a Studio 1810c carries only 88.2/96 kHz, so
    // it is not selected for 48 kHz; the rule is SourceBacked, and a clock
    // whose RANGE is continuous (RES = 1) builds no table, so no rule applies
    // (format.c:436-446).
    #[test]
    fn a_capture_alternate_a_rate_rule_excludes_is_not_selected_for_that_rate() {
        let mut raw = configuration(0x20);
        let alternate = raw.windows(4).position(|w| w == [9, 4, 1, 1]).unwrap();
        raw[alternate + 3] = 2;
        // Room for 88.2 kHz: a 1023-byte full-speed packet.
        let endpoint = raw.windows(4).position(|w| w == [9, 5, 0x81, 5]).unwrap();
        raw[endpoint + 4..endpoint + 6].copy_from_slice(&1023u16.to_le_bytes());
        let presonus = Some((0x194f, 0x010c));
        let discrete = |_: &CaptureEndpoint| {
            vec![SamplingFrequencySubrange {
                min: 44_100,
                max: 96_000,
                res: 0,
            }]
        };
        let found = |rate| capture_candidates(&raw, 1, Speed::Full, rate, presonus).unwrap();
        assert_eq!(found(48_000).len(), 1, "the descriptors alone offer it");

        let mut candidates = found(48_000);
        retain_capture_alternate_rates(&mut candidates, &raw, presonus, 48_000, true, discrete);
        assert!(candidates.is_empty(), "alternate 2 does not carry 48 kHz");

        let mut candidates = found(88_200);
        assert_eq!(candidates.len(), 1);
        retain_capture_alternate_rates(&mut candidates, &raw, presonus, 88_200, true, discrete);
        assert_eq!(candidates.len(), 1, "alternate 2 carries 88.2 kHz");

        // Default policy: unchanged.
        let mut candidates = found(48_000);
        retain_capture_alternate_rates(&mut candidates, &raw, presonus, 48_000, false, |_| {
            panic!("no clock read without a rule")
        });
        assert_eq!(candidates.len(), 1);

        // Another device: no rule, no clock read.
        let mut candidates = found(48_000);
        retain_capture_alternate_rates(
            &mut candidates,
            &raw,
            Some((0x1209, 1)),
            48_000,
            true,
            |_| panic!("no clock read without a rule"),
        );
        assert_eq!(candidates.len(), 1);

        // A continuous clock RANGE: Linux applies no rule.
        let mut candidates = found(48_000);
        retain_capture_alternate_rates(&mut candidates, &raw, presonus, 48_000, true, |_| {
            vec![SamplingFrequencySubrange {
                min: 44_100,
                max: 192_000,
                res: 1,
            }]
        });
        assert_eq!(candidates.len(), 1);
    }

    // The Focusrite rule reads the alternate's own descriptors: alt 1 of a
    // VAL_ALT device with several alternates carries 44.1/48 kHz only
    // (format.c:393-406).
    #[test]
    fn a_focusrite_capture_alternate_follows_its_alternate_number() {
        let mut raw = configuration(0x20);
        // AS_GENERAL bmControls: Valid Alternate Settings readable (D3..2 = 0b01).
        let general = raw.windows(3).position(|w| w == [16, 0x24, 1]).unwrap();
        raw[general + 4] = 0x04;
        // A second streaming alternate on the same interface.
        let alt1 = raw.windows(4).position(|w| w == [9, 4, 1, 1]).unwrap();
        let block = raw[alt1..].to_vec();
        raw.extend_from_slice(&block);
        let alt2 = raw.len() - block.len();
        raw[alt2 + 3] = 2;
        update_configuration_length(&mut raw);
        let focusrite = Some((0x1235, 0x8211));
        let all = |rate| capture_candidates(&raw, 1, Speed::Full, rate, focusrite).unwrap();
        let alternates = |candidates: &[CaptureEndpoint]| {
            candidates.iter().map(|c| c.alternate).collect::<Vec<_>>()
        };
        let discrete = |_: &CaptureEndpoint| {
            vec![SamplingFrequencySubrange {
                min: 48_000,
                max: 48_000,
                res: 0,
            }]
        };
        assert_eq!(alternates(&all(48_000)), vec![1, 2]);
        let mut candidates = all(48_000);
        retain_capture_alternate_rates(&mut candidates, &raw, focusrite, 48_000, true, discrete);
        assert_eq!(alternates(&candidates), vec![1]);
    }

    // DESC2-2: Focusrite's Format Type I carries a 4-byte maximum rate after
    // the standard 6 bytes (bLength == 10, format.c:328-329, 368-369), and
    // Linux needs only bLength >= 6 (stream.c:823-829), so these capture
    // alternates are candidates and R2's max-rate rule chooses among them:
    // without VAL_ALT the rates fall through from the maximum
    // (format.c:373-389), with it only the top pair is carried
    // (focusrite_rate_pair, format.c:370-371).
    #[test]
    fn a_focusrite_capture_alternate_with_the_max_rate_extension_follows_its_max_rate() {
        let build = |val_alt: bool| {
            let mut raw = configuration(0x20);
            let general = raw.windows(3).position(|w| w == [16, 0x24, 1]).unwrap();
            if val_alt {
                raw[general + 4] = 0x04;
            }
            let format = raw
                .windows(6)
                .position(|w| w == [6, 0x24, 2, 1, 4, 24])
                .unwrap();
            raw.splice(
                format..format + 6,
                [10, 0x24, 2, 1, 4, 24, 0x80, 0xbb, 0x00, 0x00],
            );
            let endpoint = raw.windows(4).position(|w| w == [9, 5, 0x81, 5]).unwrap();
            raw[endpoint + 4..endpoint + 6].copy_from_slice(&1023u16.to_le_bytes());
            let alt1 = raw.windows(4).position(|w| w == [9, 4, 1, 1]).unwrap();
            let block = raw[alt1..].to_vec();
            raw.extend_from_slice(&block);
            let alt2 = raw.len() - block.len();
            raw[alt2 + 3] = 2;
            // Alternate 2's maximum rate: 96 kHz.
            let max = alt2
                + block
                    .windows(4)
                    .position(|w| w == [10, 0x24, 2, 1])
                    .unwrap()
                + 6;
            raw[max..max + 4].copy_from_slice(&96_000u32.to_le_bytes());
            update_configuration_length(&mut raw);
            raw
        };
        let focusrite = Some((0x1235, 0x8211));
        let discrete = |_: &CaptureEndpoint| {
            vec![SamplingFrequencySubrange {
                min: 44_100,
                max: 96_000,
                res: 0,
            }]
        };
        let alternates = |candidates: &[CaptureEndpoint]| {
            candidates.iter().map(|c| c.alternate).collect::<Vec<_>>()
        };
        for (val_alt, at_48k, at_96k) in [(false, vec![1, 2], vec![2]), (true, vec![1], vec![2])] {
            let raw = build(val_alt);
            for (rate, expected) in [(48_000, at_48k), (96_000, at_96k)] {
                let mut candidates =
                    capture_candidates(&raw, 1, Speed::Full, rate, focusrite).unwrap();
                assert_eq!(alternates(&candidates), vec![1, 2], "{val_alt} {rate}");
                retain_capture_alternate_rates(
                    &mut candidates,
                    &raw,
                    focusrite,
                    rate,
                    true,
                    discrete,
                );
                assert_eq!(alternates(&candidates), expected, "{val_alt} {rate}");
            }
        }
        // The extension does not change the parsed format.
        let raw = build(false);
        let candidate = capture_candidates(&raw, 1, Speed::Full, 48_000, None)
            .unwrap()
            .remove(0);
        assert_eq!(
            (
                candidate.format.subslot_bytes(),
                candidate.format.valid_bits()
            ),
            (4, 24)
        );
    }

    fn adaptive_uac2_configuration() -> Vec<u8> {
        let mut raw = configuration(0x20);
        let alternate = raw.windows(4).position(|w| w == [9, 4, 1, 1]).unwrap();
        raw[alternate + 4] = 2;
        let data = raw.windows(4).position(|w| w == [9, 5, 0x81, 5]).unwrap();
        raw.splice(data..data + 9, [7, 5, 0x81, 0x09, 0, 2, 1]);
        let cs = data + 7;
        raw.splice(cs..cs + 7, [8, 0x25, 1, 0, 0, 0, 0, 0]);
        raw.extend_from_slice(&[7, 5, 0x01, 0x11, 3, 0, 1]);
        update_configuration_length(&mut raw);
        raw
    }

    fn adaptive_uac1_configuration(refresh: u8) -> Vec<u8> {
        let mut raw = configuration(0);
        let alternate = raw.windows(4).position(|w| w == [9, 4, 1, 1]).unwrap();
        raw[alternate + 4] = 2;
        let data = raw.windows(4).position(|w| w == [9, 5, 0x81, 5]).unwrap();
        raw[data + 3] = 0x09;
        raw[data + 8] = 1;
        raw.extend_from_slice(&[9, 5, 1, 0x01, 3, 0, 1, refresh, 0]);
        update_configuration_length(&mut raw);
        raw
    }

    #[test]
    fn adaptive_uac1_discovery_reproof_and_capture_gate_require_timing() {
        let raw = adaptive_uac1_configuration(4);
        let endpoint = capture_candidates(&raw, 1, Speed::Full, 48_000, None)
            .unwrap()
            .remove(0);
        assert_eq!(endpoint.feedforward().unwrap().refresh, Some(4));
        assert!(reprove_standard_capture(&raw, Speed::Full, &endpoint).is_ok());
        let interfaces = raw_interfaces(&raw).unwrap();
        let interface = interfaces.last().unwrap();
        let input = interface
            .descriptors
            .iter()
            .position(|d| d[1] == 5 && d[2] == 0x81)
            .unwrap();
        assert!(standard_capture_feedforward(interface, input, Speed::Full, true).is_err());
        let mut changed = raw.clone();
        let refresh = changed.len() - 2;
        changed[refresh] = 5;
        assert!(reprove_standard_capture(&changed, Speed::Full, &endpoint).is_err());
        for invalid_refresh in [0, 10] {
            assert!(capture_candidates(
                &adaptive_uac1_configuration(invalid_refresh),
                1,
                Speed::Full,
                48_000,
                None
            )
            .unwrap()
            .is_empty());
        }
        let mut pool = FeedforwardPool::for_endpoint(&endpoint).unwrap().unwrap();
        let at = Instant::now();
        assert!(!pool.primed());
        pool.first_valid_send = Some(at);
        assert!(!pool.accepts_capture_transfer(at, Some(at - Duration::from_millis(1))));
        assert!(pool.accepts_capture_transfer(at, Some(at)));
    }

    /// Insert `extra` padding bytes at the end of the first descriptor that
    /// starts with `prefix`, growing its bLength.
    fn pad_descriptor(raw: &mut Vec<u8>, prefix: &[u8], extra: usize) {
        let at = raw.windows(prefix.len()).position(|w| w == prefix).unwrap();
        let end = at + usize::from(raw[at]);
        raw.splice(end..end, std::iter::repeat_n(0xee, extra));
        raw[at] += extra as u8;
        update_configuration_length(raw);
    }

    // DESC2-5: the Creative VF0420/VF0470 Live Cams "report 16 kHz instead of
    // 8kHz" (format.c:244-248); under SourceBacked their 16 kHz alternate is
    // an 8 kHz capture candidate.
    #[test]
    fn a_creative_live_cam_16k_alternate_captures_at_8k_under_source_backed() {
        use crate::{DacConfig, DeviceInfo, QuirkPolicy};
        let context = super::super::context::SessionContext::unregistered();
        let _entered = context.enter();
        let mut raw = configuration(0);
        let at = raw
            .windows(11)
            .position(|w| w == [11, 0x24, 2, 1, 2, 3, 24, 1, 0x80, 0xbb, 0])
            .unwrap();
        raw[at + 8..at + 11].copy_from_slice(&16_000u32.to_le_bytes()[..3]);
        let creative = Some((0x041e, 0x4064));
        let count = |rate| {
            capture_candidates(&raw, 1, Speed::Full, rate, creative)
                .unwrap()
                .len()
        };
        assert_eq!((count(16_000), count(8_000)), (1, 0));
        crate::settings::install(crate::settings::Settings::for_device(
            DacConfig {
                quirk_policy: QuirkPolicy::SourceBacked,
                ..DacConfig::default()
            },
            &DeviceInfo::new(0x041e, 0x4064, "Live! Cam"),
        ));
        assert_eq!((count(16_000), count(8_000)), (0, 1));
        let endpoint = capture_candidates(&raw, 1, Speed::Full, 8_000, creative)
            .unwrap()
            .remove(0);
        assert_eq!(endpoint.format.sample_rate(), 8_000);
    }

    // DESC-9 / CAP-5: Linux checks only minimum lengths for the UAC1
    // AS_GENERAL (`as->bLength < sizeof(*as)`, stream.c:743-748), the Format
    // Type (`fmt->bLength < 8`, stream.c:823-829) and the rate table
    // (`fmt[0] < offset + 1 + 3 * n`, format.c:211), so trailing bytes do not
    // drop a capture alternate.
    #[test]
    fn padded_uac1_capture_descriptors_are_minimum_lengths() {
        for (prefix, extra) in [(&[7u8, 0x24, 1, 3][..], 1), (&[11u8, 0x24, 2, 1][..], 2)] {
            let mut raw = configuration(0);
            pad_descriptor(&mut raw, prefix, extra);
            let endpoints = capture_candidates(&raw, 1, Speed::Full, 48_000, None).unwrap();
            assert_eq!(endpoints.len(), 1, "{prefix:?} + {extra}");
            assert!(reprove_standard_capture(&raw, Speed::Full, &endpoints[0]).is_ok());
        }
        // A continuous table (bSamFreqType 0) needs 14 bytes; 15 is fine.
        let mut raw = configuration(0);
        let at = raw.windows(4).position(|w| w == [11, 0x24, 2, 1]).unwrap();
        raw.splice(
            at..at + 11,
            [
                15, 0x24, 2, 1, 2, 3, 24, 0, 0x44, 0xac, 0, 0x80, 0xbb, 0, 0xee,
            ],
        );
        update_configuration_length(&mut raw);
        let endpoints = capture_candidates(&raw, 1, Speed::Full, 48_000, None).unwrap();
        assert_eq!(endpoints.len(), 1);
    }

    // DESC-9 / CAP-5: Linux's UAC1 terminal lookup is optional (stream.c:
    // 753-759) and UAC2 takes any Input or Output Terminal with the linked ID
    // (stream.c:789-805); neither checks wTerminalType.
    #[test]
    fn capture_terminal_type_is_not_required() {
        // UAC1: an Output Terminal of another type, and no terminal at all.
        let mut raw = configuration(0);
        let at = raw
            .windows(9)
            .position(|w| w == [9, 0x24, 3, 3, 1, 1, 0, 2, 0])
            .unwrap();
        raw[at + 4] = 0x02;
        raw[at + 5] = 0x06;
        assert_eq!(
            capture_candidates(&raw, 1, Speed::Full, 48_000, None)
                .unwrap()
                .len(),
            1
        );
        raw[at + 3] = 9;
        assert_eq!(
            capture_candidates(&raw, 1, Speed::Full, 48_000, None)
                .unwrap()
                .len(),
            1
        );
        // UAC2: an Output Terminal of another type.
        let mut raw = configuration(0x20);
        let at = raw
            .windows(6)
            .position(|w| w == [12, 0x24, 3, 3, 1, 1])
            .unwrap();
        raw[at + 4] = 0x02;
        raw[at + 5] = 0x06;
        assert_eq!(
            capture_candidates(&raw, 1, Speed::Full, 48_000, None)
                .unwrap()
                .len(),
            1
        );
        // UAC2 with no terminal of that ID at all is still refused (Linux:
        // "bogus bTerminalLink", stream.c:803-806).
        raw[at + 3] = 9;
        assert!(capture_candidates(&raw, 1, Speed::Full, 48_000, None)
            .unwrap()
            .is_empty());
    }

    // FMT-5 / DESC-9: a UAC2 capture alternate whose bmChannelConfig has more
    // bits than channels, or a reserved bit, is still offered, labelled as
    // Linux's convert_chmap labels it (stream.c:303-317).
    #[test]
    fn an_over_populated_capture_mask_is_truncated_not_dropped() {
        use crate::capture::ChannelPosition::*;
        let mut raw = configuration(0x20);
        let general = raw
            .windows(11)
            .position(|w| w == [16, 0x24, 1, 3, 0, 1, 1, 0, 0, 0, 2])
            .unwrap();
        raw[general + 11..general + 15].copy_from_slice(&0x4000_003fu32.to_le_bytes());
        let endpoints = capture_candidates(&raw, 1, Speed::Full, 48_000, None).unwrap();
        assert_eq!(endpoints.len(), 1);
        assert_eq!(
            endpoints[0].format.channel_map().positions(),
            &[FrontLeft, FrontRight]
        );
    }

    // DESC-12: an AudioStreaming interface with an unknown protocol byte is
    // parsed as UAC1, as Linux assumes v1 (stream.c:1178-1184).
    #[test]
    fn an_unknown_streaming_protocol_captures_as_uac1() {
        let mut raw = configuration(0);
        for alternate in [0u8, 1] {
            let at = raw
                .windows(8)
                .position(|w| w == [9, 4, 1, alternate, alternate, 1, 2, 0])
                .unwrap();
            raw[at + 7] = 0x10;
        }
        let interfaces = raw_interfaces(&raw).unwrap();
        assert_eq!(interfaces.last().unwrap().protocol, 0);
        let endpoints = capture_candidates(&raw, 1, Speed::Full, 48_000, None).unwrap();
        assert_eq!(endpoints.len(), 1);
        assert_eq!(endpoints[0].protocol, 0);
        assert!(reprove_standard_capture(&raw, Speed::Full, &endpoints[0]).is_ok());
    }

    /// The base configuration with its only IN endpoint marked Adaptive
    /// (bmAttributes 0x09) and no sync OUT pipe.
    fn sole_adaptive_configuration(protocol: u8) -> Vec<u8> {
        let mut raw = configuration(protocol);
        let data = raw.windows(4).position(|w| w == [9, 5, 0x81, 5]).unwrap();
        raw[data + 3] = 0x09;
        raw
    }

    // CAP-2: ALSA gives an adaptive IN that is its alternate's only endpoint
    // no sync endpoint and streams it (references/linux/sound/usb/pcm.c:
    // 356-364, snd_usb_audioformat_set_sync_ep: `bNumEndpoints < 2` returns
    // 0). UAC1 §3.7.2.2 expects a sync OUT pipe (uac1_audio10.txt:1458-1459),
    // so such a device is non-compliant, but it records on Linux.
    #[test]
    fn a_sole_adaptive_in_endpoint_is_a_capture_candidate() {
        for protocol in [0, 0x20] {
            let raw = sole_adaptive_configuration(protocol);
            let interfaces = raw_interfaces(&raw).unwrap();
            let interface = interfaces.last().unwrap();
            assert_eq!(interface.declared_endpoints, 1);
            assert!(claimable_capture_input(interface, Speed::Full));
            let input = interface
                .descriptors
                .iter()
                .position(|d| d[1] == 5 && d[2] == 0x81)
                .unwrap();
            // No rate pipe is needed, so disabled feedforward does not matter.
            assert_eq!(
                standard_capture_feedforward(interface, input, Speed::Full, true),
                Ok(None)
            );
            let mut endpoints = capture_candidates(&raw, 1, Speed::Full, 48_000, None).unwrap();
            assert_eq!(endpoints.len(), 1, "protocol {protocol:#x}");
            let endpoint = endpoints.remove(0);
            assert!(endpoint.feedforward().is_none());
            assert!(reprove_standard_capture(&raw, Speed::Full, &endpoint).is_ok());
            // A single fixed rate with a rate control: the ordinary SET path.
            assert!(!endpoint.requires_host_rate_proof());
        }
    }

    // The ruling for CAP-2: a sole adaptive UAC1 IN without a rate control and
    // with several rates is host-paced capture like one with a rate pipe, so
    // the live rate proof admits it before any frame is published.
    #[test]
    fn a_variable_sole_adaptive_uac1_in_needs_the_live_rate_proof() {
        let mut raw = sole_adaptive_configuration(0);
        let format = raw.windows(4).position(|w| w == [11, 0x24, 2, 1]).unwrap();
        raw.splice(
            format..format + 11,
            [14, 0x24, 2, 1, 2, 3, 24, 2, 0x80, 0xbb, 0, 0x44, 0xac, 0],
        );
        let control = raw.windows(3).position(|w| w == [7, 0x25, 1]).unwrap();
        raw[control + 3] = 0;
        update_configuration_length(&mut raw);
        for rate in [44_100, 48_000] {
            let endpoint = capture_candidates(&raw, 1, Speed::Full, rate, None)
                .unwrap()
                .remove(0);
            assert!(endpoint.feedforward().is_none());
            assert!(endpoint.requires_host_rate_proof());
            assert!(!uac1_capture_sampling_control(&endpoint).unwrap());
            let geometry = IsoQueueGeometry::for_stream(endpoint.service_us, 8, 4);
            assert!(
                capture_rate::CaptureRateProof::for_endpoint(&endpoint, geometry, None).is_some()
            );
        }
    }

    // A second endpoint keeps the strict pairing: two declared endpoints
    // with no valid sync pipe, or a declared second endpoint that is
    // missing, are not offered (pcm.c:378-390 returns -EINVAL).
    #[test]
    fn an_adaptive_in_with_a_second_endpoint_still_needs_its_sync_pipe() {
        let mut declared_two = sole_adaptive_configuration(0);
        let alternate = declared_two
            .windows(4)
            .position(|w| w == [9, 4, 1, 1])
            .unwrap();
        declared_two[alternate + 4] = 2;
        assert!(
            capture_candidates(&declared_two, 1, Speed::Full, 48_000, None)
                .unwrap()
                .is_empty()
        );
        let mut bad_pipe = declared_two.clone();
        bad_pipe.extend_from_slice(&[9, 5, 0x82, 0x01, 3, 0, 1, 4, 0]);
        update_configuration_length(&mut bad_pipe);
        assert!(capture_candidates(&bad_pipe, 1, Speed::Full, 48_000, None)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn variable_adaptive_uac1_needs_explicit_unpadded_host_rate_evidence() {
        for rates in [
            [14, 0x24, 2, 1, 2, 3, 24, 2, 0x80, 0xbb, 0, 0x44, 0xac, 0],
            [14, 0x24, 2, 1, 2, 3, 24, 0, 0x44, 0xac, 0, 0x80, 0xbb, 0],
        ] {
            let mut raw = adaptive_uac1_configuration(4);
            let format = raw.windows(4).position(|w| w == [11, 0x24, 2, 1]).unwrap();
            raw.splice(format..format + 11, rates);
            let control = raw.windows(3).position(|w| w == [7, 0x25, 1]).unwrap();
            raw[control + 3] = 0;
            update_configuration_length(&mut raw);
            let mut padded_raw = raw.clone();
            padded_raw[control + 3] = 0x80;
            assert!(
                capture_candidates(&padded_raw, 1, Speed::Full, 48_000, None)
                    .unwrap()
                    .is_empty()
            );
            let mut missing_raw = raw.clone();
            missing_raw.drain(control..control + 7);
            update_configuration_length(&mut missing_raw);
            assert!(
                capture_candidates(&missing_raw, 1, Speed::Full, 48_000, None)
                    .unwrap()
                    .is_empty()
            );
            let mut asynchronous_raw = raw.clone();
            let data = asynchronous_raw
                .windows(4)
                .position(|w| w == [9, 5, 0x81, 9])
                .unwrap();
            asynchronous_raw[data + 3] = 5;
            asynchronous_raw[data + 8] = 0;
            assert!(
                capture_candidates(&asynchronous_raw, 1, Speed::Full, 48_000, None)
                    .unwrap()
                    .is_empty()
            );
            for rate in [44_100, 48_000] {
                let endpoint = capture_candidates(&raw, 1, Speed::Full, rate, None)
                    .unwrap()
                    .remove(0);
                assert!(endpoint.requires_host_rate_proof());
                assert!(!uac1_capture_sampling_control(&endpoint).unwrap());
                assert!(reprove_standard_capture(&raw, Speed::Full, &endpoint).is_ok());
                let geometry = IsoQueueGeometry::for_stream(endpoint.service_us, 8, 4);
                assert!(
                    capture_rate::CaptureRateProof::for_endpoint(&endpoint, geometry, None)
                        .is_some()
                );
                let mut padded = endpoint.clone();
                padded.endpoint_descriptors[12] = 0x80;
                assert!(uac1_capture_sampling_control(&padded).is_err());
                let mut missing = endpoint.clone();
                missing.endpoint_descriptors.drain(9..16);
                assert!(uac1_capture_sampling_control(&missing).is_err());
                let mut untimed = endpoint;
                untimed.standard_feedforward = None;
                assert!(!untimed.requires_host_rate_proof());
                assert!(uac1_capture_sampling_control(&untimed).is_err());
            }
        }
    }

    #[test]
    fn uac1_refresh_phase_spans_both_urbs_and_empty_submissions() {
        for refresh in [1, 4, 9] {
            let mut cadence = FeedforwardCadence::new(Some(refresh)).unwrap();
            let mut words = Vec::new();
            for transfer in 0..140 {
                let (lengths, next) = cadence.plan(8, 3);
                for (packet, length) in lengths.into_iter().enumerate() {
                    if length == 3 {
                        words.push(transfer * 8 + packet);
                    } else {
                        assert_eq!(length, 0);
                    }
                }
                cadence = next;
            }
            assert_eq!(words, (0..1120).step_by(1 << refresh).collect::<Vec<_>>());
        }
        assert!(FeedforwardCadence::new(Some(0)).is_err());
        assert!(FeedforwardCadence::new(Some(10)).is_err());
        assert_eq!(
            FeedforwardCadence::new(None).unwrap().plan(8, 4).0,
            vec![4; 8]
        );
    }

    #[test]
    fn sparse_feedforward_validates_packed_words_and_exact_empty_slots() {
        for word in [&[0, 0, 12][..], &[0, 0, 6, 0][..]] {
            let width = word.len();
            let mut slot = IsoTransferSlot::new(0, 3, width * 3).unwrap();
            slot.submitted_endpoint = 1;
            slot.submitted_bytes = width * 2;
            slot.packet_sizes = vec![width, 0, width];
            let start = Instant::now();
            slot.submitted_at = Some(start);
            unsafe {
                let data = &mut *slot.user_data;
                data.buffer[..width].copy_from_slice(word);
                data.buffer[width..width * 2].copy_from_slice(word);
                let transfer = slot.transfer.as_mut();
                transfer.endpoint = 1;
                transfer.length = (width * 2) as i32;
                transfer.num_iso_packets = 3;
                transfer.buffer = data.buffer.as_mut_ptr();
                for (index, length) in slot.packet_sizes.iter().enumerate() {
                    let packet = &mut *transfer.iso_packet_desc.as_mut_ptr().add(index);
                    packet.length = *length as u32;
                    packet.actual_length = *length as u32;
                    packet.status = LIBUSB_TRANSFER_COMPLETED;
                }
            }
            let mut scratch = [CapturePacket {
                requested_bytes: 0,
                actual_bytes: 0,
                succeeded: false,
            }; 3];
            let deadline = Duration::from_millis(100);
            assert_eq!(
                validate_feedforward_slot(
                    &slot,
                    LIBUSB_TRANSFER_COMPLETED,
                    start,
                    deadline,
                    width,
                    word,
                    &mut scratch
                ),
                Ok(true)
            );
            unsafe {
                (*slot.transfer.as_mut().iso_packet_desc.as_mut_ptr().add(1)).length = width as u32;
            }
            assert!(validate_feedforward_slot(
                &slot,
                LIBUSB_TRANSFER_COMPLETED,
                start,
                deadline,
                width,
                word,
                &mut scratch
            )
            .is_err());
            unsafe {
                (*slot.transfer.as_mut().iso_packet_desc.as_mut_ptr().add(1)).length = 0;
            }
            unsafe {
                (&mut *slot.user_data).buffer[width] ^= 1;
            }
            assert!(validate_feedforward_slot(
                &slot,
                LIBUSB_TRANSFER_COMPLETED,
                start,
                deadline,
                width,
                word,
                &mut scratch
            )
            .is_err());
        }
    }

    #[test]
    fn empty_feedforward_urb_is_valid_but_never_proves_a_report() {
        let word = [0, 0, 12];
        let mut slot = completed_slot(0, &[0; 3]);
        slot.submitted_endpoint = 1;
        slot.submitted_bytes = 0;
        slot.packet_sizes[0] = 0;
        let start = Instant::now();
        slot.submitted_at = Some(start);
        unsafe {
            let transfer = slot.transfer.as_mut();
            transfer.endpoint = 1;
            transfer.length = 0;
            let packet = &mut *transfer.iso_packet_desc.as_mut_ptr();
            packet.length = 0;
            packet.actual_length = 0;
        }
        let mut scratch = [CapturePacket {
            requested_bytes: 0,
            actual_bytes: 0,
            succeeded: false,
        }];
        let deadline = Duration::from_millis(100);
        assert_eq!(
            validate_feedforward_slot(
                &slot,
                LIBUSB_TRANSFER_COMPLETED,
                start,
                deadline,
                3,
                &word,
                &mut scratch
            ),
            Ok(false)
        );
        unsafe {
            (*slot.transfer.as_mut().iso_packet_desc.as_mut_ptr()).actual_length = 3;
        }
        assert!(validate_feedforward_slot(
            &slot,
            LIBUSB_TRANSFER_COMPLETED,
            start,
            deadline,
            3,
            &word,
            &mut scratch
        )
        .is_err());
        unsafe {
            (*slot.transfer.as_mut().iso_packet_desc.as_mut_ptr()).actual_length = 0;
        }
        slot.submitted_endpoint = 0x81;
        unsafe {
            slot.transfer.as_mut().endpoint = 0x81;
        }
        assert!(inspect_slot(&slot, LIBUSB_TRANSFER_COMPLETED, &mut scratch).is_err());
    }

    #[test]
    fn adaptive_uac2_requires_proven_timing_and_representable_nominal_rate() {
        let raw = adaptive_uac2_configuration();
        let interfaces = raw_interfaces(&raw).unwrap();
        let interface = interfaces.last().unwrap();
        let input = interface
            .descriptors
            .iter()
            .position(|d| d[1] == 5 && d[2] == 0x81)
            .unwrap();
        assert!(standard_capture_feedforward(interface, input, Speed::Full, true).is_err());
        let candidate = capture_candidates(&raw, 1, Speed::Full, 48_000, None)
            .unwrap()
            .remove(0);
        assert_eq!(candidate.feedforward().unwrap().address, 1);
        assert!(candidate.feedforward().unwrap().nominal(1_024_000).is_err());
        assert!(capture_candidates(&raw, 1, Speed::Full, 128_000, None)
            .unwrap()
            .is_empty());
        let alternate = raw.windows(4).position(|w| w == [9, 4, 1, 1]).unwrap();
        for declared in [1, 3] {
            let mut changed = raw.clone();
            changed[alternate + 4] = declared;
            assert!(capture_candidates(&changed, 1, Speed::Full, 48_000, None)
                .unwrap()
                .is_empty());
            assert!(!claimable_capture_input(
                raw_interfaces(&changed).unwrap().last().unwrap(),
                Speed::Full
            ));
        }
        // CAP-2: an adaptive UAC1 IN that is its alternate's only endpoint
        // needs no timing companion (pcm.c:356-364); with a second endpoint
        // it still needs a proven one (below and the declared-count cases).
        let mut uac1 = configuration(0);
        let input = uac1.windows(4).position(|w| w == [9, 5, 0x81, 5]).unwrap();
        uac1[input + 3] = 9;
        let sole = capture_candidates(&uac1, 1, Speed::Full, 48_000, None).unwrap();
        assert_eq!(sole.len(), 1);
        assert!(sole[0].feedforward().is_none());
        for change in [0, 1, 2] {
            let mut changed = raw.clone();
            let timing = changed.len() - 7;
            match change {
                0 => {
                    changed.truncate(timing);
                }
                1 => {
                    changed[timing + 2] = 2;
                }
                _ => {
                    changed[timing + 3] = 1;
                }
            }
            update_configuration_length(&mut changed);
            assert!(capture_candidates(&changed, 1, Speed::Full, 48_000, None)
                .unwrap()
                .is_empty());
            assert!(!claimable_capture_input(
                raw_interfaces(&changed).unwrap().last().unwrap(),
                Speed::Full
            ));
        }
    }

    #[test]
    fn adaptive_uac2_reproof_includes_timing_endpoint_and_scoped_extras() {
        let mut raw = adaptive_uac2_configuration();
        raw.extend_from_slice(&[4, 0x25, 0x7f, 0x55]);
        update_configuration_length(&mut raw);
        let candidate = capture_candidates(&raw, 1, Speed::Full, 48_000, None)
            .unwrap()
            .remove(0);
        assert!(reprove_standard_capture(&raw, Speed::Full, &candidate).is_ok());
        let timing = raw.windows(4).position(|w| w == [7, 5, 1, 0x11]).unwrap();
        for offset in [timing + 6, raw.len() - 1] {
            let mut changed = raw.clone();
            changed[offset] ^= 1;
            assert!(reprove_standard_capture(&changed, Speed::Full, &candidate).is_err());
        }
        let mut duplicate = raw.clone();
        duplicate.extend_from_slice(&[7, 5, 1, 0, 0, 0, 0]);
        update_configuration_length(&mut duplicate);
        assert!(reprove_standard_capture(&duplicate, Speed::Full, &candidate).is_err());
    }

    #[test]
    fn adaptive_capture_only_publishes_input_submitted_after_confirmed_timing() {
        let raw = adaptive_uac2_configuration();
        let endpoint = capture_candidates(&raw, 1, Speed::Full, 48_000, None)
            .unwrap()
            .remove(0);
        let mut pool = FeedforwardPool::for_endpoint(&endpoint).unwrap().unwrap();
        let at = Instant::now();
        assert!(!pool.accepts_capture_transfer(at + Duration::from_millis(2), Some(at)));
        pool.first_valid_send = Some(at);
        assert!(!pool.accepts_capture_transfer(at + Duration::from_millis(2), None));
        assert!(!pool.accepts_capture_transfer(
            at + Duration::from_millis(2),
            Some(at - Duration::from_millis(1))
        ));
        assert!(pool.accepts_capture_transfer(
            at + Duration::from_millis(2),
            Some(at + Duration::from_millis(1))
        ));
        pool.requires_post_proof_submission = false;
        assert!(pool.accepts_capture_transfer(at + Duration::from_millis(2), None));
    }

    #[test]
    fn standard_capture_reproof_rejects_stale_same_alternate_profiles() {
        for protocol in [0, 0x20] {
            let raw = configuration(protocol);
            let endpoint = capture_candidates(&raw, 1, Speed::Full, 48_000, None)
                .unwrap()
                .remove(0);
            assert!(reprove_standard_capture(&raw, Speed::Full, &endpoint).is_ok());
            let ep = raw.windows(4).position(|w| w == [9, 5, 0x81, 5]).unwrap();
            let format = raw
                .windows(4)
                .position(|w| {
                    w == if protocol == 0 {
                        [11, 0x24, 2, 1]
                    } else {
                        [6, 0x24, 2, 1]
                    }
                })
                .unwrap();
            let owner = raw
                .windows(4)
                .position(|w| {
                    w == if protocol == 0 {
                        [12, 0x24, 2, 1]
                    } else {
                        [8, 0x24, 10, 10]
                    }
                })
                .unwrap();
            let mut changed_sync = raw.clone();
            changed_sync[ep + 3] ^= 0x04; // Still isochronous, with different synchronization.
            let changed_endpoint = capture_candidates(&changed_sync, 1, Speed::Full, 48_000, None)
                .unwrap()
                .remove(0);
            assert_eq!(changed_endpoint.packet_bytes, endpoint.packet_bytes);
            assert_eq!(changed_endpoint.service_us, endpoint.service_us);
            assert!(reprove_standard_capture(&changed_sync, Speed::Full, &endpoint).is_err());
            let channel_map = if protocol == 0 {
                owner + 8
            } else {
                raw.windows(4).position(|w| w == [16, 0x24, 1, 3]).unwrap() + 11
            };
            // Preserve interface, alternate, address and valid packet capacity.
            for offset in [
                ep + 3,
                ep + 4,
                ep + 7,
                ep + 9 + 3,
                format + 5,
                owner + 6,
                channel_map,
            ] {
                let mut changed = raw.clone();
                changed[offset] ^= 1;
                assert!(
                    reprove_standard_capture(&changed, Speed::Full, &endpoint).is_err(),
                    "accepted changed standard capture byte {offset} for protocol {protocol}"
                );
            }
            for offset in [0, 1, 2, 5] {
                let mut changed = raw.clone();
                changed[offset] ^= 1;
                assert!(reprove_standard_capture(&changed, Speed::Full, &endpoint).is_err());
            }
        }
    }

    #[test]
    fn standard_capture_reproof_rejects_filtered_duplicate_records() {
        for protocol in [0, 0x20] {
            let raw = configuration(protocol);
            let endpoint = capture_candidates(&raw, 1, Speed::Full, 48_000, None)
                .unwrap()
                .remove(0);
            // A malformed endpoint with this address is filtered by geometry.
            let mut duplicate = raw.clone();
            duplicate.extend_from_slice(&[7, 5, 0x81, 0, 0, 0, 0]);
            update_configuration_length(&mut duplicate);
            assert_eq!(
                capture_candidates(&duplicate, 1, Speed::Full, 48_000, None)
                    .unwrap()
                    .len(),
                1
            );
            assert!(reprove_standard_capture(&duplicate, Speed::Full, &endpoint).is_err());
            // A duplicate AS claim is filtered by its wrong class/protocol.
            let mut duplicate = raw.clone();
            duplicate.extend_from_slice(&[9, 4, 1, 1, 0, 0xff, 0, 0xff, 0]);
            update_configuration_length(&mut duplicate);
            assert_eq!(
                capture_candidates(&duplicate, 1, Speed::Full, 48_000, None)
                    .unwrap()
                    .len(),
                1
            );
            assert!(reprove_standard_capture(&duplicate, Speed::Full, &endpoint).is_err());
            // Duplicate the owner's identity with an otherwise ineligible record.
            let mut duplicate = raw.clone();
            duplicate.extend_from_slice(&[9, 4, 0, 0, 0, 0xff, 0, 0xff, 0]);
            update_configuration_length(&mut duplicate);
            assert!(reprove_standard_capture(&duplicate, Speed::Full, &endpoint).is_err());
        }
    }

    #[test]
    fn standard_capture_reproof_preserves_superspeed_endpoint_extras() {
        for protocol in [0, 0x20] {
            let raw = superspeed_configuration(protocol, 1024, &[6, 0x30, 1, 1, 0, 16]);
            let endpoint = capture_candidates(&raw, 1, Speed::Super, 48_000, None)
                .unwrap()
                .remove(0);
            assert!(reprove_standard_capture(&raw, Speed::Super, &endpoint).is_ok());
            let companion = raw.windows(2).position(|w| w == [6, 0x30]).unwrap();
            let mut changed = raw.clone();
            changed[companion + 2] = 2;
            assert!(reprove_standard_capture(&changed, Speed::Super, &endpoint).is_err());
            // Unknown endpoint extras also form part of the selected wire snapshot.
            let mut changed = raw.clone();
            changed.extend_from_slice(&[3, 0x26, 1]);
            update_configuration_length(&mut changed);
            assert!(reprove_standard_capture(&changed, Speed::Super, &endpoint).is_err());
        }
    }

    #[test]
    fn standard_superspeed_capture_uses_companion_capacity_for_both_audio_classes() {
        for protocol in [0, 0x20] {
            let raw = superspeed_configuration(protocol, 1024, &[6, 0x30, 1, 1, 0, 16]);
            for speed in [Speed::Super, Speed::SuperPlus] {
                let candidates = capture_candidates(&raw, 1, speed, 48_000, None).unwrap();
                assert_eq!(candidates.len(), 1);
                assert_eq!(candidates[0].packet_bytes, 4096);
                assert_eq!(candidates[0].service_us, 125);
                assert_eq!(candidates[0].protocol, protocol);
                assert!(candidates[0].vendor_pcm.is_none());
                assert!(candidates[0].adc3_route.is_none());
            }
            // The packet field alone is sufficient, but the effective service
            // capacity cannot carry this rate's largest whole-frame packet.
            let raw = superspeed_configuration(protocol, 1024, &[6, 0x30, 0, 0, 32, 0]);
            assert!(capture_candidates(&raw, 1, Speed::Super, 48_000, None)
                .unwrap()
                .is_empty());
            let interfaces = raw_interfaces(&raw).unwrap();
            let interface = interfaces.last().unwrap();
            assert!(claimable_capture_input(interface, Speed::Super));
        }
    }

    #[test]
    fn superspeed_capture_rejects_missing_misplaced_and_malformed_companions() {
        for extra in [
            &[][..],
            &[7, 0x25, 1, 1, 0, 0, 0, 6, 0x30, 0, 0, 64, 0][..],
            &[6, 0x30, 0, 0, 0, 0][..],
            &[6, 0x30, 0, 0, 1, 4][..], // capacity exceeds packet
            &[6, 0x30, 0, 3, 64, 0][..],
            &[6, 0x30, 0, 4, 64, 0][..],
            &[6, 0x30, 0, 0, 64, 0, 6, 0x30, 0, 0, 64, 0][..],
            &[7, 5, 0x82, 5, 0, 4, 1, 6, 0x30, 0, 0, 64, 0][..],
        ] {
            let raw = superspeed_configuration(0x20, 1024, extra);
            let candidates = capture_candidates(&raw, 1, Speed::Super, 48_000, None).unwrap();
            // The last case gives a companion only to endpoint 0x82.
            assert!(candidates.iter().all(|candidate| candidate.address != 0x81));
            let interfaces = raw_interfaces(&raw).unwrap();
            let interface = interfaces.last().unwrap();
            let endpoint = interface
                .descriptors
                .iter()
                .position(|ep| ep[1] == 5)
                .unwrap();
            assert!(capture_input_geometry(interface, endpoint, Speed::Super).is_none());
        }
        for packet in [0, 1025, 0x0c00] {
            let raw = superspeed_configuration(0x20, packet, &[6, 0x30, 0, 0, 64, 0]);
            assert!(capture_candidates(&raw, 1, Speed::Super, 48_000, None)
                .unwrap()
                .is_empty());
        }
    }

    #[test]
    fn extended_capture_companion_requires_superplus_and_retains_effective_capacity() {
        let raw = superspeed_configuration(
            0x20,
            1024,
            &[6, 0x30, 0, 0x80, 1, 0, 8, 0x31, 0, 0, 0, 0, 1, 0],
        );
        assert!(capture_candidates(&raw, 1, Speed::Super, 48_000, None)
            .unwrap()
            .is_empty());
        let candidates = capture_candidates(&raw, 1, Speed::SuperPlus, 48_000, None).unwrap();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].packet_bytes, 65_536);
        let interfaces = raw_interfaces(&raw).unwrap();
        assert!(!claimable_capture_input(
            interfaces.last().unwrap(),
            Speed::Super
        ));
        assert!(claimable_capture_input(
            interfaces.last().unwrap(),
            Speed::SuperPlus
        ));
    }

    #[test]
    fn ordinary_capture_keeps_full_and_high_speed_packet_geometry() {
        for protocol in [0, 0x20] {
            let raw = configuration(protocol);
            for (speed, service_us) in [(Speed::Full, 1000), (Speed::High, 125)] {
                let candidates = capture_candidates(&raw, 1, speed, 48_000, None).unwrap();
                assert_eq!(candidates.len(), 1);
                assert_eq!(candidates[0].packet_bytes, 512);
                assert_eq!(candidates[0].service_us, service_us);
            }
            assert!(capture_candidates(&raw, 1, Speed::Super, 48_000, None)
                .unwrap()
                .is_empty());
        }
    }

    #[test]
    fn feedforward_sends_require_every_exact_packet_and_reject_detach_geometry() {
        let valid = CapturePacket {
            requested_bytes: 4,
            actual_bytes: 4,
            succeeded: true,
        };
        assert!(validate_feedforward_packets(4, &[4, 4], &[valid, valid]).is_ok());
        assert!(validate_feedforward_packets(4, &[], &[]).is_err());
        for packet in [
            CapturePacket {
                actual_bytes: 0,
                ..valid
            },
            CapturePacket {
                actual_bytes: 3,
                ..valid
            },
            CapturePacket {
                actual_bytes: 5,
                ..valid
            },
            CapturePacket {
                requested_bytes: 3,
                ..valid
            },
            CapturePacket {
                succeeded: false,
                ..valid
            },
        ] {
            assert!(validate_feedforward_packets(4, &[4, 4], &[valid, packet]).is_err());
        }
    }

    #[test]
    fn input_only_uac1_uses_terminal_cluster_through_feature_unit() {
        let raw = configuration(0);
        let candidates = capture_candidates(&raw, 1, Speed::Full, 48_000, None).unwrap();
        assert_eq!(candidates.len(), 1);
        let candidate = &candidates[0];
        assert_eq!(candidate.address, 0x81);
        assert_eq!(candidate.control, 0);
        assert_eq!(candidate.format.subslot_bytes(), 3);
        assert_eq!(candidate.format.valid_bits(), 24);
        assert_eq!(
            candidate.format.channel_map().positions(),
            &[ChannelPosition::FrontLeft, ChannelPosition::FrontRight]
        );
        assert!(candidate.sampling_control);
        assert!(capture_candidates(&raw, 1, Speed::Full, 44_100, None)
            .unwrap()
            .is_empty());
    }

    // CAP-6: Linux looks for the EP_GENERAL descriptor after the first
    // endpoint, then after the second, then among the interface's own
    // descriptors (references/linux/sound/usb/stream.c:595-607).
    #[test]
    fn a_uac1_capture_rate_control_before_the_endpoint_is_found() {
        let mut raw = configuration(0);
        let format = raw
            .windows(5)
            .position(|w| w == [11, 0x24, 2, 1, 2])
            .unwrap();
        raw.splice(
            format..format + 11,
            [14, 0x24, 2, 1, 2, 3, 24, 2, 0x44, 0xac, 0, 0x80, 0xbb, 0],
        );
        let control = raw.windows(3).position(|w| w == [7, 0x25, 1]).unwrap();
        let record: Vec<u8> = raw.drain(control..control + 7).collect();
        let endpoint = raw.windows(3).position(|w| w == [9, 5, 0x81]).unwrap();
        raw.splice(endpoint..endpoint, record);
        update_configuration_length(&mut raw);
        let candidates = capture_candidates(&raw, 1, Speed::Full, 48_000, None).unwrap();
        assert_eq!(candidates.len(), 1);
        assert!(candidates[0].sampling_control);
        assert!(uac1_capture_sampling_control(&candidates[0]).unwrap());
    }

    // CAP-6 takes the EP_GENERAL Linux finds at bLength >= 7 (stream.c:609),
    // and DESC-9 reads the other capture descriptors at their minimum
    // lengths. The activation proof reads the same record, so a padded one
    // proves the rate control there too instead of refusing the capture.
    #[test]
    fn a_padded_uac1_capture_ep_general_proves_its_rate_control() {
        let mut raw = configuration(0);
        let format = raw
            .windows(5)
            .position(|w| w == [11, 0x24, 2, 1, 2])
            .unwrap();
        raw.splice(
            format..format + 11,
            [14, 0x24, 2, 1, 2, 3, 24, 2, 0x44, 0xac, 0, 0x80, 0xbb, 0],
        );
        update_configuration_length(&mut raw);
        pad_descriptor(&mut raw, &[7, 0x25, 1], 1);
        let candidates = capture_candidates(&raw, 1, Speed::Full, 48_000, None).unwrap();
        assert_eq!(candidates.len(), 1);
        assert!(candidates[0].sampling_control);
        assert!(uac1_capture_sampling_control(&candidates[0]).unwrap());
        assert!(reprove_standard_capture(&raw, Speed::Full, &candidates[0]).is_ok());
    }

    // Whole-Low-wave review: with another endpoint listed before the data
    // endpoint, Linux reads endpoint[0]'s record (stream.c:595-600). Discovery
    // and the activation proof read that one record, not the data endpoint's.
    #[test]
    fn a_record_after_an_endpoint_listed_first_decides_for_capture() {
        let mut raw = configuration(0);
        let data = raw.windows(4).position(|w| w == [9, 5, 0x81, 5]).unwrap();
        raw.splice(
            data..data,
            [9, 5, 0x02, 1, 0, 2, 1, 0, 0, 7, 0x25, 1, 0, 0, 0, 0],
        );
        let alternate = raw
            .windows(6)
            .position(|w| w == [9, 4, 1, 1, 1, 1])
            .unwrap();
        raw[alternate + 4] = 2;
        update_configuration_length(&mut raw);
        let candidates = capture_candidates(&raw, 1, Speed::Full, 48_000, None).unwrap();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].address, 0x81);
        assert!(
            !candidates[0].sampling_control,
            "endpoint[0]'s record: D0 clear"
        );
        assert!(!uac1_capture_sampling_control(&candidates[0]).unwrap());
    }

    #[test]
    fn the_uac1_capture_ep_general_is_searched_where_linux_searches() {
        let set: &[u8] = &[7, 0x25, 1, 1, 0, 0, 0];
        let clear: &[u8] = &[7, 0x25, 1, 0, 0, 0, 0];
        let general: &[u8] = &[7, 0x24, 1, 3, 1, 1, 0];
        let data: &[u8] = &[9, 5, 0x81, 5, 0, 2, 1, 0, 0];
        let other: &[u8] = &[9, 5, 0x02, 1, 3, 0, 1, 0, 0];
        let interface = |descriptors: Vec<&'static [u8]>| RawInterface {
            number: 1,
            alternate: 1,
            class: 1,
            subclass: 2,
            protocol: 0,
            declared_endpoints: 2,
            descriptors,
        };
        let found = |descriptors: Vec<&'static [u8]>, _data: usize| {
            uac1_capture_ep_general(&interface(descriptors)).map(<[u8]>::to_vec)
        };
        // After the data endpoint first.
        assert_eq!(
            found(vec![general, set, data, clear, other], 2),
            Some(clear.to_vec())
        );
        // After the second endpoint ("Creamware Noah").
        assert_eq!(
            found(vec![general, data, other, set], 1),
            Some(set.to_vec())
        );
        // Before the endpoints, in the interface's descriptors.
        assert_eq!(
            found(vec![general, set, data, other], 2),
            Some(set.to_vec())
        );
        assert_eq!(found(vec![general, data, other], 1), None);
        // Whole-Low-wave review: Linux searches endpoint[0] then endpoint[1]
        // in descriptor order (stream.c:595-600), whichever is the data
        // endpoint. With the sync endpoint listed first, its record decides.
        assert_eq!(
            found(vec![general, other, clear, data, set], 3),
            Some(clear.to_vec())
        );
        assert_eq!(
            found(vec![general, other, data, set], 2),
            Some(set.to_vec())
        );
    }

    #[test]
    fn a_capture_resolution_wider_than_the_subslot_is_the_subslot() {
        // Frmts20 §2.3.1.3; references/linux/sound/usb/format.c:105-130.
        let mut raw = configuration(0);
        let type_i = raw
            .windows(5)
            .position(|w| w == [11, 0x24, 2, 1, 2])
            .unwrap();
        raw[type_i + 6] = 32;
        let candidate = capture_candidates(&raw, 1, Speed::Full, 48_000, None)
            .unwrap()
            .remove(0);
        assert_eq!(candidate.format.subslot_bytes(), 3);
        assert_eq!(candidate.format.valid_bits(), 24);
    }

    #[test]
    fn undefined_type_i_formats_capture_as_pcm() {
        // references/linux/sound/usb/format.c:43-49, 91-97.
        let uac1 = configuration(0);
        let general = uac1.windows(4).position(|w| w == [7, 0x24, 1, 3]).unwrap();
        for tag in [0u16, 0x0040, 0xffff] {
            let mut raw = uac1.clone();
            raw[general + 5..general + 7].copy_from_slice(&tag.to_le_bytes());
            assert_eq!(
                capture_candidates(&raw, 1, Speed::Full, 48_000, None)
                    .unwrap()
                    .len(),
                1,
                "UAC1 wFormatTag {tag:#x}"
            );
        }
        let mut alaw = uac1.clone();
        alaw[general + 5] = 4;
        assert!(capture_candidates(&alaw, 1, Speed::Full, 48_000, None)
            .unwrap()
            .is_empty());

        let uac2 = configuration(0x20);
        let general = uac2.windows(4).position(|w| w == [16, 0x24, 1, 3]).unwrap();
        for (bits, admitted) in [(0u32, true), (0x8000_0000, false), (8, false)] {
            let mut raw = uac2.clone();
            raw[general + 6..general + 10].copy_from_slice(&bits.to_le_bytes());
            let found = capture_candidates(&raw, 1, Speed::High, 48_000, None)
                .map(|c| c.len())
                .unwrap_or(0);
            assert_eq!(found == 1, admitted, "UAC2 bmFormats {bits:#x}");
        }
        // The unmodified UAC2 fixture is captured at all on this link.
        assert_eq!(
            capture_candidates(&uac2, 1, Speed::High, 48_000, None)
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn m_audio_big_endian_capture_reads_back_little_endian() {
        // references/linux/sound/usb/quirks.c:1809-1831: every Audiophile
        // alternate, Fast Track Pro and Quattro alternates 2, 3, 5 and 6.
        let raw = configuration(0);
        let flag = |usb_id| {
            capture_candidates(&raw, 1, Speed::Full, 48_000, usb_id).unwrap()[0].pcm_big_endian
        };
        assert!(flag(Some((0x0763, 0x2003))));
        assert!(!flag(Some((0x0763, 0x2012))), "Fast Track Pro alt 1 is LE");
        assert!(!flag(Some((0x0763, 0x2001))), "Quattro alt 1 is LE");
        assert!(!flag(None));

        let endpoint = capture_candidates(&raw, 1, Speed::Full, 48_000, Some((0x0763, 0x2003)))
            .unwrap()
            .remove(0);
        // The selected pipe still reproves against fresh descriptors.
        assert!(reprove_standard_capture(&raw, Speed::Full, &endpoint).is_ok());
        let mut buffer = CaptureBuffer::new(endpoint.format.clone(), 8).unwrap();
        // One stereo 24-bit frame as the device sends it: MSB first.
        let wire = [0x12, 0x34, 0x56, 0xaa, 0xbb, 0xcc];
        buffer
            .ingest_completion(
                &wire,
                &[6],
                &[CapturePacket {
                    requested_bytes: 6,
                    actual_bytes: 6,
                    succeeded: true,
                }],
                true,
                0,
            )
            .unwrap();
        let handle = CaptureHandle {
            endpoint,
            presentation: CapturePresentation::Standalone(Arc::new(Mutex::new(buffer))),
            error: Arc::new(Mutex::new(None)),
            stop: Arc::new(AtomicBool::new(false)),
            worker: None,
            paired: false,
            retired: None,
            isolated_failure: None,
            capture_retired: None,
            rate_verified: true,
        };
        let mut read = [0u8; 6];
        assert_eq!(handle.read(&mut read).unwrap(), 1);
        assert_eq!(read, [0x56, 0x34, 0x12, 0xcc, 0xbb, 0xaa]);
    }

    #[test]
    fn duplex_capture_requires_explicit_unambiguous_endpoint_rate_control() {
        let raw = configuration(0);
        let candidate = capture_candidates(&raw, 1, Speed::Full, 48_000, None)
            .unwrap()
            .remove(0);
        assert!(uac1_capture_sampling_control(&candidate).unwrap());
        let mut fixed = candidate.clone();
        fixed.endpoint_descriptors[12] = 0x80; // Explicit no-control + MaxPacketsOnly.
        fixed.sampling_control = false;
        assert!(!uac1_capture_sampling_control(&fixed).unwrap());
        fixed.fixed_rate = false;
        assert!(uac1_capture_sampling_control(&fixed).is_err());
        for descriptors in [
            candidate.endpoint_descriptors[..9].to_vec(),
            [
                candidate.endpoint_descriptors.as_slice(),
                &[7, 0x25, 1, 1, 0, 0, 0],
            ]
            .concat(),
            [&candidate.endpoint_descriptors[..9], &[6, 0x25, 1, 1, 0, 0]].concat(),
            [
                &candidate.endpoint_descriptors[..9],
                &[7, 0x25, 1, 5, 0, 0, 0],
            ]
            .concat(),
        ] {
            let mut malformed = candidate.clone();
            malformed.endpoint_descriptors = descriptors;
            assert!(uac1_capture_sampling_control(&malformed).is_err());
        }
    }

    /// Item 4 (CLK2-3 consistency): the duplex playback proof reads the
    /// AS_GENERAL and EP_GENERAL records as Linux does: at least 7 bytes
    /// (stream.c:609, 744), the EP_GENERAL where `parse_uac_endpoint_attributes`
    /// looks (stream.c:595-607), and none at all as no rate control
    /// (stream.c:638-642), as the playback rate profile reads them.
    #[test]
    fn duplex_uac1_playback_records_are_read_at_linux_minimum_and_placement() {
        let general = [7, 0x24, 1, 4, 1, 1, 0];
        let ep_general = [7, 0x25, 1, 1, 0, 0, 0];
        let endpoint = [9, 5, 1, 5, 0, 2, 1, 0, 0];
        let replace = |output: &mut Vec<u8>, old: &[u8], new: &[u8]| {
            let at = output.windows(old.len()).position(|d| d == old).unwrap();
            output.splice(at..at + old.len(), new.iter().copied());
        };
        let cases: [(&str, Box<dyn Fn(&mut Vec<u8>)>, (u8, bool, bool)); 4] = [
            (
                "padded AS_GENERAL",
                Box::new(move |o: &mut Vec<u8>| replace(o, &general, &[8, 0x24, 1, 4, 1, 1, 0, 0])),
                (0, true, true),
            ),
            (
                "padded EP_GENERAL",
                Box::new(move |o: &mut Vec<u8>| {
                    replace(o, &ep_general, &[8, 0x25, 1, 1, 0, 0, 0, 0])
                }),
                (0, true, true),
            ),
            (
                "EP_GENERAL before the endpoint",
                Box::new(move |o: &mut Vec<u8>| {
                    replace(
                        o,
                        &[endpoint.as_slice(), &ep_general].concat(),
                        &[ep_general.as_slice(), &endpoint].concat(),
                    )
                }),
                (0, true, true),
            ),
            (
                "no EP_GENERAL",
                Box::new(move |o: &mut Vec<u8>| replace(o, &ep_general, &[])),
                (0, false, true),
            ),
        ];
        for (name, mutate, expected) in cases {
            let (raw, playback, capture) = uac1_duplex_pair(&*mutate);
            assert_eq!(
                reprove_uac1_duplex_owners(&raw, Speed::Full, &playback, &capture, 48_000).ok(),
                Some(expected),
                "{name}"
            );
        }
    }

    fn uac1_duplex_pair(
        mutate_output: &dyn Fn(&mut Vec<u8>),
    ) -> (Vec<u8>, IsoStreamCandidate, CaptureEndpoint) {
        let mut raw = configuration(0);
        let header = raw.windows(4).position(|d| d == [9, 0x24, 1, 0]).unwrap();
        raw[header] = 10;
        raw[header + 5] = 52;
        raw[header + 7] = 2;
        raw.insert(header + 9, 2);
        let control_end = raw.windows(4).position(|d| d == [9, 4, 1, 0]).unwrap();
        raw.splice(
            control_end..control_end,
            [12, 0x24, 2, 4, 1, 1, 0, 2, 3, 0, 0, 0],
        );
        let input_alt = raw.windows(4).position(|d| d == [9, 4, 1, 1]).unwrap();
        let mut output = raw[input_alt..].to_vec();
        output[2] = 2;
        output[12] = 4; // AS_GENERAL bTerminalLink: USB streaming Input Terminal.
        let endpoint = output
            .windows(4)
            .position(|d| d == [9, 5, 0x81, 5])
            .unwrap();
        output[endpoint + 2] = 1;
        mutate_output(&mut output);
        raw.extend_from_slice(&[9, 4, 2, 0, 0, 1, 2, 0, 0]);
        raw.extend_from_slice(&output);
        raw[4] = 3;
        update_configuration_length(&mut raw);
        let capture = capture_candidates(&raw, 1, Speed::Full, 48_000, None)
            .unwrap()
            .remove(0);
        let playback = IsoStreamCandidate {
            configuration_number: 1,
            interface_number: 2,
            alt_setting: 1,
            endpoint_address: 1,
            endpoint_interval: 1,
            service_interval_us: 1000,
            usb_speed: Speed::Full,
            max_packet_bytes: 512,
            sync_type: SyncType::Asynchronous,
            usage_type: UsageType::Data,
            format_tag: 1,
            uac2_formats: None,
            native_dsd: None,
            channels: 2,
            subslot_size: 3,
            bit_resolution: 24,
            sample_rates: vec![48_000],
            refresh: 0,
            synch_address: 0,
            feedback_endpoint: None,
            implicit_feedback: None,
            terminal_link: Some(4),
            is_uac1: true,
            pcm_big_endian: false,
        };
        (raw, playback, capture)
    }

    #[test]
    fn duplex_uac1_fresh_pair_proves_exact_playback_rate_and_terminal() {
        let (raw, mut playback, capture) = uac1_duplex_pair(&|_| {});
        assert_eq!(
            reprove_uac1_duplex_owners(&raw, Speed::Full, &playback, &capture, 48_000).unwrap(),
            (0, true, true)
        );
        assert!(
            reprove_uac1_duplex_owners(&raw, Speed::Full, &playback, &capture, 44_100).is_err()
        );
        playback.terminal_link = Some(3);
        assert!(
            reprove_uac1_duplex_owners(&raw, Speed::Full, &playback, &capture, 48_000).is_err()
        );
    }

    #[test]
    fn an_audio_control_interface_with_an_unknown_protocol_owns_its_uac1_capture() {
        // Linux reads an unknown AudioControl bInterfaceProtocol as UAC1
        // (card.c:341-350 "assuming v1", mixer.c:3916-3926).
        for protocol in [0x01, 0x10, 0xff] {
            let mut raw = configuration(0);
            let ac = raw
                .windows(9)
                .position(|w| w == [9, 4, 0, 0, 0, 1, 1, 0, 0])
                .unwrap();
            raw[ac + 7] = protocol;
            let interfaces = raw_interfaces(&raw).unwrap();
            assert_eq!(interfaces[0].protocol, 0, "{protocol:#x}");
            assert_eq!(
                uac1_collection_owner(&interfaces, &interfaces[2])
                    .unwrap()
                    .number,
                0
            );
            let endpoints = capture_candidates(&raw, 1, Speed::Full, 48_000, None).unwrap();
            assert_eq!(endpoints.len(), 1, "{protocol:#x}");
        }
    }

    #[test]
    fn duplex_uac1_collection_owner_rejects_selected_collection_ambiguity() {
        let raw = configuration(0);
        let interfaces = raw_interfaces(&raw).unwrap();
        assert_eq!(
            uac1_collection_owner(&interfaces, &interfaces[2])
                .unwrap()
                .number,
            0
        );
        let mut duplicated = interfaces.clone();
        duplicated.push(interfaces[0].clone());
        assert!(uac1_collection_owner(&duplicated, &interfaces[2]).is_err());
        let bad_header = [10, 0x24, 1, 0, 1, 40, 0, 2, 1, 1];
        let mut malformed = interfaces.clone();
        malformed[0].descriptors[0] = &bad_header;
        assert!(uac1_collection_owner(&malformed, &interfaces[2]).is_err());
        let unrelated_header = [8, 0x24, 1, 0, 1, 8, 0, 1];
        let mut unrelated = interfaces[0].clone();
        unrelated.number = 7;
        unrelated.descriptors = vec![&unrelated_header];
        let mut multiple_functions = interfaces.clone();
        multiple_functions.push(unrelated);
        assert_eq!(
            uac1_collection_owner(&multiple_functions, &interfaces[2])
                .unwrap()
                .number,
            0
        );
    }

    #[test]
    fn uac2_uses_as_cluster_and_keeps_padding_without_playback() {
        let raw = configuration(0x20);
        let candidates = capture_candidates(&raw, 1, Speed::Full, 48_000, None).unwrap();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].format.bytes_per_frame(), 8);
        assert_eq!(candidates[0].format.valid_bits(), 24);
        assert_eq!(
            candidates[0].format.channel_map().positions(),
            &[ChannelPosition::FrontLeft, ChannelPosition::FrontRight]
        );
        // A floating point-only AS bitmap cannot become integer PCM capture.
        let mut float_raw = raw.clone();
        let offset = float_raw
            .windows(6)
            .position(|w| w == [16, 0x24, 1, 3, 0, 1])
            .unwrap();
        float_raw[offset + 6] = 4;
        assert!(capture_candidates(&float_raw, 1, Speed::Full, 48_000, None)
            .unwrap()
            .is_empty());
    }

    /// `configuration(0x20)` with the IAD widened to an OUT AudioStreaming
    /// interface 2 and a MIDIStreaming interface 3, plus a HID interface 4
    /// outside the function.
    fn in_out_function_configuration() -> Vec<u8> {
        let mut raw = configuration(0x20);
        raw[9 + 3] = 4; // IAD: interfaces 0..=3.
        raw[4] = 5;
        raw.extend_from_slice(&[9, 4, 2, 0, 0, 1, 2, 0x20, 0]);
        raw.extend_from_slice(&[9, 4, 2, 1, 1, 1, 2, 0x20, 0]);
        raw.extend_from_slice(&[16, 0x24, 1, 4, 0, 1, 1, 0, 0, 0, 2, 3, 0, 0, 0, 0]);
        raw.extend_from_slice(&[6, 0x24, 2, 1, 4, 24]);
        raw.extend_from_slice(&[7, 5, 0x01, 5, 0, 2, 1]);
        raw.extend_from_slice(&[8, 0x25, 1, 0, 0, 0, 0, 0]);
        raw.extend_from_slice(&[9, 4, 3, 0, 0, 1, 3, 0, 0]);
        raw.extend_from_slice(&[9, 4, 4, 0, 0, 3, 0, 0, 0]);
        update_configuration_length(&mut raw);
        raw
    }

    // CAP2-1: Linux programs a capture-only stream's clock whenever no other
    // open endpoint holds it at another rate (references/linux/sound/usb/
    // endpoint.c:1335-1355 update_clock_ref_rate, 1438-1460 init_sample_rate).
    // The capture route transaction changes a clock only when the session
    // owns the whole audio function (`owns_complete_audio_function`), so a
    // standalone capture must be offered the function's other interfaces.
    #[test]
    fn standalone_capture_claims_the_whole_uac2_function() {
        use super::super::clock::owns_complete_audio_function;
        let raw = in_out_function_configuration();
        let (controls, inputs, function) = capture_claim_sets(&raw, Speed::Full).unwrap();
        assert_eq!(controls, vec![0]);
        assert_eq!(inputs, vec![1]);
        // The OUT and MIDI interfaces of the IAD; never the HID outside it.
        assert_eq!(function, vec![2, 3]);
        let functions = audio_functions(&raw);
        // The claim set before CAP2-1 cannot change the clock; the full one can.
        assert!(!owns_complete_audio_function(&functions, 1, &[0, 1]));
        assert!(!owns_complete_audio_function(&functions, 1, &[0, 1, 2]));
        assert!(owns_complete_audio_function(&functions, 1, &[0, 1, 2, 3]));
        // Registration admits exactly that set.
        let interfaces = raw_interfaces(&raw).unwrap();
        let ids = |ids: &[u8]| ids.iter().copied().collect::<HashSet<u8>>();
        let allowance = |claimed: &[u8]| {
            capture_claim_allowance(&raw, &interfaces, Speed::Full, &ids(claimed)).unwrap()
        };
        let (allowed, has_input) = allowance(&[0, 1, 2, 3]);
        assert!(has_input && ids(&[0, 1, 2, 3]).is_subset(&allowed));
        let (allowed, _) = allowance(&[0, 1, 2, 3, 4]);
        assert!(!ids(&[0, 1, 2, 3, 4]).is_subset(&allowed));
        // Function interfaces are allowed only beside a claimed input.
        let (allowed, has_input) = allowance(&[0, 2, 3]);
        assert!(!has_input && !ids(&[2, 3]).is_subset(&allowed));
        // A function with nothing else to claim, and UAC1 (no IAD), add none.
        assert!(capture_claim_sets(&configuration(0x20), Speed::Full)
            .unwrap()
            .2
            .is_empty());
        assert!(capture_claim_sets(&configuration(0), Speed::Full)
            .unwrap()
            .2
            .is_empty());
    }

    /// A full ADC3 function like the USB/IP `full-uac3-capture` fixture's:
    /// IAD 0..=3 (class AUDIO, FULL_ADC_3_0 subclass 1, protocol 0x30),
    /// AudioControl 0 with clock 9, playback interface 1 (OUT 0x01) and
    /// capture interface 2 (synchronous IN 0x82) on that clock, a
    /// MIDIStreaming interface 3, and a HID interface 4 outside the function.
    fn uac3_in_out_function_configuration() -> Vec<u8> {
        let mut raw = vec![9, 2, 0, 0, 5, 1, 0, 0x80, 50, 8, 11, 0, 4, 1, 1, 0x30, 0];
        raw.extend_from_slice(&[9, 4, 0, 0, 0, 1, 1, 0x30, 0]);
        raw.extend_from_slice(&[10, 0x24, 1, 1, 100, 0, 0, 0, 0, 0]);
        raw.extend_from_slice(&[12, 0x24, 0x0b, 9, 3, 7, 0, 0, 0, 0, 0, 0]);
        raw.extend_from_slice(&[
            20, 0x24, 2, 1, 1, 1, 0, 9, 0, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0,
        ]);
        raw.extend_from_slice(&[19, 0x24, 3, 3, 1, 3, 0, 1, 9, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        raw.extend_from_slice(&[
            20, 0x24, 2, 4, 1, 2, 0, 9, 0, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0,
        ]);
        raw.extend_from_slice(&[19, 0x24, 3, 5, 1, 1, 0, 4, 9, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        for (interface, terminal, endpoint) in [(1u8, 1u8, 0x01u8), (2, 5, 0x82)] {
            raw.extend_from_slice(&[9, 4, interface, 0, 0, 1, 2, 0x30, 0]);
            raw.extend_from_slice(&[9, 4, interface, 1, 1, 1, 2, 0x30, 0]);
            raw.extend_from_slice(&[
                23, 0x24, 1, terminal, 0, 0, 0, 0, 2, 0, 1, 0, 0, 0, 0, 0, 0, 0, 2, 16, 0, 0, 0,
            ]);
            raw.extend_from_slice(&[7, 5, endpoint, 0x0d, 48, 0, 1]);
            raw.extend_from_slice(&[10, 0x25, 1, 0, 0, 0, 0, 0, 0, 0]);
        }
        raw.extend_from_slice(&[9, 4, 3, 0, 0, 1, 3, 0, 0]);
        raw.extend_from_slice(&[9, 4, 4, 0, 0, 3, 0, 0, 0]);
        update_configuration_length(&mut raw);
        raw
    }

    // CAP2-1 for UAC3: Linux binds a UAC3 function's interfaces to its card
    // exactly as UAC2's, from the AudioControl interface's IAD
    // (references/linux/sound/usb/card.c:397-441, `case UAC_VERSION_3`), and
    // an ADC3 clock change needs every interface of that IAD claimed
    // (`adc3::adc3_function_streams`). A standalone capture is offered the
    // function's other interfaces, as for UAC2.
    #[test]
    fn standalone_capture_claims_the_whole_uac3_function() {
        let raw = uac3_in_out_function_configuration();
        let (controls, inputs, function) = capture_claim_sets(&raw, Speed::High).unwrap();
        assert_eq!(controls, vec![0]);
        assert_eq!(inputs, vec![2]);
        // The playback and MIDI interfaces of the IAD; never the HID outside it.
        assert_eq!(function, vec![1, 3]);
        // Registration admits exactly that set, and only beside a claimed input.
        let interfaces = raw_interfaces(&raw).unwrap();
        let ids = |ids: &[u8]| ids.iter().copied().collect::<HashSet<u8>>();
        let allowance = |claimed: &[u8]| {
            capture_claim_allowance(&raw, &interfaces, Speed::High, &ids(claimed)).unwrap()
        };
        let (allowed, has_input) = allowance(&[0, 1, 2, 3]);
        assert!(has_input && ids(&[0, 1, 2, 3]).is_subset(&allowed));
        let (allowed, _) = allowance(&[0, 1, 2, 3, 4]);
        assert!(!ids(&[0, 1, 2, 3, 4]).is_subset(&allowed));
        let (allowed, has_input) = allowance(&[0, 1, 3]);
        assert!(!has_input && !ids(&[1, 3]).is_subset(&allowed));
        // An IAD that is no ADC3 function (a reserved profile subclass) owns
        // no capture, so it offers nothing.
        let mut reserved = raw.clone();
        reserved[9 + 5] = 0x7f;
        assert!(capture_claim_sets(&reserved, Speed::High).is_err());
        // A function with nothing else to claim adds none.
        let mut alone = raw.clone();
        alone[9 + 3] = 3; // IAD: interfaces 0..=2.
        let playback = alone.windows(3).position(|w| w == [9, 4, 1]).unwrap();
        let capture = alone.windows(3).position(|w| w == [9, 4, 2]).unwrap();
        alone.drain(playback..capture);
        let midi = alone.windows(4).position(|w| w == [9, 4, 3, 0]).unwrap();
        alone.drain(midi..midi + 9);
        alone[4] = 3;
        update_configuration_length(&mut alone);
        assert!(capture_claim_sets(&alone, Speed::High)
            .unwrap()
            .2
            .is_empty());
    }

    #[test]
    fn malformed_descriptors_wrong_function_and_output_endpoint_are_rejected() {
        let mut raw = configuration(0);
        raw.pop();
        assert!(capture_candidates(&raw, 1, Speed::Full, 48_000, None).is_err());
        let mut raw = configuration(0);
        let offset = raw.windows(4).position(|w| w == [9, 5, 0x81, 5]).unwrap();
        raw[offset + 2] = 1;
        assert!(capture_candidates(&raw, 1, Speed::Full, 48_000, None)
            .unwrap()
            .is_empty());
        let mut raw = configuration(0x20);
        raw[9 + 3] = 1; // IAD no longer includes streaming interface 1.
        assert!(capture_candidates(&raw, 1, Speed::Full, 48_000, None)
            .unwrap()
            .is_empty());
    }

    fn completed_slot(index: usize, bytes: &[u8]) -> IsoTransferSlot {
        let mut slot = IsoTransferSlot::new(index, 1, bytes.len()).unwrap();
        slot.packet_sizes[0] = bytes.len();
        slot.submitted_bytes = bytes.len();
        slot.submitted_endpoint = 0x81;
        unsafe {
            let data = &mut *slot.user_data;
            data.buffer.copy_from_slice(bytes);
            let transfer = slot.transfer.as_mut();
            transfer.endpoint = 0x81;
            transfer.length = bytes.len() as i32;
            transfer.num_iso_packets = 1;
            transfer.buffer = data.buffer.as_mut_ptr();
            let descriptor = &mut *transfer.iso_packet_desc.as_mut_ptr();
            descriptor.length = bytes.len() as u32;
            descriptor.actual_length = bytes.len() as u32;
            descriptor.status = LIBUSB_TRANSFER_COMPLETED;
        }
        slot
    }

    #[test]
    fn capture_lock_delay_counts_short_whole_frames_and_resets_on_malformed_packets() {
        let mut slot = completed_slot(0, &[0; 8]);
        let mut scratch = [CapturePacket {
            requested_bytes: 0,
            actual_bytes: 0,
            succeeded: false,
        }];
        let mut gate =
            endpoint_lock::LockDelayGate::new(Some(endpoint_lock::LockDelay::PcmSampleFrames(3)));
        unsafe {
            (*slot.transfer.as_mut().iso_packet_desc.as_mut_ptr()).actual_length = 4;
        }
        let (stats, result) = discard_lock_delay_capture(
            &slot,
            LIBUSB_TRANSFER_COMPLETED,
            &mut scratch,
            4,
            1000,
            true,
            &mut gate,
        );
        result.unwrap();
        assert_eq!(stats.short_packets, 1);
        assert_eq!(stats.captured_frames, 1);
        assert_eq!(stats.proof_suppressed_frames, 1);
        assert!(gate.pending());
        unsafe {
            (*slot.transfer.as_mut().iso_packet_desc.as_mut_ptr()).actual_length = 3;
        }
        let (stats, result) = discard_lock_delay_capture(
            &slot,
            LIBUSB_TRANSFER_COMPLETED,
            &mut scratch,
            4,
            1000,
            true,
            &mut gate,
        );
        result.unwrap();
        assert_eq!(stats.malformed_packets, 1);
        unsafe {
            (*slot.transfer.as_mut().iso_packet_desc.as_mut_ptr()).actual_length = 8;
        }
        discard_lock_delay_capture(
            &slot,
            LIBUSB_TRANSFER_COMPLETED,
            &mut scratch,
            4,
            1000,
            true,
            &mut gate,
        )
        .1
        .unwrap();
        assert!(gate.pending()); // Two frames after the malformed interval.
        let (stats, result) = discard_lock_delay_capture(
            &slot,
            LIBUSB_TRANSFER_COMPLETED,
            &mut scratch,
            4,
            1000,
            true,
            &mut gate,
        );
        result.unwrap();
        assert!(!gate.pending());
        assert_eq!(stats.captured_frames, 2); // Satisfying URB is suppressed too.
        assert_eq!(stats.proof_suppressed_frames, 2);
    }

    #[test]
    fn capture_lock_delay_requires_timing_and_preserves_packet_detach() {
        let mut slot = completed_slot(0, &[0; 8]);
        let mut scratch = [CapturePacket {
            requested_bytes: 0,
            actual_bytes: 0,
            succeeded: false,
        }];
        let mut gate =
            endpoint_lock::LockDelayGate::new(Some(endpoint_lock::LockDelay::Milliseconds(2)));
        discard_lock_delay_capture(
            &slot,
            LIBUSB_TRANSFER_COMPLETED,
            &mut scratch,
            4,
            1000,
            true,
            &mut gate,
        )
        .1
        .unwrap();
        discard_lock_delay_capture(
            &slot,
            LIBUSB_TRANSFER_COMPLETED,
            &mut scratch,
            4,
            1000,
            false,
            &mut gate,
        )
        .1
        .unwrap();
        discard_lock_delay_capture(
            &slot,
            LIBUSB_TRANSFER_COMPLETED,
            &mut scratch,
            4,
            1000,
            true,
            &mut gate,
        )
        .1
        .unwrap();
        assert!(gate.pending());
        unsafe {
            (*slot.transfer.as_mut().iso_packet_desc.as_mut_ptr()).status =
                LIBUSB_TRANSFER_NO_DEVICE;
        }
        let (stats, result) = discard_lock_delay_capture(
            &slot,
            LIBUSB_TRANSFER_COMPLETED,
            &mut scratch,
            4,
            1000,
            true,
            &mut gate,
        );
        assert!(matches!(result, Err(Error::DeviceLost)));
        assert_eq!(stats.failed_packets, 1);
        unsafe {
            (*slot.transfer.as_mut().iso_packet_desc.as_mut_ptr()).status =
                LIBUSB_TRANSFER_COMPLETED;
        }
        discard_lock_delay_capture(
            &slot,
            LIBUSB_TRANSFER_COMPLETED,
            &mut scratch,
            4,
            1000,
            true,
            &mut gate,
        )
        .1
        .unwrap();
        assert!(gate.pending());
    }

    fn publish(slot: &IsoTransferSlot) {
        unsafe {
            let user_data = &*slot.user_data;
            user_data.completion.reset();
            *user_data.completion.status.lock().unwrap() = Some(LIBUSB_TRANSFER_COMPLETED);
            user_data.completion.publish_for_test();
        }
    }

    #[test]
    fn feedforward_completion_rejects_stall_detach_short_and_late_reports() {
        let payload = [0, 0, 6, 0];
        let mut slot = completed_slot(0, &payload);
        let start = Instant::now();
        slot.submitted_at = Some(start);
        let deadline = Duration::from_millis(100);
        let mut scratch = [CapturePacket {
            requested_bytes: 0,
            actual_bytes: 0,
            succeeded: false,
        }];
        assert!(validate_feedforward_slot(
            &slot,
            LIBUSB_TRANSFER_COMPLETED,
            start + deadline / 2,
            deadline,
            4,
            &payload,
            &mut scratch
        )
        .is_ok());
        assert!(validate_feedforward_slot(
            &slot,
            LIBUSB_TRANSFER_COMPLETED,
            start + deadline,
            deadline,
            4,
            &payload,
            &mut scratch
        )
        .is_err());
        assert!(validate_feedforward_slot(
            &slot,
            LIBUSB_TRANSFER_STALL,
            start,
            deadline,
            4,
            &payload,
            &mut scratch
        )
        .is_err());
        assert_eq!(
            validate_feedforward_slot(
                &slot,
                LIBUSB_TRANSFER_NO_DEVICE,
                start,
                deadline,
                4,
                &payload,
                &mut scratch
            ),
            Err(Error::DeviceLost)
        );
        unsafe {
            (*slot.transfer.as_mut().iso_packet_desc.as_mut_ptr()).actual_length = 3;
        }
        assert!(validate_feedforward_slot(
            &slot,
            LIBUSB_TRANSFER_COMPLETED,
            start,
            deadline,
            4,
            &payload,
            &mut scratch
        )
        .is_err());
        unsafe {
            (*slot.transfer.as_mut().iso_packet_desc.as_mut_ptr()).status =
                LIBUSB_TRANSFER_NO_DEVICE;
        }
        assert_eq!(
            validate_feedforward_slot(
                &slot,
                LIBUSB_TRANSFER_COMPLETED,
                start,
                deadline,
                4,
                &payload,
                &mut scratch
            ),
            Err(Error::DeviceLost)
        );
    }

    #[test]
    fn reordered_real_iso_descriptors_deliver_in_submission_order() {
        let slots = vec![completed_slot(0, &[1, 2]), completed_slot(1, &[3, 4])];
        let mut order = VecDeque::from([0, 1]);
        let mut buffer = CaptureBuffer::new(
            CaptureFormat::pcm(48_000, 16, 2, ChannelMap::uac1(1, 0).unwrap()).unwrap(),
            4,
        )
        .unwrap();
        let mut scratch = [CapturePacket {
            requested_bytes: 0,
            actual_bytes: 0,
            succeeded: false,
        }];
        publish(&slots[1]);
        assert_eq!(oldest_ready_capture(&order, &slots), None);
        publish(&slots[0]);
        while let Some(index) = oldest_ready_capture(&order, &slots) {
            ingest_slot(
                &slots[index],
                LIBUSB_TRANSFER_COMPLETED,
                &mut buffer,
                &mut scratch,
            )
            .unwrap();
            order.pop_front();
        }
        let mut output = [0; 4];
        assert_eq!(buffer.read(&mut output), Ok(2));
        assert_eq!(output, [1, 2, 3, 4]);
        assert_eq!(buffer.state(), CaptureState::Active);
    }

    #[test]
    fn iso_adapter_rejects_mutation_and_reports_disconnect_without_host_overrun() {
        let mut slot = completed_slot(0, &[1, 2]);
        let mut buffer = CaptureBuffer::new(
            CaptureFormat::pcm(48_000, 16, 2, ChannelMap::uac1(1, 0).unwrap()).unwrap(),
            4,
        )
        .unwrap();
        let mut scratch = [CapturePacket {
            requested_bytes: 0,
            actual_bytes: 0,
            succeeded: false,
        }];
        unsafe {
            slot.transfer.as_mut().endpoint = 0x82;
        }
        assert!(ingest_slot(&slot, LIBUSB_TRANSFER_COMPLETED, &mut buffer, &mut scratch).is_err());
        assert_eq!(buffer.available_frames(), 0);
        assert_eq!(buffer.stats().malformed_completions, 1);
        assert_eq!(
            ingest_slot(&slot, LIBUSB_TRANSFER_NO_DEVICE, &mut buffer, &mut scratch),
            Err(Error::DeviceLost)
        );
        assert_eq!(buffer.stats().failed_transfers, 1);
        assert_eq!(buffer.stats().missing_frames, 0);
        assert_eq!(buffer.stats().overrun_frames, 0);
    }
    #[test]
    fn duplex_ring_exact_capacity_and_sequence_wrap() {
        for capacity in [1, 3, 5] {
            let ring = CaptureSpsc::new(capacity, 1).unwrap();
            for cycle in 0..8u8 {
                let input: Vec<u8> = (0..capacity + 1).map(|i| cycle * 10 + i as u8).collect();
                assert_eq!(ring.push_packet(&input), Ok(capacity));
                assert_eq!(ring.available_frames(), capacity);
                assert_eq!(ring.push_packet(&[200]), Ok(0));
                let mut first = [0];
                assert_eq!(ring.read(&mut first), Ok(1));
                assert_eq!(first[0], input[0]);
                assert_eq!(ring.push_packet(&[201]), Ok(1));
                let mut rest = vec![0; capacity];
                assert_eq!(ring.read(&mut rest), Ok(capacity));
                assert_eq!(&rest[..capacity - 1], &input[1..capacity]);
                assert_eq!(rest[capacity - 1], 201);
            }
            ring.deferred.finish(true);
            assert_eq!(
                ring.read(&mut [0]),
                Err(crate::capture::CaptureError::Failed)
            );
        }
    }

    #[test]
    fn duplex_ring_unpublished_read_keeps_owned_frames_until_release() {
        let ring = CaptureSpsc::new(3, 1).unwrap();
        ring.bytes[0].store(99, Ordering::Relaxed);
        assert_eq!(ring.available_frames(), 0); // Bytes alone are not published.
        assert_eq!(ring.push_packet(&[1, 2]), Ok(2));
        // Model the consumer paused after copying one byte but before publishing.
        let guard = ring.consumer.lock();
        let copied = ring.bytes[0].load(Ordering::Relaxed);
        assert_eq!(ring.push_packet(&[3, 4]), Ok(1));
        assert_eq!(copied, 1);
        assert_eq!(ring.bytes[0].load(Ordering::Relaxed), 1);
        ring.read_seq.store(1, Ordering::Release);
        drop(guard);
        assert_eq!(ring.push_packet(&[4, 5]), Ok(1));
        let mut output = [0; 3];
        assert_eq!(ring.read(&mut output), Ok(3));
        assert_eq!(output, [2, 3, 4]);
    }

    #[test]
    fn duplex_keeps_the_whole_frames_of_a_ragged_packet() {
        // CAP-4: retire_capture_urb trims to whole frames (pcm.c:1364-1366).
        let endpoint = capture_candidates(&configuration(0), 1, Speed::Full, 48_000, None)
            .unwrap()
            .remove(0);
        let attachment = duplex::Attachment::new(endpoint, false, 1).unwrap();
        let reader = attachment.reader(Arc::new(AtomicBool::new(false)));
        let bytes: Vec<u8> = (1..=12).collect(); // stereo 24-bit: two frames
        let mut slot = completed_slot(0, &bytes);
        unsafe {
            // One frame and a three-byte tail.
            (*slot.transfer.as_mut().iso_packet_desc.as_mut_ptr()).actual_length = 9;
        }
        let mut scratch = [CapturePacket {
            requested_bytes: 0,
            actual_bytes: 0,
            succeeded: false,
        }];
        attachment
            .ingest(&slot, LIBUSB_TRANSFER_COMPLETED, &mut scratch)
            .unwrap();
        let mut output = [0; 12];
        assert_eq!(reader.read(&mut output), Ok(1));
        assert_eq!(output[..6], bytes[..6]);
        let stats = reader.stats();
        assert_eq!((stats.captured_frames, stats.malformed_packets), (1, 1));
    }

    #[test]
    fn duplex_reader_contention_preserves_capacity_without_blocking_completion_or_finish() {
        for shared_implicit in [false, true] {
            let endpoint = capture_candidates(&configuration(0), 1, Speed::Full, 48_000, None)
                .unwrap()
                .remove(0);
            let attachment = duplex::Attachment::new(endpoint, shared_implicit, 1).unwrap();
            let mut reader = attachment.reader(Arc::new(AtomicBool::new(false)));
            let retirement = attachment.retirement_guard();
            let mut slot = completed_slot(0, &[1; 12]); // stereo 24-bit: two frames
            let mut scratch = [CapturePacket {
                requested_bytes: 0,
                actual_bytes: 0,
                succeeded: false,
            }];
            attachment
                .ingest(&slot, LIBUSB_TRANSFER_COMPLETED, &mut scratch)
                .unwrap();
            assert_eq!(reader.read(&mut [0; 6]), Ok(1));

            // Deliberately retain the reader lock on this thread. Any blocking
            // worker append or finish would deadlock here, before OUT resumes.
            let CapturePresentation::Duplex(ring) = &reader.presentation else {
                unreachable!()
            };
            let held = ring.consumer.lock();
            attachment
                .ingest(&slot, LIBUSB_TRANSFER_COMPLETED, &mut scratch)
                .unwrap();
            unsafe {
                (*slot.transfer.as_mut().iso_packet_desc.as_mut_ptr()).actual_length = 6;
            }
            attachment
                .ingest(&slot, LIBUSB_TRANSFER_COMPLETED, &mut scratch)
                .unwrap();
            unsafe {
                (*slot.transfer.as_mut().iso_packet_desc.as_mut_ptr()).actual_length = 0;
            }
            attachment
                .ingest(&slot, LIBUSB_TRANSFER_COMPLETED, &mut scratch)
                .unwrap();
            unsafe {
                (*slot.transfer.as_mut().iso_packet_desc.as_mut_ptr()).actual_length = 5;
            }
            attachment
                .ingest(&slot, LIBUSB_TRANSFER_COMPLETED, &mut scratch)
                .unwrap();
            unsafe {
                (*slot.transfer.as_mut().iso_packet_desc.as_mut_ptr()).status =
                    LIBUSB_TRANSFER_NO_DEVICE;
            }
            assert_eq!(
                attachment.ingest(&slot, LIBUSB_TRANSFER_COMPLETED, &mut scratch),
                Err(Error::DeviceLost)
            );
            assert_eq!(
                attachment.ingest(&slot, LIBUSB_TRANSFER_NO_DEVICE, &mut scratch),
                Err(Error::DeviceLost)
            );
            unsafe {
                slot.transfer.as_mut().endpoint = 0x82;
            }
            assert!(attachment
                .ingest(&slot, LIBUSB_TRANSFER_COMPLETED, &mut scratch)
                .is_err());
            attachment.reordered();
            attachment.finish(Some(Error::DeviceLost));
            drop(retirement);
            assert!(reader.retired.as_ref().unwrap().load(Ordering::Acquire));
            drop(held);

            let stats = reader.stats();
            assert_eq!(stats.captured_frames, 5);
            assert_eq!(stats.delivered_frames, 1);
            assert_eq!(stats.overrun_frames, 3);
            assert_eq!(stats.contention_frames, 0);
            assert_eq!(stats.empty_packets, 1);
            assert_eq!(stats.short_packets, 1);
            assert_eq!(stats.malformed_packets, 1);
            assert_eq!(stats.failed_packets, 1);
            assert_eq!(stats.failed_transfers, 1);
            assert_eq!(stats.malformed_completions, 1);
            assert_eq!(stats.reordered_completions, 1);
            assert_eq!(stats.missing_frames, 0);
            assert_eq!(stats.device_position_frames(), 5);
            assert_eq!(
                stats.captured_frames,
                stats.delivered_frames
                    + reader.available_frames() as u64
                    + stats.overrun_frames
                    + stats.contention_frames
            );
            assert_eq!(reader.state(), CaptureState::Failed);
            assert_eq!(reader.error.lock().clone(), Some(Error::DeviceLost));
            reader.stop().unwrap();
        }
    }
}

#[cfg(test)]
mod capture_geometry_tests {
    use super::*;

    #[test]
    fn extended_capture_queue_checks_host_and_libusb_lengths_before_allocation() {
        let geometry = IsoQueueGeometry::for_stream(125, 16, 8);
        assert_eq!(
            capture_queue_bytes(98_303, geometry).unwrap(),
            98_303 * geometry.packets_per_transfer
        );
        assert!(matches!(
            capture_queue_bytes(0, geometry),
            Err(Error::Unsupported { .. })
        ));
        assert!(matches!(
            capture_queue_bytes(usize::MAX, geometry),
            Err(Error::Unsupported { .. })
        ));
        assert!(matches!(
            capture_queue_bytes(i32::MAX as usize, geometry),
            Err(Error::Unsupported { .. })
        ));
        let too_many = IsoQueueGeometry {
            transfer_slots: 256,
            ..geometry
        };
        assert!(matches!(
            capture_queue_bytes(4, too_many),
            Err(Error::Unsupported { .. })
        ));
        let overflow = IsoQueueGeometry {
            transfer_slots: usize::MAX,
            ..geometry
        };
        assert!(matches!(
            capture_queue_bytes(98_303, overflow),
            Err(Error::Unsupported { .. })
        ));
    }
}

#[cfg(test)]
mod uac1_capture_rate_tests {
    use super::*;
    use crate::{DacConfig, DeviceInfo};

    fn with_device<T>(config: DacConfig, vendor: u16, product: u16, test: impl FnOnce() -> T) -> T {
        let context = super::super::context::SessionContext::unregistered();
        let _entered = context.enter();
        crate::settings::install(crate::settings::Settings::for_device(
            config,
            &DeviceInfo::new(vendor, product, "capture"),
        ));
        crate::settings::install_descriptor_identity(vendor, product, 0x0100);
        test()
    }

    fn unverified(result: Result<bool, Error>) -> Option<Option<u32>> {
        match result {
            Err(Error::ClockUnverified {
                requested_hz: 48_000,
                reported_hz,
            }) => Some(reported_hz),
            _ => None,
        }
    }

    fn swap_policy() -> DacConfig {
        DacConfig {
            quirk_policy: crate::QuirkPolicy::SourceBacked,
            ..DacConfig::default()
        }
    }

    /// The UAC2 capture endpoint of `tests::configuration(0x20)`, as
    /// discovery parses it from the descriptors.
    fn uac2_endpoint() -> CaptureEndpoint {
        super::tests::uac2_capture_endpoint()
    }

    // CLK-5: on a SWAP_RATES device (NUX NAI-24, 3703:2000, SourceBacked
    // only) Linux sends the partner rate in the SAM_FREQ SET_CUR
    // (references/linux/sound/usb/clock.c:612-613) and only logs a raw GET_CUR
    // mismatch (clock.c:672-677). UAC2 capture and duplex input now take the
    // honest path, as playback does: one swapped SET, no read-back proof, the
    // rate-unverified tier. The check open_capture, duplex::prepare_endpoint
    // and the activation run before any clock or alternate write admits the
    // UAC2 endpoint discovery found. UAC3 still refuses: the ADC3 clock writer
    // does not swap. UAC1 (no clock entity) and vendor PCM are unaffected.
    #[test]
    fn a_swap_rates_device_admits_uac2_capture_before_any_clock_write() {
        with_device(swap_policy(), 0x3703, 0x2000, || {
            let endpoint = uac2_endpoint();
            assert_eq!(endpoint.protocol, 0x20);
            assert_eq!(swap_rates_capture_preflight(&endpoint), Ok(()));
            let uac3 = CaptureEndpoint {
                protocol: 0x30,
                ..endpoint.clone()
            };
            assert!(matches!(
                swap_rates_capture_preflight(&uac3),
                Err(Error::Unsupported { .. })
            ));
            let uac1 = CaptureEndpoint {
                protocol: 0,
                ..endpoint
            };
            assert_eq!(swap_rates_capture_preflight(&uac1), Ok(()));
        });
        // The row is source-backed: the default policy does not swap.
        with_device(DacConfig::default(), 0x3703, 0x2000, || {
            assert!(!clock::swap_base_rates());
            assert_eq!(swap_rates_capture_preflight(&uac2_endpoint()), Ok(()));
        });
        with_device(swap_policy(), 0x1209, 0x0001, || {
            assert!(!clock::swap_base_rates());
        });
    }

    // CAP2-3: Linux synchronises the Behringer FCA1616's capture to OUT 0x01
    // and runs it with silence whenever capture runs (implicit.c:77-81,
    // 362-371; pcm.c:298-305). Under the source-backed tier standalone
    // capture now plans that companion before any write and the worker runs
    // it with digital silence; the default tier opens as before, without it.
    #[test]
    fn fca1616_standalone_capture_runs_a_silent_companion_out() {
        let endpoint = uac2_endpoint();
        let out = |interface| capture_sync::CompanionAlternate {
            interface,
            alternate: 1,
            protocol: 0x20,
            isochronous_out: true,
            interval: 1,
            service_us: 1_000,
            max_packet_bytes: 512,
            format: Some(StreamingInterfaceFormat {
                format_tag: FORMAT_TAG_PCM,
                uac2_formats: Some(1),
                native_dsd: None,
                channels: endpoint.format.channels(),
                subslot_size: endpoint.format.subslot_bytes(),
                bit_resolution: endpoint.format.valid_bits(),
                terminal_link: Some(4),
                is_uac1: false,
                sample_rate_ranges: vec![],
            }),
            rate_rule: None,
        };
        let same_clock: &dyn Fn(&capture_sync::CompanionAlternate) -> bool = &|_| true;
        let shape = capture_sync::CaptureShape::of(&endpoint);
        with_device(swap_policy(), 0x1397, 0x0004, || {
            assert_eq!(settings().capture_sync_output(), Some(0x01));
            let address = capture_sync::sync_output_for(&settings(), &endpoint).unwrap();
            let companion =
                capture_sync::plan_from(address, &[out(2)], shape, same_clock, &[0, 1, 2]).unwrap();
            assert_eq!(
                (companion.interface, companion.alternate, companion.address),
                (2, 1, 0x01)
            );
            // The worker services it with nominal silence before capture.
            let mut pool = NominalCapturePool::for_capture(&endpoint, Some(companion))
                .unwrap()
                .expect("a companion pool");
            assert_eq!(pool.output, companion);
            let payload = output::nominal_pcm_silence(
                &mut pool.scheduler,
                companion.max_packet_bytes,
                companion.stride(),
                0,
                0,
            )
            .unwrap();
            assert!(payload.transfer_buffer.iter().all(|&byte| byte == 0));
            assert!(!pool.primed());
            // Its interface must be claimed with the capture's function.
            assert!(matches!(
                capture_sync::plan_from(address, &[out(2)], shape, same_clock, &[0, 1]),
                Err(Error::Unsupported { reason, .. }) if reason.contains("not claimed")
            ));
            // A vendor PCM capture keeps its own companion.
            let vendor = CaptureEndpoint {
                vendor_pcm: Some(super::tests::roland_capture_profile()),
                ..endpoint.clone()
            };
            assert_eq!(capture_sync::sync_output_for(&settings(), &vendor), None);
        });
        // The default tier applies no source-backed fact: no companion.
        with_device(DacConfig::default(), 0x1397, 0x0004, || {
            assert_eq!(capture_sync::sync_output_for(&settings(), &endpoint), None);
            assert!(NominalCapturePool::for_capture(&endpoint, None)
                .unwrap()
                .is_none());
        });
        // Exact identity: the other Behringer rows are unaffected.
        with_device(swap_policy(), 0x1397, 0x0507, || {
            assert_eq!(settings().capture_sync_output(), None);
            assert_eq!(capture_sync::sync_output_for(&settings(), &endpoint), None);
        });
    }

    // Quirk::RequireVerifiedRate refuses before any write, as on playback
    // (`Settings::allow_unusable_clock_readback`); the host's
    // require_verified_rate alone does not (ruling 9, the opt-in row).
    #[test]
    fn require_verified_rate_still_refuses_swap_rates_capture() {
        let strict = DacConfig {
            quirks: vec![crate::config::QuirkOverride {
                vendor_id: 0x3703,
                product_id: 0x2000,
                name_contains: None,
                quirks: vec![crate::Quirk::RequireVerifiedRate],
            }],
            ..swap_policy()
        };
        with_device(strict, 0x3703, 0x2000, || {
            assert!(clock::swap_base_rates());
            assert!(matches!(
                swap_rates_capture_preflight(&uac2_endpoint()),
                Err(Error::ClockUnverified {
                    requested_hz: 48_000,
                    reported_hz: None
                })
            ));
            assert!(swap_capture_gate(48_000, false).is_err());
        });
        with_device(swap_policy(), 0x3703, 0x2000, || {
            assert!(settings().require_verified_rate());
            assert_eq!(swap_capture_gate(48_000, false), Ok(()));
            // A multiplied clock refuses either way.
            assert!(swap_capture_gate(48_000, true).is_err());
        });
    }

    #[derive(Default)]
    struct SwapActivation {
        validity: Option<Result<bool, String>>,
        raw: u32,
        unavailable: bool,
        route_changed: bool,
        steps: Vec<&'static str>,
    }
    impl SwapCaptureActivation for SwapActivation {
        fn validity(&mut self) -> Option<Result<bool, String>> {
            self.steps.push("validity");
            self.validity.clone()
        }
        fn read_raw(&mut self) -> Result<u32, String> {
            self.steps.push("get_cur");
            Ok(self.raw)
        }
        fn activate(&mut self) -> Result<bool, Error> {
            self.steps.push("set_interface");
            Ok(!self.unavailable)
        }
        fn route_unchanged(&mut self) -> bool {
            self.steps.push("route");
            !self.route_changed
        }
    }

    // The activation after the swapped SET: the raw read-back (equal to the
    // request or not) is never proof, so the stream is rate-unverified
    // (`rate_verified` false through the playback gate, `rate_gate`). Clock
    // Validity FALSE still refuses, as Linux returns -ENXIO (clock.c:692-694).
    #[test]
    fn swap_rates_capture_activates_rate_unverified_whatever_get_cur_reads() {
        with_device(swap_policy(), 0x3703, 0x2000, || {
            for raw in [48_000, 44_100, 0] {
                let mut io = SwapActivation {
                    raw,
                    ..Default::default()
                };
                assert_eq!(
                    activate_swap_capture(&mut io, 48_000, false),
                    Ok(CaptureActivation::Active {
                        rate_verified: false
                    })
                );
                assert!(io.steps.contains(&"set_interface"));
            }
            let mut valid = SwapActivation {
                validity: Some(Ok(true)),
                ..Default::default()
            };
            assert!(matches!(
                activate_swap_capture(&mut valid, 48_000, false),
                Ok(CaptureActivation::Active {
                    rate_verified: false
                })
            ));
            for validity in [Ok(false), Err("stall".to_string())] {
                let mut io = SwapActivation {
                    validity: Some(validity),
                    ..Default::default()
                };
                assert!(matches!(
                    activate_swap_capture(&mut io, 48_000, false),
                    Err(Error::ClockUnverified { .. })
                ));
                assert!(!io.steps.contains(&"set_interface"));
            }
            let mut unavailable = SwapActivation {
                unavailable: true,
                ..Default::default()
            };
            assert_eq!(
                activate_swap_capture(&mut unavailable, 48_000, false),
                Ok(CaptureActivation::Unavailable)
            );
            let mut drifted = SwapActivation {
                route_changed: true,
                ..Default::default()
            };
            assert!(matches!(
                activate_swap_capture(&mut drifted, 48_000, false),
                Err(Error::InvalidState(_))
            ));
            let mut multiplied = SwapActivation::default();
            assert!(activate_swap_capture(&mut multiplied, 48_000, true).is_err());
            assert!(!multiplied.steps.contains(&"set_interface"));
        });
    }

    // CAP-1: the Logitech HD Pro Webcam C920 (046d:08e5) carries
    // GET_SAMPLE_RATE (references/linux/sound/usb/quirks.c:2538-2539), so
    // Linux never reads its rate (clock.c:495-498) and records. Its
    // acknowledged SET is admitted in the playback open's unverified tier
    // under the default config; a failed SET with no proof and a different
    // positive rate still refuse.
    #[test]
    fn a_get_sample_rate_webcam_captures_unverified_by_default() {
        with_device(DacConfig::default(), 0x046d, 0x08e5, || {
            assert!(settings().require_verified_rate());
            assert_eq!(uac1_capture_rate_admission(true, None, 48_000), Ok(false));
            // A zero reply is no rate either (clock.c:514-519).
            assert_eq!(
                uac1_capture_rate_admission(true, Some(0), 48_000),
                Ok(false)
            );
            assert_eq!(
                unverified(uac1_capture_rate_admission(false, None, 48_000)),
                Some(None)
            );
            assert_eq!(
                unverified(uac1_capture_rate_admission(true, Some(44_100), 48_000)),
                Some(Some(44_100))
            );
            // An exact read-back of a stalled SET is still proof.
            assert_eq!(
                uac1_capture_rate_admission(false, Some(48_000), 48_000),
                Ok(true)
            );
        });
    }

    // A device with no row keeps the playback rule: by default an unusable
    // read-back refuses; the host's opt-outs admit it unverified.
    #[test]
    fn an_unlisted_uac1_mic_follows_the_playback_rate_gate() {
        with_device(DacConfig::default(), 0x1209, 0x0001, || {
            assert_eq!(
                unverified(uac1_capture_rate_admission(true, None, 48_000)),
                Some(None)
            );
            assert_eq!(
                uac1_capture_rate_admission(true, Some(48_000), 48_000),
                Ok(true)
            );
        });
        let relaxed = DacConfig {
            require_verified_rate: false,
            ..DacConfig::default()
        };
        with_device(relaxed, 0x1209, 0x0001, || {
            assert_eq!(uac1_capture_rate_admission(true, None, 48_000), Ok(false));
            assert!(unverified(uac1_capture_rate_admission(false, None, 48_000)).is_some());
        });
        let policy = DacConfig {
            clock_readback_policy:
                crate::config::ClockReadbackPolicy::AllowUnusableAfterSuccessfulSet,
            ..DacConfig::default()
        };
        with_device(policy, 0x1209, 0x0001, || {
            assert_eq!(uac1_capture_rate_admission(true, None, 48_000), Ok(false));
        });
    }

    // CAP2-2: a UAC2 capture clock's read-back and Clock Validity go through
    // the playback gate. By default an unusable read-back or a FALSE validity
    // refuses, as before; the host's opt-outs admit an acknowledged SET with
    // an unusable read-back (and SkipClockValidation or
    // requireVerifiedRate = false a FALSE validity) rate-unverified. A
    // positive mismatch, a multiplied clock without exact evidence, no SET,
    // and Quirk::RequireVerifiedRate still refuse.
    #[test]
    fn uac2_capture_follows_the_playback_rate_gate() {
        with_device(DacConfig::default(), 0x1209, 0x0001, || {
            assert_eq!(
                v2v3_capture_rate_admission(48_000, Some(48_000), true, false, false, false),
                Ok(true)
            );
            assert_eq!(
                v2v3_capture_rate_admission(48_000, Some(48_000), false, false, true, false),
                Ok(true)
            );
            for reported in [None, Some(0)] {
                assert_eq!(
                    unverified(v2v3_capture_rate_admission(
                        48_000, reported, true, false, false, false
                    )),
                    Some(None)
                );
            }
            assert!(unverified(v2v3_capture_rate_admission(
                48_000,
                Some(48_000),
                true,
                true,
                false,
                false
            ))
            .is_some());
            // A 48 kHz root under a 2:1 path is not 96 kHz wire timing.
            assert!(
                v2v3_capture_rate_admission(96_000, Some(48_000), true, false, true, false)
                    .is_err()
            );
            // CLK-7: behind a pass-through multiplier even an exact read-back
            // is not verification, and the default refuses it.
            assert!(
                v2v3_capture_rate_admission(48_000, Some(48_000), true, false, true, true).is_err()
            );
        });
        let relaxed = DacConfig {
            require_verified_rate: false,
            ..DacConfig::default()
        };
        with_device(relaxed.clone(), 0x1209, 0x0001, || {
            assert_eq!(
                v2v3_capture_rate_admission(48_000, Some(48_000), true, false, true, true),
                Ok(false)
            );
            assert!(
                v2v3_capture_rate_admission(48_000, Some(44_100), true, false, true, true).is_err()
            );
        });
        let policy = DacConfig {
            clock_readback_policy:
                crate::config::ClockReadbackPolicy::AllowUnusableAfterSuccessfulSet,
            ..DacConfig::default()
        };
        for config in [relaxed.clone(), policy] {
            with_device(config, 0x1209, 0x0001, || {
                for reported in [None, Some(0)] {
                    assert_eq!(
                        v2v3_capture_rate_admission(48_000, reported, true, false, false, false),
                        Ok(false)
                    );
                }
                assert_eq!(
                    unverified(v2v3_capture_rate_admission(
                        48_000,
                        Some(44_100),
                        true,
                        false,
                        false,
                        false
                    )),
                    Some(Some(44_100))
                );
                assert!(unverified(v2v3_capture_rate_admission(
                    48_000, None, false, false, false, false
                ))
                .is_some());
                assert!(unverified(v2v3_capture_rate_admission(
                    48_000, None, true, false, true, false
                ))
                .is_some());
                assert!(clock::capture_unverified_rate_admitted(false));
                assert!(!clock::capture_unverified_rate_admitted(true));
            });
        }
        // A FALSE validity with an exact read-back: requireVerifiedRate =
        // false or SkipClockValidation admit it unverified (ruling 7).
        with_device(relaxed, 0x1209, 0x0001, || {
            assert_eq!(
                v2v3_capture_rate_admission(48_000, Some(48_000), true, true, false, false),
                Ok(false)
            );
            assert!(
                v2v3_capture_rate_admission(48_000, Some(48_000), true, true, true, false).is_err()
            );
        });
        let skip = DacConfig {
            quirks: vec![crate::config::QuirkOverride {
                vendor_id: 0x1209,
                product_id: 0x0001,
                name_contains: None,
                quirks: vec![crate::Quirk::SkipClockValidation],
            }],
            ..DacConfig::default()
        };
        with_device(skip, 0x1209, 0x0001, || {
            assert_eq!(
                v2v3_capture_rate_admission(48_000, Some(48_000), false, true, false, false),
                Ok(false)
            );
            assert_eq!(
                v2v3_capture_rate_admission(48_000, None, true, false, false, false),
                Ok(false)
            );
        });
        let strict = DacConfig {
            require_verified_rate: false,
            quirks: vec![crate::config::QuirkOverride {
                vendor_id: 0x1209,
                product_id: 0x0001,
                name_contains: None,
                quirks: vec![crate::Quirk::RequireVerifiedRate],
            }],
            ..DacConfig::default()
        };
        with_device(strict, 0x1209, 0x0001, || {
            assert!(unverified(v2v3_capture_rate_admission(
                48_000, None, true, false, false, false
            ))
            .is_some());
            assert!(
                v2v3_capture_rate_admission(48_000, Some(48_000), true, true, false, false)
                    .is_err()
            );
            assert!(!clock::capture_unverified_rate_admitted(false));
        });
    }

    // Quirk::RequireVerifiedRate refuses either way, as on playback.
    #[test]
    fn require_verified_rate_quirk_refuses_an_unread_capture_rate() {
        let strict = DacConfig {
            quirks: vec![crate::config::QuirkOverride {
                vendor_id: 0x046d,
                product_id: 0x08e5,
                name_contains: None,
                quirks: vec![crate::Quirk::RequireVerifiedRate],
            }],
            ..DacConfig::default()
        };
        with_device(strict, 0x046d, 0x08e5, || {
            assert!(unverified(uac1_capture_rate_admission(true, None, 48_000)).is_some());
        });
    }
}
