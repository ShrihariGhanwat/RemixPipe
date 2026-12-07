//! Dormant Pioneer and Roland PCM models; this release admits standard UAC only.
use super::*;

// Release boundary: these models were not shipped by the shared ALSA baseline.
// Keep the source models for offline work, with no feature/runtime opt-in.
const VENDOR_PCM_RELEASED: bool = false;

fn require_vendor_pcm_release() -> Result<(), Error> {
    if VENDOR_PCM_RELEASED {
        Ok(())
    } else {
        Err(Error::Unsupported {
            reason: "proprietary vendor PCM is not available in this release".into(),
            offered: vec![],
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct VendorEndpoint {
    pub(super) address: u8,
    pub(super) interval: u8,
    pub(super) service_us: u32,
    pub(super) max_packet_bytes: usize,
    pub(super) channels: u16,
    pub(super) subslot_bytes: u8,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct VendorPcm {
    pub(super) vendor_id: u16,
    pub(super) product_id: u16,
    pub(super) configuration_number: u8,
    pub(super) interface_number: u8,
    pub(super) alt_setting: u8,
    pub(super) input_interface_number: u8,
    pub(super) input_alt_setting: u8,
    pub(super) requires_output_for_capture: bool,
    /// False when the IN pipe carries dummy frames solely for output pacing.
    pub(super) input_carries_pcm: bool,
    /// An interface the session claims, with no stream on it, because the
    /// snd-usb-audio card is built on it and only its disconnect tears the
    /// card down (the DJM-S11 mixer, [`prove_djm_s11`]). `None` when the
    /// streaming interfaces are the card's own.
    pub(super) card_interface: Option<u8>,
    pub(super) rates: &'static [u32],
    pub(super) rate_control: bool,
    pub(super) speed: Speed,
    pub(super) output: VendorEndpoint,
    pub(super) input: VendorEndpoint,
}

#[derive(Clone, Copy)]
struct PioneerModel {
    rates: &'static [u32],
    rate_control: bool,
    subslot_bytes: u8,
    output_address: u8,
    input_address: u8,
    outputs: u16,
    inputs: u16,
    input_carries_pcm: bool,
}

// Linux snd-usb-audio quirks-table.h fixes the exact rate, format and routing.
// Keep each model's wire specification independent of descriptor capacities.
const PIONEER_MODELS: &[(u16, PioneerModel)] = &[
    (
        0x0017,
        PioneerModel {
            rates: &[48_000],
            rate_control: false,
            subslot_bytes: 3,
            output_address: 0x01,
            input_address: 0x82,
            outputs: 8,
            inputs: 8,
            input_carries_pcm: true,
        },
    ), // DJM-250MK2
    (
        0x001b,
        PioneerModel {
            rates: &[48_000],
            rate_control: false,
            subslot_bytes: 3,
            output_address: 0x01,
            input_address: 0x82,
            outputs: 10,
            inputs: 12,
            input_carries_pcm: true,
        },
    ), // DJM-750MK2
    (
        0x0023,
        PioneerModel {
            rates: &[44_100],
            rate_control: false,
            subslot_bytes: 4,
            output_address: 0x05,
            input_address: 0x86,
            outputs: 12,
            inputs: 10,
            input_carries_pcm: true,
        },
    ), // DDJ-SX3
    (
        0x000d,
        PioneerModel {
            rates: &[44_100],
            rate_control: false,
            subslot_bytes: 3,
            output_address: 0x01,
            input_address: 0x82,
            outputs: 6,
            inputs: 4,
            input_carries_pcm: true,
        },
    ), // DDJ-RR
    (
        0x001e,
        PioneerModel {
            rates: &[44_100],
            rate_control: false,
            subslot_bytes: 3,
            output_address: 0x01,
            input_address: 0x82,
            outputs: 4,
            inputs: 6,
            input_carries_pcm: true,
        },
    ), // DDJ-SR2
    (
        0x0029,
        PioneerModel {
            rates: &[44_100],
            rate_control: false,
            subslot_bytes: 3,
            output_address: 0x01,
            input_address: 0x82,
            outputs: 6,
            inputs: 6,
            input_carries_pcm: true,
        },
    ), // DDJ-800
    (
        0x000e,
        PioneerModel {
            rates: &[44_100],
            rate_control: false,
            subslot_bytes: 3,
            output_address: 0x01,
            input_address: 0x82,
            outputs: 4,
            inputs: 2,
            input_carries_pcm: false,
        },
    ), // DDJ-RB: dummy IN is implicit feedback only
];

fn pioneer_model(vendor: u16, product: u16) -> Option<PioneerModel> {
    let djm = match (vendor, product) {
        (0x2b73, 0x000a) => Some((10, 12, 0x01, 0x82, &[44_100, 48_000, 96_000][..])), // DJM-900NXS2
        (0x2b73, 0x0034) => Some((12, 12, 0x01, 0x82, &[44_100, 48_000, 96_000][..])), // DJM-V10
        (0x08e4, 0x017f | 0x0163) => Some((8, 8, 0x05, 0x86, &[44_100, 48_000, 96_000][..])), // DJM-750 / DJM-850
        (0x2b73, 0x0013) => Some((8, 8, 0x01, 0x82, &[48_000][..])), // DJM-450
        // CAP-V2: DDJ-SZ, 10 out / 10 in S24_3LE at 44.1 kHz on vendor
        // interface 0 alt 1 (quirks-table.h:3818-3859); Linux sends it the DJM
        // rate request on endpoint 0x82 after its arm sequence
        // (quirks.c:2122-2125, [`arm_requests`]).
        (0x08e4, 0x0191) => Some((10, 10, 0x01, 0x82, &[44_100][..])),
        _ => None,
    };
    if let Some((outputs, inputs, output_address, input_address, rates)) = djm {
        return Some(PioneerModel {
            rates,
            rate_control: true,
            subslot_bytes: 3,
            output_address,
            input_address,
            outputs,
            inputs,
            input_carries_pcm: true,
        });
    }
    if vendor != 0x2b73 {
        return None;
    }
    PIONEER_MODELS
        .iter()
        .find_map(|(id, model)| (*id == product).then_some(*model))
}

/// Pioneer DJ / AlphaTheta DJM-S11 (`2b73:0037`, `quirks-table.h:3616-3682`):
/// a whole-device `USB_DEVICE` composite, unlike the `USB_DEVICE_VENDOR_SPEC`
/// rows above, whose two fixed formats sit on separate single-endpoint
/// interfaces. S24_3LE, 48 kHz only, clock 1, Format Type I for both.
/// `(interface, endpoint, channels)` for OUT then IN.
const DJM_S11_OUTPUT: (u8, u8, u16) = (1, 0x01, 14);
const DJM_S11_INPUT: (u8, u8, u16) = (2, 0x82, 10);
const DJM_S11_RATES: &[u32] = &[48_000];
/// The composite's `QUIRK_DATA_STANDARD_MIXER(0)`. The USB core adds a
/// configuration's interfaces in order (`drivers/usb/core/message.c`, not in
/// the pinned references), so `usb_audio_probe` creates the card on interface
/// 0 and records only it in `chip->intf` (`card.c:1069-1071`);
/// `create_composite_quirk` then claims 1-5 with `USB_AUDIO_IFACE_UNUSED`
/// (`quirks.c:58-69`), whose disconnect returns at once (`card.c:1137-1138`).
/// So detaching 1 and 2 leaves the card, its PCM and endpoints up. Detaching
/// 0 runs `__usb_audio_disconnect`: `snd_card_disconnect` and
/// `usb_audio_disconnect_components`, which release the PCM streams, the
/// endpoints, the MIDI of interface 4 and the mixer (`card.c:885-917`,
/// `1103-1130`). That happens on the chip's first primary disconnect, so it
/// holds as well after a hand-back has rebuilt the card one interface at a
/// time and 0 is one of several primaries (`card.c:1112-1119`). Interfaces 3
/// and 5 are ignored by the quirk and 4 holds no stream: not claimed.
const DJM_S11_CARD_INTERFACE: u8 = 0;

fn is_djm_s11(vendor: u16, product: u16) -> bool {
    (vendor, product) == (0x2b73, 0x0037)
}

fn roland_channels(vendor: u16, product: u16) -> Option<(u16, u16)> {
    match (vendor, product) {
        (0x0582, 0x0120) => Some((10, 12)),
        (0x0582, 0x012f) => Some((4, 6)),
        _ => None,
    }
}

#[derive(Clone, Copy)]
struct EndpointShape {
    address: u8,
    iso: bool,
    asynchronous: bool,
    usage: UsageType,
    interval: u8,
    packet: u16,
}
struct AlternateShape {
    interface: u8,
    number: u8,
    class: u8,
    subclass: u8,
    protocol: u8,
    endpoints: Vec<EndpointShape>,
}

fn prove(
    vendor: u16,
    product: u16,
    speed: Speed,
    alts: &[AlternateShape],
) -> Result<Option<VendorPcm>, String> {
    if let Some((outputs, inputs)) = roland_channels(vendor, product) {
        return prove_roland(outputs, inputs, speed, alts).map(|profile| {
            profile.map(|p| VendorPcm {
                vendor_id: vendor,
                product_id: product,
                ..p
            })
        });
    }
    if is_djm_s11(vendor, product) {
        return prove_djm_s11(speed, alts);
    }
    let Some(model) = pioneer_model(vendor, product) else {
        return Ok(None);
    };
    let interface_alts = alts.iter().filter(|a| a.interface == 0).collect::<Vec<_>>();
    // Some configurations expose ordinary AudioControl/AudioStreaming instead.
    // An exact ID alone is insufficient: require positive class evidence and
    // never hide a partial vendor layout on the intended streaming interface.
    if !interface_alts.is_empty()
        && interface_alts.iter().all(|a| a.class == USB_CLASS_AUDIO)
        && alts.iter().any(|a| {
            a.class == USB_CLASS_AUDIO
                && a.subclass == USB_SUBCLASS_AUDIOSTREAMING
                && a.endpoints
                    .iter()
                    .any(|e| e.iso && matches!(e.usage, UsageType::Data | UsageType::FeedbackData))
        })
    {
        return Ok(None);
    }
    let alts = interface_alts;
    let invalid =
        || "Pioneer vendor PCM descriptor geometry does not match the proven profile".to_string();
    if speed != Speed::High {
        return Err(invalid());
    }
    let mut zero_alts = alts.iter().filter(|a| a.number == 0);
    let zero = zero_alts.next().ok_or_else(invalid)?;
    let mut active_alts = alts.iter().filter(|a| a.number == 1);
    let active = active_alts.next().ok_or_else(invalid)?;
    if zero_alts.next().is_some() || active_alts.next().is_some() {
        return Err(invalid());
    }
    if zero.class != 0xff
        || active.class != 0xff
        || !zero.endpoints.is_empty()
        || active.endpoints.len() != 2
    {
        return Err(invalid());
    }
    let endpoint =
        |e: EndpointShape, address, channels| -> Result<VendorEndpoint, String> {
            if e.address != address
                || !e.iso
                || !e.asynchronous
                || !matches!(e.usage, UsageType::Data | UsageType::FeedbackData)
                || !(1..=16).contains(&e.interval)
                || !valid_implicit_packet_capacity(e.packet, speed)
                || e.packet & 0x07ff > 1024
            {
                return Err(invalid());
            }
            let service_us = service_interval_micros(speed, e.interval);
            let max_packet_bytes = effective_iso_packet_bytes(e.packet, speed);
            let stride = usize::from(channels) * usize::from(model.subslot_bytes);
            if !model.rates.iter().any(|rate| {
                max_packet_bytes >= required_max_packet_bytes(*rate, service_us, stride)
            }) {
                return Err(invalid());
            }
            Ok(VendorEndpoint {
                address,
                interval: e.interval,
                service_us,
                max_packet_bytes,
                channels,
                subslot_bytes: model.subslot_bytes,
            })
        };
    let output = endpoint(active.endpoints[0], model.output_address, model.outputs)?;
    let input = endpoint(active.endpoints[1], model.input_address, model.inputs)?;
    if output.service_us != input.service_us {
        return Err(invalid());
    }
    let profile = VendorPcm {
        vendor_id: vendor,
        product_id: product,
        configuration_number: 0,
        interface_number: 0,
        alt_setting: 1,
        input_interface_number: 0,
        input_alt_setting: 1,
        requires_output_for_capture: false,
        input_carries_pcm: model.input_carries_pcm,
        card_interface: None,
        rates: model.rates,
        rate_control: model.rate_control,
        speed,
        output,
        input,
    };
    if profile.sample_rates().is_empty() {
        return Err(invalid());
    }
    Ok(Some(profile))
}

// Linux snd-usb-audio quirks-table.h fixes these exact models to S32_LE at
// 44.1 kHz. implicit.c requires adjacent vendor streaming interfaces whose
// active subclass OR protocol is 2, and starts playback before capture.
fn prove_roland(
    outputs: u16,
    inputs: u16,
    speed: Speed,
    alts: &[AlternateShape],
) -> Result<Option<VendorPcm>, String> {
    let invalid =
        || "Roland vendor PCM descriptor geometry does not match the proven profile".to_string();
    // These IDs can also expose an ordinary class-compliant configuration.
    // Defer only when both intended audio interfaces positively identify it;
    // never turn a partial or malformed vendor layout into a generic fallback.
    let standard_audio = [0, 1].iter().all(|interface| {
        let relevant = alts
            .iter()
            .filter(|a| a.interface == *interface)
            .collect::<Vec<_>>();
        !relevant.is_empty() && relevant.iter().all(|a| a.class == USB_CLASS_AUDIO)
    }) && alts.iter().any(|a| {
        a.class == USB_CLASS_AUDIO
            && a.subclass == USB_SUBCLASS_AUDIOSTREAMING
            && a.endpoints
                .iter()
                .any(|e| e.iso && matches!(e.usage, UsageType::Data | UsageType::FeedbackData))
    });
    if standard_audio {
        return Ok(None);
    }
    if speed != Speed::High {
        return Err(invalid());
    }
    let endpoint = |interface, address, channels| -> Result<VendorEndpoint, String> {
        let mut zero_alts = alts
            .iter()
            .filter(|a| a.interface == interface && a.number == 0);
        let zero = zero_alts.next().ok_or_else(invalid)?;
        let mut active_alts = alts
            .iter()
            .filter(|a| a.interface == interface && a.number == 1);
        let active = active_alts.next().ok_or_else(invalid)?;
        if zero_alts.next().is_some()
            || active_alts.next().is_some()
            || zero.class != 0xff
            || !zero.endpoints.is_empty()
            || active.class != 0xff
            || (active.subclass != 2 && active.protocol != 2)
            || active.endpoints.len() != 1
        {
            return Err(invalid());
        }
        let e = active.endpoints[0];
        // ALSA proves the raw asynchronous ISO IN pipe directly, then supplies
        // its 0x25 implicit-feedback usage in the fixed format table. Both raw
        // data usages are valid; a dedicated feedback endpoint is never PCM.
        let data_usage = match address {
            0x85 => matches!(e.usage, UsageType::Data | UsageType::FeedbackData),
            _ => e.usage == UsageType::Data,
        };
        if e.address != address
            || !e.iso
            || !e.asynchronous
            || !data_usage
            || !(1..=16).contains(&e.interval)
            || !valid_implicit_packet_capacity(e.packet, speed)
            || e.packet & 0x07ff > 1024
        {
            return Err(invalid());
        }
        let service_us = service_interval_micros(speed, e.interval);
        let max_packet_bytes = effective_iso_packet_bytes(e.packet, speed);
        if max_packet_bytes
            < required_max_packet_bytes(44_100, service_us, usize::from(channels) * 4)
        {
            return Err(invalid());
        }
        Ok(VendorEndpoint {
            address,
            interval: e.interval,
            service_us,
            max_packet_bytes,
            channels,
            subslot_bytes: 4,
        })
    };
    let output = endpoint(0, 0x05, outputs)?;
    let input = endpoint(1, 0x85, inputs)?;
    if output.service_us != input.service_us {
        return Err(invalid());
    }
    Ok(Some(VendorPcm {
        vendor_id: 0x0582,
        product_id: 0,
        configuration_number: 0,
        interface_number: 0,
        alt_setting: 1,
        input_interface_number: 1,
        input_alt_setting: 1,
        requires_output_for_capture: true,
        input_carries_pcm: true,
        card_interface: None,
        rates: &[44_100],
        rate_control: false,
        speed,
        output,
        input,
    }))
}

/// The DJM-S11 split pair. What the pinned source fixes, and what follows:
///
/// - Both formats have no `.attributes`, so no `UAC_EP_CS_ATTR_SAMPLE_RATE`.
///   Linux takes `fp->protocol` from the live alternate (`quirks.c:195`) and
///   calls `snd_usb_init_sample_rate` at probe (`quirks.c:210`) and at every
///   endpoint setup (`endpoint.c:1452`); for any protocol but UAC 2.0 or 3.0
///   that is `set_sample_rate_v1`, which returns before any request without
///   the attribute (`clock.c:479-480`, `698-707`). So no rate request is sent,
///   and an active alternate whose protocol is 0x20 or 0x30, which Linux would
///   program through clock 1 (`clock.c:709-718`), is refused, not guessed.
/// - The IN format carries `USB_ENDPOINT_USAGE_IMPLICIT_FB`
///   (`quirks-table.h:3653-3655`): playback is paced by IN `0x82`, and the
///   capture clock is slaved to playback, so capture runs the OUT pipe
///   (`requires_output_for_capture`), as for the Roland pair.
/// - It is not in the DJM rate-request or arm lists (`quirks.c:2114-2125`).
/// - The session also claims the mixer interface 0, which holds the kernel
///   card ([`DJM_S11_CARD_INTERFACE`]), and claims it first.
fn prove_djm_s11(speed: Speed, alts: &[AlternateShape]) -> Result<Option<VendorPcm>, String> {
    let invalid =
        || "DJM-S11 vendor PCM descriptor geometry does not match the proven profile".to_string();
    // The USB_DEVICE row matches the device whatever its interface classes.
    // Defer only when both streaming interfaces positively identify standard
    // audio; never turn a partial or malformed vendor layout into a fallback.
    let standard_audio = [DJM_S11_OUTPUT.0, DJM_S11_INPUT.0].iter().all(|interface| {
        let relevant = alts
            .iter()
            .filter(|a| a.interface == *interface)
            .collect::<Vec<_>>();
        !relevant.is_empty() && relevant.iter().all(|a| a.class == USB_CLASS_AUDIO)
    }) && alts.iter().any(|a| {
        a.class == USB_CLASS_AUDIO
            && a.subclass == USB_SUBCLASS_AUDIOSTREAMING
            && a.endpoints
                .iter()
                .any(|e| e.iso && matches!(e.usage, UsageType::Data | UsageType::FeedbackData))
    });
    if standard_audio {
        return Ok(None);
    }
    // 14 channels of S24_3LE at 48 kHz exceed a full-speed packet.
    if speed != Speed::High {
        return Err(invalid());
    }
    // The card interface must exist: without it the composite builds the card
    // on whichever interface probes first (card.c:929-1077; a missing quirk
    // interface is skipped, quirks.c:46-49), a topology not modelled here.
    if !alts.iter().any(|a| a.interface == DJM_S11_CARD_INTERFACE) {
        return Err(invalid());
    }
    let endpoint =
        |(interface, address, channels): (u8, u8, u16)| -> Result<VendorEndpoint, String> {
            let mut zero_alts = alts
                .iter()
                .filter(|a| a.interface == interface && a.number == 0);
            let zero = zero_alts.next().ok_or_else(invalid)?;
            let mut active_alts = alts
                .iter()
                .filter(|a| a.interface == interface && a.number == 1);
            let active = active_alts.next().ok_or_else(invalid)?;
            if zero_alts.next().is_some()
                || active_alts.next().is_some()
                || zero.class != 0xff
                || !zero.endpoints.is_empty()
                || active.class != 0xff
                || matches!(active.protocol, 0x20 | 0x30)
                || active.endpoints.len() != 1
            {
                return Err(invalid());
            }
            let e = active.endpoints[0];
            // The fixed format supplies the IN pipe's implicit-feedback usage, so
            // both raw data usages are valid there; the OUT pipe is plain data.
            let data_usage = if address & 0x80 != 0 {
                matches!(e.usage, UsageType::Data | UsageType::FeedbackData)
            } else {
                e.usage == UsageType::Data
            };
            if e.address != address
                || !e.iso
                || !e.asynchronous
                || !data_usage
                || !(1..=16).contains(&e.interval)
                || !valid_implicit_packet_capacity(e.packet, speed)
                || e.packet & 0x07ff > 1024
            {
                return Err(invalid());
            }
            let service_us = service_interval_micros(speed, e.interval);
            let max_packet_bytes = effective_iso_packet_bytes(e.packet, speed);
            let stride = usize::from(channels) * 3;
            if !DJM_S11_RATES.iter().any(|rate| {
                max_packet_bytes >= required_max_packet_bytes(*rate, service_us, stride)
            }) {
                return Err(invalid());
            }
            Ok(VendorEndpoint {
                address,
                interval: e.interval,
                service_us,
                max_packet_bytes,
                channels,
                subslot_bytes: 3,
            })
        };
    let output = endpoint(DJM_S11_OUTPUT)?;
    let input = endpoint(DJM_S11_INPUT)?;
    if output.service_us != input.service_us {
        return Err(invalid());
    }
    let profile = VendorPcm {
        vendor_id: 0x2b73,
        product_id: 0x0037,
        configuration_number: 0,
        interface_number: DJM_S11_OUTPUT.0,
        alt_setting: 1,
        input_interface_number: DJM_S11_INPUT.0,
        input_alt_setting: 1,
        requires_output_for_capture: true,
        input_carries_pcm: true,
        card_interface: Some(DJM_S11_CARD_INTERFACE),
        rates: DJM_S11_RATES,
        rate_control: false,
        speed,
        output,
        input,
    };
    if profile.sample_rates().is_empty() {
        return Err(invalid());
    }
    Ok(Some(profile))
}

pub(super) fn discover(
    handle: &DeviceHandle<Context>,
    config: &ConfigDescriptor,
    speed: Speed,
) -> Result<Option<VendorPcm>, String> {
    if !VENDOR_PCM_RELEASED {
        return Ok(None);
    }
    let identity = handle
        .device()
        .device_descriptor()
        .map_err(|e| e.to_string())?;
    if pioneer_model(identity.vendor_id(), identity.product_id()).is_none()
        && roland_channels(identity.vendor_id(), identity.product_id()).is_none()
        && !is_djm_s11(identity.vendor_id(), identity.product_id())
    {
        return Ok(None);
    }
    let alts = config
        .interfaces()
        .flat_map(|i| {
            i.descriptors()
                .map(|d| AlternateShape {
                    interface: d.interface_number(),
                    number: d.setting_number(),
                    class: d.class_code(),
                    subclass: d.sub_class_code(),
                    protocol: d.protocol_code(),
                    endpoints: d
                        .endpoint_descriptors()
                        .map(|e| EndpointShape {
                            address: e.address(),
                            iso: e.transfer_type() == TransferType::Isochronous,
                            asynchronous: e.sync_type() == SyncType::Asynchronous,
                            usage: e.usage_type(),
                            interval: e.interval(),
                            packet: e.max_packet_size(),
                        })
                        .collect(),
                })
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    prove(identity.vendor_id(), identity.product_id(), speed, &alts).map(|profile| {
        profile.map(|p| VendorPcm {
            configuration_number: config.number(),
            ..p
        })
    })
}

impl VendorPcm {
    pub(super) fn sample_rates(&self) -> Vec<u32> {
        self.rates
            .iter()
            .copied()
            .filter(|rate| self.supports_rate(*rate))
            .collect()
    }

    pub(super) fn supports_rate(&self, rate: u32) -> bool {
        self.rates.contains(&rate)
            && [self.output, self.input].iter().all(|endpoint| {
                let stride = usize::from(endpoint.channels) * usize::from(endpoint.subslot_bytes);
                endpoint.max_packet_bytes
                    >= required_max_packet_bytes(rate, endpoint.service_us, stride)
            })
    }

    /// Every interface the session must hold, in claim order: the card
    /// interface first, so the kernel card is gone before its streaming
    /// interfaces change hands, then the streaming interfaces.
    pub(super) fn claimed_interfaces(&self) -> Vec<u8> {
        self.card_interface
            .into_iter()
            .chain(self.stream_interfaces())
            .collect()
    }

    /// The interfaces whose alternate settings carry the PCM streams.
    pub(super) fn stream_interfaces(&self) -> Vec<u8> {
        let mut interfaces = vec![self.interface_number];
        if self.input_interface_number != self.interface_number {
            interfaces.push(self.input_interface_number);
        }
        interfaces
    }

    pub(super) fn claims_match(&self, claimed: &[u8]) -> bool {
        let expected = self.claimed_interfaces();
        claimed.len() == expected.len() && expected.iter().all(|id| claimed.contains(id))
    }

    pub(super) fn candidate(self, configuration_number: u8) -> IsoStreamCandidate {
        IsoStreamCandidate {
            configuration_number,
            interface_number: self.interface_number,
            alt_setting: self.alt_setting,
            endpoint_address: self.output.address,
            endpoint_interval: self.output.interval,
            service_interval_us: self.output.service_us,
            usb_speed: self.speed,
            max_packet_bytes: self.output.max_packet_bytes,
            sync_type: SyncType::Asynchronous,
            usage_type: UsageType::Data,
            format_tag: FORMAT_TAG_PCM,
            uac2_formats: None,
            native_dsd: None,
            channels: self.output.channels,
            subslot_size: self.output.subslot_bytes,
            bit_resolution: self.output.subslot_bytes * 8,
            sample_rates: self.sample_rates(),
            refresh: 0,
            synch_address: 0,
            feedback_endpoint: None,
            implicit_feedback: Some(ImplicitFeedbackSource {
                interface_number: self.input_interface_number,
                alt_setting: self.input_alt_setting,
                address: self.input.address,
                bytes_per_frame: usize::from(self.input.channels)
                    * usize::from(self.input.subslot_bytes),
                service_interval_us: self.input.service_us,
                max_packet_bytes: self.input.max_packet_bytes,
            }),
            terminal_link: None,
            is_uac1: false,
            pcm_big_endian: false,
        }
    }
}

pub(super) fn for_candidate(
    handle: &DeviceHandle<Context>,
    candidate: &IsoStreamCandidate,
) -> Result<Option<VendorPcm>, String> {
    if !VENDOR_PCM_RELEASED {
        return Ok(None);
    }
    let device = handle.device();
    let config = device
        .active_config_descriptor()
        .map_err(|e| e.to_string())?;
    let Some(profile) = discover(handle, &config, resolve_device_speed(&device))? else {
        return Ok(None);
    };
    if config.number() != candidate.configuration_number
        || profile.configuration_number != candidate.configuration_number
    {
        return Err("vendor PCM active configuration changed since descriptor proof".into());
    }
    validate_candidate(profile, candidate)?;
    Ok(Some(profile))
}

fn validate_candidate(profile: VendorPcm, candidate: &IsoStreamCandidate) -> Result<(), String> {
    let expected = profile.candidate(candidate.configuration_number);
    if candidate.interface_number != expected.interface_number
        || candidate.alt_setting != expected.alt_setting
        || candidate.endpoint_address != expected.endpoint_address
        || candidate.endpoint_interval != expected.endpoint_interval
        || candidate.service_interval_us != expected.service_interval_us
        || candidate.usb_speed != expected.usb_speed
        || candidate.max_packet_bytes != expected.max_packet_bytes
        || candidate.sync_type != expected.sync_type
        || !matches!(
            candidate.usage_type,
            UsageType::Data | UsageType::FeedbackData
        )
        || candidate.format_tag != FORMAT_TAG_PCM
        || candidate.channels != expected.channels
        || candidate.subslot_size != expected.subslot_size
        || candidate.bit_resolution != expected.bit_resolution
        || candidate.sample_rates != profile.sample_rates()
        || candidate.native_dsd.is_some()
        || candidate.feedback_endpoint.is_some()
        || candidate.implicit_feedback != expected.implicit_feedback
        || candidate.terminal_link.is_some()
        || candidate.is_uac1
        || candidate.uac2_formats.is_some()
        || candidate.refresh != 0
        || candidate.synch_address != 0
    {
        return Err("vendor PCM candidate changed since descriptor proof".into());
    }
    Ok(())
}

/// The DDJ-SZ arm sequence (`references/linux/sound/usb/quirks.c:1899-1937`,
/// `ddj_sz_arm_quirk`), replayed from the Windows driver: each vendor OUT
/// request (type 0x40, request 3, no data) to the device is followed by the
/// status read (type 0xc0, request 0, value 0) it sends. Without it capture
/// delivers a hard zero on every channel. `(wValue, wIndex, read length)`.
const DDJ_SZ_ARM: &[(u16, u16, usize)] = &[
    (0x0100, 0x8002, 6),
    (0x0200, 0x8002, 6),
    (0x0303, 0x8002, 6),
    (0x0403, 0x8002, 6),
    (0x050a, 0x8002, 6),
    (0x0000, 0x8003, 2),
];

/// The vendor requests a model needs before its rate request, which Linux
/// sends on every format setup (`quirks.c:2122-2125`).
fn arm_requests(profile: &VendorPcm) -> &'static [(u16, u16, usize)] {
    match (profile.vendor_id, profile.product_id) {
        (0x08e4, 0x0191) => DDJ_SZ_ARM,
        _ => &[],
    }
}

/// The ALSA DJM endpoint sampling-frequency request, restricted to the write allowlist.
fn rate_request(profile: &VendorPcm, rate: u32) -> Result<(u8, u8, u16, u16, [u8; 3]), Error> {
    let permitted = pioneer_model(profile.vendor_id, profile.product_id).is_some_and(|model| {
        model.rate_control
            && model.rates == profile.rates
            && model.input_address == profile.input.address
            && model.output_address == profile.output.address
    });
    if !permitted || !profile.rate_control || !profile.supports_rate(rate) {
        return Err(Error::Unsupported {
            reason: "vendor PCM rate programming is not proven for this model and rate".into(),
            offered: vec![],
        });
    }
    let bytes = rate.to_le_bytes();
    Ok((
        0x22,
        0x01,
        0x0100,
        u16::from(profile.input.address),
        [bytes[0], bytes[1], bytes[2]],
    ))
}

/// Program only the six source-proven DJM-protocol clocks after their active stream is owned.
/// Successful programming is not clock verification: the caller must observe IN cadence.
pub(super) fn program_rate(
    claimed: &ClaimedHandle,
    profile: &VendorPcm,
    rate: u32,
) -> Result<(), Error> {
    require_vendor_pcm_release()?;
    let (request_type, request, value, index, bytes) = rate_request(profile, rate)?;
    if !profile.claims_match(&claimed.claimed_interfaces) {
        return Err(Error::Claim(
            "vendor PCM requires exactly its proven interface claims".into(),
        ));
    }
    let device = claimed.handle.device();
    let config = device
        .active_config_descriptor()
        .map_err(|e| Error::Control(e.to_string()))?;
    let actual = discover(&claimed.handle, &config, resolve_device_speed(&device))
        .map_err(Error::Control)?;
    if config.number() != profile.configuration_number || actual.as_ref() != Some(profile) {
        return Err(Error::InvalidState(
            "vendor PCM identity, configuration or profile changed before rate programming".into(),
        ));
    }
    for interface in profile.stream_interfaces() {
        if !claimed.active_interfaces.lock().contains(&interface) {
            return Err(Error::InvalidState(
                "vendor PCM interface is not active for rate programming".into(),
            ));
        }
        let expected = if interface == profile.interface_number {
            profile.alt_setting
        } else {
            profile.input_alt_setting
        };
        capture_stream::verify_vendor_interface_alternate(claimed, interface, expected)?;
    }
    let usb_error = |step: usize, e: rusb::Error| match e {
        rusb::Error::NoDevice => Error::DeviceLost,
        // Linux only warns here ("capture may be silent"); a stream that
        // would record silence is refused instead.
        _ => Error::Control(format!(
            "vendor PCM arm step {step} failed ({e}); capture would be silent"
        )),
    };
    for (step, &(value, index, read_length)) in arm_requests(profile).iter().enumerate() {
        claimed
            .handle
            .write_control(0x40, 3, value, index, &[], Duration::from_millis(500))
            .map_err(|e| usb_error(step, e))?;
        let mut status = [0; 6];
        claimed
            .handle
            .read_control(
                0xc0,
                0,
                0,
                index,
                &mut status[..read_length],
                Duration::from_millis(500),
            )
            .map_err(|e| usb_error(step, e))?;
    }
    let written = claimed
        .handle
        .write_control(
            request_type,
            request,
            value,
            index,
            &bytes,
            Duration::from_millis(500),
        )
        .map_err(|e| match e {
            rusb::Error::NoDevice => Error::DeviceLost,
            _ => Error::Control(e.to_string()),
        })?;
    if written != bytes.len() {
        return Err(Error::Control(
            "vendor PCM rate request transferred an incomplete sampling frequency".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_release_does_not_admit_or_program_vendor_pcm() {
        const _: () = assert!(!VENDOR_PCM_RELEASED);
        assert!(matches!(
            require_vendor_pcm_release(),
            Err(Error::Unsupported { .. })
        ));
    }

    const PROGRAMMED_MIXERS: &[(u16, u16, u16, u16, u8, u8)] = &[
        (0x2b73, 0x000a, 10, 12, 1, 0x82),
        (0x2b73, 0x0034, 12, 12, 1, 0x82),
        (0x08e4, 0x017f, 8, 8, 5, 0x86),
        (0x08e4, 0x0163, 8, 8, 5, 0x86),
        (0x2b73, 0x0013, 8, 8, 1, 0x82),
    ];

    #[test]
    fn programmed_mixers_use_exact_alsa_rates_channels_endpoints_and_request() {
        for &(vendor, product, outputs, inputs, out, input) in PROGRAMMED_MIXERS {
            let mut alts = controller_geometry(outputs, inputs, 3, out, input);
            alts[1].endpoints[0].packet = outputs * 3 * 13;
            alts[1].endpoints[1].packet = inputs * 3 * 13;
            // Extra unused alternates do not change the source-proven alt1 pair.
            alts.push(AlternateShape {
                interface: 0,
                number: 2,
                class: 0xff,
                subclass: 0,
                protocol: 0,
                endpoints: vec![],
            });
            let p = prove(vendor, product, Speed::High, &alts).unwrap().unwrap();
            let rates = if product == 0x0013 {
                vec![48_000]
            } else {
                vec![44_100, 48_000, 96_000]
            };
            assert_eq!(p.sample_rates(), rates);
            assert_eq!(
                (p.output.channels, p.input.channels, p.output.subslot_bytes),
                (outputs, inputs, 3)
            );
            assert!(p.rate_control && p.input_carries_pcm);
            assert_eq!(p.claimed_interfaces(), vec![0]);
            assert_eq!((p.card_interface, p.stream_interfaces()), (None, vec![0]));
            for rate in rates {
                let bytes = rate.to_le_bytes();
                assert_eq!(
                    rate_request(&p, rate).unwrap(),
                    (
                        0x22,
                        1,
                        0x0100,
                        u16::from(input),
                        [bytes[0], bytes[1], bytes[2]]
                    )
                );
            }
            assert!(rate_request(&p, 88_200).is_err());
            assert!(validate_candidate(p, &p.candidate(1)).is_ok());
        }
    }

    // CAP-V2: DDJ-SZ (quirks-table.h:3818-3859; quirks.c:1899-1937, 2122-2125).
    #[test]
    fn ddj_sz_is_a_programmed_44k1_controller_with_its_arm_sequence() {
        let mut alts = controller_geometry(10, 10, 3, 1, 0x82);
        alts[1].endpoints[0].packet = 10 * 3 * 13;
        alts[1].endpoints[1].packet = 10 * 3 * 13;
        let p = prove(0x08e4, 0x0191, Speed::High, &alts).unwrap().unwrap();
        assert_eq!(p.sample_rates(), vec![44_100]);
        assert_eq!(
            (p.output.channels, p.input.channels, p.output.subslot_bytes),
            (10, 10, 3)
        );
        assert!(p.rate_control && p.input_carries_pcm);
        assert_eq!(p.claimed_interfaces(), vec![0]);
        assert_eq!((p.card_interface, p.stream_interfaces()), (None, vec![0]));
        let bytes = 44_100u32.to_le_bytes();
        assert_eq!(
            rate_request(&p, 44_100).unwrap(),
            (0x22, 1, 0x0100, 0x82, [bytes[0], bytes[1], bytes[2]])
        );
        assert!(rate_request(&p, 48_000).is_err());
        assert_eq!(
            arm_requests(&p),
            &[
                (0x0100, 0x8002, 6),
                (0x0200, 0x8002, 6),
                (0x0303, 0x8002, 6),
                (0x0403, 0x8002, 6),
                (0x050a, 0x8002, 6),
                (0x0000, 0x8003, 2),
            ]
        );
        // No other model is armed.
        let djm = prove(0x08e4, 0x017f, Speed::High, &{
            let mut alts = controller_geometry(8, 8, 3, 5, 0x86);
            alts[1].endpoints[0].packet = 8 * 3 * 13;
            alts[1].endpoints[1].packet = 8 * 3 * 13;
            alts
        })
        .unwrap()
        .unwrap();
        assert!(arm_requests(&djm).is_empty());
    }

    #[test]
    fn programmed_rates_intersect_both_live_packet_capacities() {
        let alts = controller_geometry(10, 12, 3, 1, 0x82);
        let p = prove(0x2b73, 0x000a, Speed::High, &alts).unwrap().unwrap();
        assert_eq!(p.sample_rates(), vec![44_100, 48_000]);
        assert!(!p.supports_rate(96_000));
        for endpoint in [0, 1] {
            let mut alts = controller_geometry(10, 12, 3, 1, 0x82);
            alts[1].endpoints[endpoint].packet = 1;
            assert!(prove(0x2b73, 0x000a, Speed::High, &alts).is_err());
        }
        let mut forged = p;
        forged.product_id = 0x003c; // DJM-A9 has no pinned rate-write recipe.
        assert!(rate_request(&forged, 48_000).is_err());
        assert!(prove(0x2b73, 0x003c, Speed::High, &alts).unwrap().is_none());
        let fixed = prove(0x2b73, 0x0017, Speed::High, &geometry(8, 8))
            .unwrap()
            .unwrap();
        assert!(!fixed.rate_control);
        assert!(rate_request(&fixed, 48_000).is_err());
    }

    // Independent fixed wire geometries: seven complete 24-bit frames per
    // microframe, covering nominal six-frame 48 kHz packets with headroom.
    fn geometry(outputs: u16, inputs: u16) -> Vec<AlternateShape> {
        vec![
            AlternateShape {
                interface: 0,
                subclass: 0,
                protocol: 0,
                number: 0,
                class: 0xff,
                endpoints: vec![],
            },
            AlternateShape {
                interface: 0,
                subclass: 0,
                protocol: 0,
                number: 1,
                class: 0xff,
                endpoints: vec![
                    EndpointShape {
                        address: 1,
                        iso: true,
                        asynchronous: true,
                        usage: UsageType::Data,
                        interval: 1,
                        packet: outputs * 21,
                    },
                    EndpointShape {
                        address: 0x82,
                        iso: true,
                        asynchronous: true,
                        usage: UsageType::FeedbackData,
                        interval: 1,
                        packet: inputs * 21,
                    },
                ],
            },
        ]
    }
    // Independent controller expectations from the pinned ALSA fixed formats.
    const CONTROLLERS: &[(u16, u16, u16, u8, u8, u8, bool)] = &[
        (0x0023, 12, 10, 4, 0x05, 0x86, true),
        (0x000d, 6, 4, 3, 0x01, 0x82, true),
        (0x001e, 4, 6, 3, 0x01, 0x82, true),
        (0x0029, 6, 6, 3, 0x01, 0x82, true),
        (0x000e, 4, 2, 3, 0x01, 0x82, false),
    ];

    fn controller_geometry(
        outputs: u16,
        inputs: u16,
        width: u8,
        output: u8,
        input: u8,
    ) -> Vec<AlternateShape> {
        let mut alts = geometry(outputs, inputs);
        alts[1].endpoints[0].address = output;
        alts[1].endpoints[1].address = input;
        alts[1].endpoints[0].packet = outputs * u16::from(width) * 7;
        alts[1].endpoints[1].packet = inputs * u16::from(width) * 7;
        alts
    }

    #[test]
    fn fixed_pioneer_controllers_preserve_format_routing_and_pacing() {
        for &(product, outputs, inputs, width, output, input, carries_pcm) in CONTROLLERS {
            let alts = controller_geometry(outputs, inputs, width, output, input);
            let p = prove(0x2b73, product, Speed::High, &alts).unwrap().unwrap();
            assert_eq!(
                (p.rates[0], p.output.channels, p.input.channels),
                (44_100, outputs, inputs)
            );
            assert_eq!(
                (p.output.subslot_bytes, p.input.subslot_bytes),
                (width, width)
            );
            assert_eq!((p.output.address, p.input.address), (output, input));
            assert_eq!(
                (
                    p.interface_number,
                    p.alt_setting,
                    p.input_interface_number,
                    p.input_alt_setting
                ),
                (0, 1, 0, 1)
            );
            assert_eq!(p.input_carries_pcm, carries_pcm);
            assert!(!p.requires_output_for_capture);
            assert_eq!(p.claimed_interfaces(), vec![0]);
            assert_eq!((p.card_interface, p.stream_interfaces()), (None, vec![0]));
            let c = p.candidate(1);
            assert_eq!(
                (c.subslot_size, c.bit_resolution, c.sample_rates.as_slice()),
                (width, width * 8, &[44_100][..])
            );
            let feedback = c.implicit_feedback.as_ref().unwrap();
            // RB keeps the dummy IN pipe as pacing, even without input PCM.
            assert_eq!(
                (feedback.address, feedback.bytes_per_frame),
                (input, usize::from(inputs) * usize::from(width))
            );
            assert!(validate_candidate(p, &c).is_ok());
            for mutation in 0..5 {
                let mut c = p.candidate(1);
                match mutation {
                    0 => c.sample_rates = vec![48_000],
                    1 => c.subslot_size = if width == 4 { 3 } else { 4 },
                    2 => c.bit_resolution = 16,
                    3 => c.endpoint_address ^= 1,
                    _ => c.implicit_feedback = None,
                }
                assert!(validate_candidate(p, &c).is_err());
            }
            assert!(prove(0x08e4, product, Speed::High, &alts)
                .unwrap()
                .is_none());
        }
        // Neighboring IDs, models requiring rate controls, and multirate models
        // must not inherit a controller's descriptor-only fixed format.
        for product in [0x000c, 0x0010, 0x0012, 0x001d, 0x0022, 0x0028, 0x002a] {
            assert!(prove(0x2b73, product, Speed::High, &geometry(6, 6))
                .unwrap()
                .is_none());
        }
    }

    #[test]
    fn fixed_pioneer_controllers_reject_partial_and_malformed_layouts() {
        for &(product, outputs, inputs, width, output, input, _) in CONTROLLERS {
            for mutation in 0..19 {
                let mut alts = controller_geometry(outputs, inputs, width, output, input);
                match mutation {
                    0 => alts[0].class = USB_CLASS_AUDIO,
                    1 => alts[1].class = USB_CLASS_AUDIO,
                    2 => alts[1].endpoints.swap(0, 1),
                    3 => alts[1].endpoints[0].address ^= 1,
                    4 => alts[1].endpoints[1].address ^= 1,
                    5 => alts[1].endpoints[0].iso = false,
                    6 => alts[1].endpoints[1].asynchronous = false,
                    7 => alts[1].endpoints[1].usage = UsageType::Feedback,
                    8 => alts[1].endpoints[0].interval = 0,
                    9 => alts[1].endpoints[1].interval = 2,
                    10 => alts[1].endpoints[0].packet = outputs * u16::from(width) * 6 - 1,
                    11 => alts[1].endpoints[1].packet = inputs * u16::from(width) * 6 - 1,
                    12 => alts[1].endpoints[0].packet |= 0x1800,
                    13 => alts[1].endpoints[1].packet = 1025,
                    14 => {
                        let e = alts[1].endpoints[0];
                        alts[0].endpoints.push(e);
                    }
                    15 => {
                        alts[1].endpoints.pop();
                    }
                    16 => alts[1].interface = 1,
                    17 => alts[1].number = 2,
                    _ => alts.push(AlternateShape {
                        interface: 0,
                        number: 1,
                        class: 0xff,
                        subclass: 0,
                        protocol: 0,
                        endpoints: vec![],
                    }),
                }
                assert!(
                    prove(0x2b73, product, Speed::High, &alts).is_err(),
                    "product {product:04x}, mutation {mutation}"
                );
            }
            for speed in [Speed::Unknown, Speed::Full, Speed::Super] {
                assert!(prove(
                    0x2b73,
                    product,
                    speed,
                    &controller_geometry(outputs, inputs, width, output, input)
                )
                .is_err());
            }
        }
    }

    #[test]
    fn standard_pioneer_configuration_defers_only_with_positive_class_evidence() {
        for &(product, outputs, inputs, width, output, input, _) in CONTROLLERS {
            let mut alts = controller_geometry(outputs, inputs, width, output, input);
            for a in &mut alts {
                a.class = USB_CLASS_AUDIO;
                a.subclass = USB_SUBCLASS_AUDIOSTREAMING;
            }
            assert!(prove(0x2b73, product, Speed::Full, &alts)
                .unwrap()
                .is_none());
            alts[0].class = 0xff;
            assert!(prove(0x2b73, product, Speed::High, &alts).is_err());
            alts[0].class = USB_CLASS_AUDIO;
            alts[1].class = 0xff;
            assert!(prove(0x2b73, product, Speed::High, &alts).is_err());
            alts[1].class = USB_CLASS_AUDIO;
            for a in &mut alts {
                a.endpoints.clear();
            }
            assert!(prove(0x2b73, product, Speed::High, &alts).is_err());
        }
        // A standard AudioControl interface 0 can coexist with streams on 1.
        let mut alts = controller_geometry(6, 4, 3, 1, 0x82);
        for a in &mut alts {
            a.interface = 1;
            a.class = USB_CLASS_AUDIO;
            a.subclass = USB_SUBCLASS_AUDIOSTREAMING;
        }
        alts.push(AlternateShape {
            interface: 0,
            number: 0,
            class: USB_CLASS_AUDIO,
            subclass: USB_SUBCLASS_AUDIOCONTROL,
            protocol: 0,
            endpoints: vec![],
        });
        assert!(prove(0x2b73, 0x000d, Speed::High, &alts).unwrap().is_none());
        alts.push(AlternateShape {
            interface: 0,
            number: 1,
            class: 0xff,
            subclass: 0,
            protocol: 0,
            endpoints: vec![],
        });
        assert!(prove(0x2b73, 0x000d, Speed::High, &alts).is_err());
    }

    fn roland_geometry(outputs: u16, inputs: u16) -> Vec<AlternateShape> {
        let mut alts = Vec::new();
        for (interface, address, channels, usage) in [
            (0, 0x05, outputs, UsageType::Data),
            (1, 0x85, inputs, UsageType::FeedbackData),
        ] {
            alts.push(AlternateShape {
                interface,
                number: 0,
                class: 0xff,
                subclass: 0,
                protocol: 0,
                endpoints: vec![],
            });
            alts.push(AlternateShape {
                interface,
                number: 1,
                class: 0xff,
                subclass: 2,
                protocol: 0,
                endpoints: vec![EndpointShape {
                    address,
                    iso: true,
                    asynchronous: true,
                    usage,
                    interval: 1,
                    packet: channels * 28,
                }],
            });
        }
        alts
    }
    #[test]
    fn exact_roland_models_have_separate_s32_pipes() {
        for (product, outputs, inputs) in [(0x0120, 10, 12), (0x012f, 4, 6)] {
            let p = prove(
                0x0582,
                product,
                Speed::High,
                &roland_geometry(outputs, inputs),
            )
            .unwrap()
            .unwrap();
            assert_eq!(
                (p.rates[0], p.output.channels, p.input.channels),
                (44_100, outputs, inputs)
            );
            assert_eq!((p.output.subslot_bytes, p.input.subslot_bytes), (4, 4));
            assert_eq!(
                (p.interface_number, p.alt_setting, p.output.address),
                (0, 1, 0x05)
            );
            assert_eq!(
                (
                    p.input_interface_number,
                    p.input_alt_setting,
                    p.input.address
                ),
                (1, 1, 0x85)
            );
            assert!(p.requires_output_for_capture);
            assert!(p.input_carries_pcm);
            assert_eq!(p.claimed_interfaces(), vec![0, 1]);
            assert_eq!(
                (p.card_interface, p.stream_interfaces()),
                (None, vec![0, 1])
            );
            assert!(p.claims_match(&[0, 1]));
            assert!(p.claims_match(&[1, 0]));
            for mismatch in [
                &[0][..],
                &[1][..],
                &[0, 0][..],
                &[1, 1][..],
                &[0, 1, 2][..],
                &[0, 1, 1][..],
            ] {
                assert!(!p.claims_match(mismatch));
            }
            let c = p.candidate(1);
            assert_eq!((c.subslot_size, c.bit_resolution), (4, 32));
            assert_eq!(c.implicit_feedback.as_ref().unwrap().interface_number, 1);
            assert_eq!(
                c.implicit_feedback.as_ref().unwrap().bytes_per_frame,
                usize::from(inputs) * 4
            );
            assert!(validate_candidate(p, &c).is_ok());
            for mutation in 0..4 {
                let mut c = p.candidate(1);
                match mutation {
                    0 => c.subslot_size = 3,
                    1 => c.bit_resolution = 24,
                    2 => c.sample_rates = vec![48_000],
                    _ => c.implicit_feedback.as_mut().unwrap().interface_number = 0,
                }
                assert!(validate_candidate(p, &c).is_err());
            }
        }
        for (vendor, product) in [(0x0582, 0x0121), (0x0582, 0x0130), (0x0583, 0x0120)] {
            assert!(
                prove(vendor, product, Speed::High, &roland_geometry(10, 12))
                    .unwrap()
                    .is_none()
            );
        }
    }
    #[test]
    fn roland_proof_rejects_unproven_geometry() {
        for speed in [Speed::Unknown, Speed::Full, Speed::Super] {
            assert!(prove(0x0582, 0x012f, speed, &roland_geometry(4, 6)).is_err());
        }
        for mutation in 0..17 {
            let mut alts = roland_geometry(4, 6);
            match mutation {
                0 => alts[0].class = 1,
                1 => alts[1].class = 1,
                2 => alts[3].subclass = 0,
                3 => alts[3].interface = 2,
                4 => alts[1].number = 2,
                5 => alts.push(AlternateShape {
                    interface: 1,
                    number: 0,
                    class: 0xff,
                    subclass: 0,
                    protocol: 0,
                    endpoints: vec![],
                }),
                6 => {
                    let e = alts[1].endpoints[0];
                    alts[0].endpoints.push(e);
                }
                7 => alts[1].endpoints[0].address = 1,
                8 => alts[3].endpoints[0].address = 0x82,
                9 => alts[1].endpoints[0].iso = false,
                10 => alts[3].endpoints[0].asynchronous = false,
                11 => alts[3].endpoints[0].usage = UsageType::Feedback,
                12 => alts[1].endpoints[0].interval = 0,
                13 => alts[3].endpoints[0].interval = 2,
                14 => alts[3].endpoints[0].packet = 120,
                15 => alts[1].endpoints[0].packet |= 0x1800,
                _ => {
                    let e = alts[3].endpoints[0];
                    alts[3].endpoints.push(e);
                }
            }
            assert!(
                prove(0x0582, 0x012f, Speed::High, &alts).is_err(),
                "mutation {mutation}"
            );
        }
    }
    #[test]
    fn standard_roland_configuration_defers_without_hiding_vendor_mismatch() {
        let mut alts = roland_geometry(4, 6);
        for a in &mut alts {
            a.class = USB_CLASS_AUDIO;
            a.subclass = USB_SUBCLASS_AUDIOSTREAMING;
        }
        assert!(prove(0x0582, 0x012f, Speed::High, &alts).unwrap().is_none());
        alts[1].class = 0xff;
        assert!(prove(0x0582, 0x012f, Speed::High, &alts).is_err());
    }
    #[test]
    fn conventional_roland_uac_control_and_streams_defer() {
        let mut alts = roland_geometry(4, 6);
        // A conventional UAC configuration moves the streams to interfaces 1/2
        // and reserves interface 0 alt0 for AudioControl.
        for a in &mut alts {
            a.interface += 1;
            a.class = USB_CLASS_AUDIO;
            a.subclass = USB_SUBCLASS_AUDIOSTREAMING;
        }
        alts.push(AlternateShape {
            interface: 0,
            number: 0,
            class: USB_CLASS_AUDIO,
            subclass: USB_SUBCLASS_AUDIOCONTROL,
            protocol: 0,
            endpoints: vec![],
        });
        assert!(prove(0x0582, 0x0120, Speed::High, &alts).unwrap().is_none());
        for a in &mut alts {
            a.endpoints.clear();
        }
        assert!(prove(0x0582, 0x0120, Speed::High, &alts).is_err());
    }
    #[test]
    fn roland_raw_input_accepts_both_data_usages_only() {
        for usage in [UsageType::Data, UsageType::FeedbackData] {
            let mut alts = roland_geometry(4, 6);
            alts[3].endpoints[0].usage = usage;
            let p = prove(0x0582, 0x012f, Speed::High, &alts).unwrap().unwrap();
            assert_eq!(p.input.address, 0x85);
            assert_eq!(p.input_interface_number, 1);
        }
        let mut alts = roland_geometry(4, 6);
        alts[1].endpoints[0].usage = UsageType::FeedbackData;
        assert!(prove(0x0582, 0x012f, Speed::High, &alts).is_err());
        alts = roland_geometry(4, 6);
        alts[3].endpoints[0].usage = UsageType::Feedback;
        assert!(prove(0x0582, 0x012f, Speed::High, &alts).is_err());
    }
    #[test]
    fn roland_protocol_marker_and_unrelated_interfaces_are_allowed() {
        let mut alts = roland_geometry(4, 6);
        for a in alts.iter_mut().filter(|a| a.number == 1) {
            a.subclass = 0;
            a.protocol = 2;
        }
        alts.push(AlternateShape {
            interface: 2,
            number: 0,
            class: 1,
            subclass: 3,
            protocol: 0,
            endpoints: vec![],
        });
        alts.push(AlternateShape {
            interface: 3,
            number: 1,
            class: 0xff,
            subclass: 0,
            protocol: 0,
            endpoints: vec![],
        });
        let p = prove(0x0582, 0x012f, Speed::High, &alts).unwrap().unwrap();
        assert_eq!(p.claimed_interfaces(), vec![0, 1]);
        assert_eq!(
            (p.card_interface, p.stream_interfaces()),
            (None, vec![0, 1])
        );
        assert_eq!(p.input.max_packet_bytes, 168);
        alts.push(AlternateShape {
            interface: 1,
            number: 1,
            class: 0xff,
            subclass: 2,
            protocol: 0,
            endpoints: vec![],
        });
        assert!(prove(0x0582, 0x012f, Speed::High, &alts).is_err());
    }
    #[test]
    fn exact_model_identity_and_asymmetric_format() {
        for (product, outputs, inputs) in [(0x17, 8, 8), (0x1b, 10, 12)] {
            let p = prove(0x2b73, product, Speed::High, &geometry(outputs, inputs))
                .unwrap()
                .unwrap();
            assert_eq!(
                (
                    p.rates[0],
                    p.output.channels,
                    p.input.channels,
                    p.output.subslot_bytes
                ),
                (48_000, outputs, inputs, 3)
            );
            assert_eq!(
                (
                    p.interface_number,
                    p.alt_setting,
                    p.output.address,
                    p.input.address
                ),
                (0, 1, 1, 0x82)
            );
            assert_eq!(p.claimed_interfaces(), vec![0]);
            assert_eq!((p.card_interface, p.stream_interfaces()), (None, vec![0]));
            assert!(p.claims_match(&[0]));
            assert!(!p.claims_match(&[0, 0]));
            assert!(!p.claims_match(&[0, 1]));
            assert!(!p.requires_output_for_capture);
            assert!(p.input_carries_pcm);
            let c = p.candidate(1);
            assert!(validate_candidate(p, &c).is_ok());
            assert_eq!(
                c.implicit_feedback.unwrap().bytes_per_frame,
                usize::from(inputs) * 3
            );
        }
        assert!(prove(0x2b73, 0x18, Speed::High, &geometry(8, 8))
            .unwrap()
            .is_none());
        assert!(prove(0x08e4, 0x17, Speed::High, &geometry(8, 8))
            .unwrap()
            .is_none());
    }
    #[test]
    fn rejects_unproven_descriptor_shapes() {
        for speed in [Speed::Unknown, Speed::Full, Speed::Super] {
            assert!(prove(0x2b73, 0x17, speed, &geometry(8, 8)).is_err());
        }
        for mutation in 0..15 {
            let mut a = geometry(8, 8);
            match mutation {
                0 => a[0].class = 1,
                1 => a[1].class = 1,
                2 => {
                    let e = a[1].endpoints[0];
                    a[0].endpoints.push(e);
                }
                3 => a[1].number = 2,
                4 => {
                    a[1].endpoints.swap(0, 1);
                }
                5 => a[1].endpoints[0].address = 2,
                6 => a[1].endpoints[1].address = 0x81,
                7 => a[1].endpoints[0].iso = false,
                8 => a[1].endpoints[1].asynchronous = false,
                9 => a[1].endpoints[1].usage = UsageType::Feedback,
                10 => a[1].endpoints[0].interval = 0,
                11 => a[1].endpoints[1].interval = 2,
                12 => a[1].endpoints[1].packet = 143, // less than six complete frames
                13 => a[1].endpoints[1].interval = 17,
                _ => a[1].endpoints[0].packet |= 0x1800, // reserved transactions
            }
            assert!(
                prove(0x2b73, 0x17, Speed::High, &a).is_err(),
                "mutation {mutation}"
            );
        }
    }
    #[test]
    fn packet_capacity_is_an_upper_bound_and_unused_alts_are_allowed() {
        let mut alts = geometry(8, 8);
        alts[1].endpoints[0].packet = 169;
        alts[1].endpoints[1].packet = 170;
        alts.push(AlternateShape {
            interface: 0,
            subclass: 0,
            protocol: 0,
            number: 2,
            class: 0xff,
            endpoints: vec![],
        });
        let p = prove(0x2b73, 0x17, Speed::High, &alts).unwrap().unwrap();
        assert_eq!(
            (p.output.max_packet_bytes, p.input.max_packet_bytes),
            (169, 170)
        );
        for number in [0, 1] {
            alts.push(AlternateShape {
                interface: 0,
                subclass: 0,
                protocol: 0,
                number,
                class: 0xff,
                endpoints: vec![],
            });
            assert!(prove(0x2b73, 0x17, Speed::High, &alts).is_err());
            alts.pop();
        }
    }
    #[test]
    fn fresh_candidate_requires_exact_format_and_feedback() {
        let p = prove(0x2b73, 0x1b, Speed::High, &geometry(10, 12))
            .unwrap()
            .unwrap();
        for mutation in 0..7 {
            let mut c = p.candidate(1);
            match mutation {
                0 => c.channels = 2,
                1 => c.subslot_size = 4,
                2 => c.bit_resolution = 16,
                3 => c.sample_rates = vec![96_000],
                4 => c.implicit_feedback = None,
                5 => c.max_packet_bytes += 30,
                _ => c.is_uac1 = true,
            }
            assert!(validate_candidate(p, &c).is_err());
        }
    }

    // CAP-V2: DJM-S11 (quirks-table.h:3616-3682). Interface 0 is the standard
    // mixer, 3 an ignored AudioControl, 4 MIDI and 5 HID; only the two fixed
    // formats on interfaces 1 and 2 carry PCM.
    fn djm_s11_geometry() -> Vec<AlternateShape> {
        let mut alts = Vec::new();
        for (interface, address, channels, usage) in [
            (1, 0x01, 14, UsageType::Data),
            (2, 0x82, 10, UsageType::FeedbackData),
        ] {
            alts.push(AlternateShape {
                interface,
                number: 0,
                class: 0xff,
                subclass: 0,
                protocol: 0,
                endpoints: vec![],
            });
            alts.push(AlternateShape {
                interface,
                number: 1,
                class: 0xff,
                subclass: 0,
                protocol: 0,
                endpoints: vec![EndpointShape {
                    address,
                    iso: true,
                    asynchronous: true,
                    usage,
                    interval: 1,
                    // Seven complete 24-bit frames per microframe.
                    packet: channels * 3 * 7,
                }],
            });
        }
        for (interface, class, subclass) in [(0, 0xff, 0), (3, 1, 1), (4, 0xff, 3), (5, 3, 0)] {
            alts.push(AlternateShape {
                interface,
                number: 0,
                class,
                subclass,
                protocol: 0,
                endpoints: vec![],
            });
        }
        alts
    }

    #[test]
    fn djm_s11_is_a_fixed_48k_split_pair_paced_by_its_capture_pipe() {
        let p = prove(0x2b73, 0x0037, Speed::High, &djm_s11_geometry())
            .unwrap()
            .unwrap();
        assert_eq!(p.sample_rates(), vec![48_000]);
        assert!(!p.supports_rate(44_100) && !p.supports_rate(96_000));
        assert_eq!(
            (p.output.channels, p.input.channels),
            (14, 10),
            "14 out / 10 in"
        );
        assert_eq!((p.output.subslot_bytes, p.input.subslot_bytes), (3, 3));
        assert_eq!((p.output.address, p.input.address), (0x01, 0x82));
        assert_eq!(
            (
                p.interface_number,
                p.alt_setting,
                p.input_interface_number,
                p.input_alt_setting
            ),
            (1, 1, 2, 1)
        );
        // The capture clock is slaved to playback: capture runs the OUT pipe.
        assert!(p.requires_output_for_capture);
        assert!(p.input_carries_pcm);
        // Fixed format without UAC_EP_CS_ATTR_SAMPLE_RATE: no rate request.
        assert!(!p.rate_control);
        assert!(rate_request(&p, 48_000).is_err());
        assert!(arm_requests(&p).is_empty());
        // The card is built on interface 0 (the composite's standard mixer) and
        // 1-5 are attached to it as USB_AUDIO_IFACE_UNUSED (quirks.c:37-72), so
        // only a disconnect of interface 0 tears the card down (card.c:1132-1141).
        // The mixer is claimed first; streams change alternates on 1 and 2 only.
        assert_eq!(p.card_interface, Some(0));
        assert_eq!(p.claimed_interfaces(), vec![0, 1, 2]);
        assert_eq!(p.stream_interfaces(), vec![1, 2]);
        for claims in [&[0, 1, 2][..], &[2, 1, 0][..], &[1, 0, 2][..]] {
            assert!(p.claims_match(claims));
        }
        for mismatch in [
            &[0][..],
            &[1][..],
            &[2][..],
            &[1, 2][..],
            &[0, 1][..],
            &[0, 2][..],
            &[0, 1, 2, 3][..],
            &[0, 1, 2, 4][..],
            &[0, 1, 1][..],
        ] {
            assert!(!p.claims_match(mismatch));
        }
        let c = p.candidate(1);
        assert_eq!(
            (c.interface_number, c.alt_setting, c.endpoint_address),
            (1, 1, 0x01)
        );
        assert_eq!((c.channels, c.subslot_size, c.bit_resolution), (14, 3, 24));
        assert_eq!(c.sample_rates, vec![48_000]);
        let feedback = c.implicit_feedback.as_ref().unwrap();
        assert_eq!(
            (
                feedback.interface_number,
                feedback.alt_setting,
                feedback.address,
                feedback.bytes_per_frame
            ),
            (2, 1, 0x82, 30)
        );
        assert!(validate_candidate(p, &c).is_ok());
        for mutation in 0..5 {
            let mut c = p.candidate(1);
            match mutation {
                0 => c.sample_rates = vec![44_100],
                1 => c.subslot_size = 4,
                2 => c.channels = 12,
                3 => c.implicit_feedback.as_mut().unwrap().interface_number = 1,
                _ => c.implicit_feedback = None,
            }
            assert!(validate_candidate(p, &c).is_err(), "mutation {mutation}");
        }
        // The exact identity only.
        for (vendor, product) in [(0x08e4, 0x0037), (0x2b73, 0x0036), (0x2b73, 0x0038)] {
            assert!(prove(vendor, product, Speed::High, &djm_s11_geometry())
                .unwrap()
                .is_none());
        }
    }

    #[test]
    fn djm_s11_rejects_partial_malformed_and_rate_programmed_layouts() {
        for speed in [Speed::Unknown, Speed::Full, Speed::Super] {
            assert!(prove(0x2b73, 0x0037, speed, &djm_s11_geometry()).is_err());
        }
        for mutation in 0..23 {
            let mut alts = djm_s11_geometry();
            match mutation {
                0 => alts[0].class = 1,
                1 => alts[1].class = 1,
                2 => alts[3].class = 1,
                3 => alts[1].number = 2,
                4 => alts[3].interface = 3,
                5 => alts.push(AlternateShape {
                    interface: 2,
                    number: 0,
                    class: 0xff,
                    subclass: 0,
                    protocol: 0,
                    endpoints: vec![],
                }),
                6 => {
                    let e = alts[1].endpoints[0];
                    alts[0].endpoints.push(e);
                }
                7 => alts[1].endpoints[0].address = 0x02,
                8 => alts[3].endpoints[0].address = 0x81,
                9 => alts[1].endpoints[0].iso = false,
                10 => alts[3].endpoints[0].asynchronous = false,
                11 => alts[3].endpoints[0].usage = UsageType::Feedback,
                12 => alts[1].endpoints[0].usage = UsageType::FeedbackData,
                13 => alts[1].endpoints[0].interval = 0,
                14 => alts[3].endpoints[0].interval = 2,
                15 => alts[1].endpoints[0].packet = 14 * 3 * 6 - 1,
                16 => alts[3].endpoints[0].packet = 10 * 3 * 6 - 1,
                17 => alts[1].endpoints[0].packet |= 0x1800,
                18 => {
                    let e = alts[3].endpoints[0];
                    alts[3].endpoints.push(e);
                }
                // A live UAC 2.0 or 3.0 protocol byte sends Linux down
                // set_sample_rate_v2v3 (clock.c:698-720), a request this
                // profile does not model.
                19 => alts[1].protocol = 0x20,
                20 => alts[3].protocol = 0x30,
                // Without interface 0 the composite builds the card on the
                // first interface it probes (card.c:929-1077, quirks.c:46-49),
                // a topology this model does not claim for.
                21 => alts.retain(|a| a.interface != 0),
                _ => alts.retain(|a| a.interface != 2),
            }
            assert!(
                prove(0x2b73, 0x0037, Speed::High, &alts).is_err(),
                "mutation {mutation}"
            );
        }
        // Unrelated alternates, other protocol bytes and both IN data usages pass.
        let mut alts = djm_s11_geometry();
        alts[3].endpoints[0].usage = UsageType::Data;
        alts[1].protocol = 0xff;
        alts.push(AlternateShape {
            interface: 1,
            number: 2,
            class: 0xff,
            subclass: 0,
            protocol: 0,
            endpoints: vec![],
        });
        assert!(prove(0x2b73, 0x0037, Speed::High, &alts).unwrap().is_some());
    }

    #[test]
    fn standard_djm_s11_configuration_defers_without_hiding_vendor_mismatch() {
        let mut alts = djm_s11_geometry();
        for a in alts
            .iter_mut()
            .filter(|a| a.interface == 1 || a.interface == 2)
        {
            a.class = USB_CLASS_AUDIO;
            a.subclass = USB_SUBCLASS_AUDIOSTREAMING;
        }
        assert!(prove(0x2b73, 0x0037, Speed::High, &alts).unwrap().is_none());
        alts[1].class = 0xff;
        assert!(prove(0x2b73, 0x0037, Speed::High, &alts).is_err());
    }
}
