//! The silent companion OUT stream of a capture that Linux synchronises to a
//! playback endpoint (CAP2-3).
//!
//! Linux's `capture_implicit_fb_quirks` makes an OUT endpoint the sync
//! endpoint of one device's capture (`references/linux/sound/usb/implicit.c`
//! 77-81, set up by `audioformat_capture_quirk`, 362-371). At `hw_params` it
//! picks the playback audioformat on that endpoint that best matches the
//! capture's rate, sample format and channels
//! (`snd_usb_find_implicit_fb_sync_format`, `match_endpoint_audioformats`,
//! `implicit.c` 405-494), opens it as the sync endpoint (`pcm.c` 506-559),
//! prepares it before the capture endpoint (`pcm.c` 690-695: its alternate,
//! Pitch Control and rate) and starts it whenever capture runs (`pcm.c`
//! 298-305). With no playback substream attached it sends silence at the
//! nominal rate.
//!
//! Standalone capture here does the same for a class-compliant device, under
//! `QuirkPolicy::SourceBacked` only (the identity is source-backed and not
//! verified on hardware): [`plan`] chooses the OUT alternate from the cached
//! descriptors before any write, [`activate`] sets its alternate after the
//! capture clock is programmed, and the capture worker's `NominalCapturePool`
//! services it with digital silence. Hand-back is the capture owner's: every
//! active interface returns to alternate 0 before the clock is restored.
//!
//! The rate: Linux programs the OUT format's clock at prepare
//! (`snd_usb_init_sample_rate`, `clock.c` 698-720). This companion requires a
//! UAC 2.0 OUT whose terminal resolves to the same clock source as the
//! capture, which the capture route transaction has already programmed, so
//! Linux's GET_CUR would read the target and skip the SET (`clock.c`
//! 654-660). Any other shape (UAC 1.0, UAC 3.0, another clock) is refused
//! with its reason rather than run at an unprogrammed rate.
use super::*;

/// The OUT stream the capture worker keeps running with silence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct CompanionOutput {
    pub(super) interface: u8,
    pub(super) alternate: u8,
    pub(super) address: u8,
    pub(super) service_us: u32,
    pub(super) max_packet_bytes: usize,
    pub(super) channels: u16,
    pub(super) subslot_bytes: u8,
}

impl CompanionOutput {
    /// A proven vendor profile's companion (Roland), unchanged.
    pub(super) fn vendor(profile: &vendor_pcm::VendorPcm) -> Self {
        Self {
            interface: profile.interface_number,
            alternate: profile.alt_setting,
            address: profile.output.address,
            service_us: profile.output.service_us,
            max_packet_bytes: profile.output.max_packet_bytes,
            channels: profile.output.channels,
            subslot_bytes: profile.output.subslot_bytes,
        }
    }

    pub(super) fn stride(&self) -> usize {
        usize::from(self.channels) * usize::from(self.subslot_bytes)
    }
}

/// One AudioStreaming alternate that carries the sync OUT endpoint, as the
/// cached descriptors describe it.
#[derive(Debug, Clone)]
pub(super) struct CompanionAlternate {
    pub(super) interface: u8,
    pub(super) alternate: u8,
    /// The protocol as Linux reads it (`scan::alsa_as_protocol`).
    pub(super) protocol: u8,
    pub(super) isochronous_out: bool,
    pub(super) interval: u8,
    pub(super) service_us: u32,
    pub(super) max_packet_bytes: usize,
    pub(super) format: Option<StreamingInterfaceFormat>,
    /// The per-alternate rate rule Linux applies to this alternate's clock
    /// RANGE (`rate_filters::AlternateRateRule`, format.c 448-466), if any.
    pub(super) rate_rule: Option<super::rate_filters::AlternateRateRule>,
}

/// What the capture runs at: the facts Linux matches the OUT format against.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct CaptureShape {
    pub(super) protocol: u8,
    pub(super) rate: u32,
    pub(super) channels: u16,
    pub(super) subslot_bytes: u8,
}

impl CaptureShape {
    pub(super) fn of(endpoint: &capture_stream::CaptureEndpoint) -> Self {
        Self {
            protocol: endpoint.protocol,
            rate: endpoint.format.sample_rate(),
            channels: endpoint.format.channels(),
            subslot_bytes: endpoint.format.subslot_bytes(),
        }
    }
}

/// Choose the companion alternate as `snd_usb_find_implicit_fb_sync_format`
/// does: veto an alternate whose sample format or rate does not match
/// (`match_endpoint_audioformats`, `implicit.c` 405-435; the rate against the
/// alternate's own table, 419-429, which for a UAC 2.0 alternate on the
/// capture's clock is that clock's RANGE less what the alternate's rate rule
/// removes, `format.c` 448-466), score 1 plus 1 for
/// the same channel count, and keep the first of the highest score
/// (`implicit.c` 478-488). `same_clock` says whether the alternate runs on the
/// capture's programmed clock; an alternate that does not, or that this
/// companion cannot run (not UAC 2.0, not an isochronous OUT, too small a
/// packet for the rate), is vetoed with its reason kept for the refusal.
pub(super) fn choose(
    alternates: &[CompanionAlternate],
    capture: CaptureShape,
    same_clock: &dyn Fn(&CompanionAlternate) -> bool,
) -> Result<CompanionOutput, String> {
    let mut best: Option<(u8, CompanionOutput)> = None;
    let mut reasons = Vec::new();
    for alternate in alternates {
        let Some(format) = alternate.format.as_ref() else {
            continue;
        };
        // Linux vetoes another sample format. Its Type I PCM format is keyed
        // on the subslot size alone (S8, S16_LE, S24_3LE, S32_LE;
        // `format.c` 110-129), so 24 valid bits in 4 bytes match 32.
        if format.format_tag != FORMAT_TAG_PCM
            || format.subslot_size != capture.subslot_bytes
            || format.channels == 0
        {
            continue;
        }
        // Linux vetoes an alternate whose rate table lacks the capture rate.
        // The alternate's clock is the capture's (checked below), whose
        // RANGE the capture selection already matched; a table in the format
        // descriptor and the alternate's rate rule are checked here.
        if (!format.sample_rate_ranges.is_empty()
            && !sampling_frequency_ranges_support_rate(&format.sample_rate_ranges, capture.rate))
            || alternate
                .rate_rule
                .is_some_and(|rule| !rule.allows(capture.rate))
        {
            continue;
        }
        let stride = usize::from(format.channels) * usize::from(format.subslot_size);
        let veto = if alternate.protocol != 0x20 || capture.protocol != 0x20 {
            Some("only a UAC 2.0 companion on the capture's clock is programmed")
        } else if !alternate.isochronous_out || !(1..=16).contains(&alternate.interval) {
            Some("the endpoint is not a usable isochronous OUT")
        } else if alternate.max_packet_bytes
            < required_max_packet_bytes(capture.rate, alternate.service_us, stride)
        {
            Some("its wMaxPacketSize cannot carry the capture rate")
        } else if !same_clock(alternate) {
            Some("it does not run on the capture's clock source")
        } else {
            None
        };
        if let Some(reason) = veto {
            reasons.push(format!(
                "interface {} alternate {}: {reason}",
                alternate.interface, alternate.alternate
            ));
            continue;
        }
        let score = 1 + u8::from(format.channels == capture.channels);
        if best.as_ref().map_or(true, |(high, _)| score > *high) {
            best = Some((
                score,
                CompanionOutput {
                    interface: alternate.interface,
                    alternate: alternate.alternate,
                    address: 0,
                    service_us: alternate.service_us,
                    max_packet_bytes: alternate.max_packet_bytes,
                    channels: format.channels,
                    subslot_bytes: format.subslot_size,
                },
            ));
        }
    }
    best.map(|(_, output)| output).ok_or_else(|| {
        if reasons.is_empty() {
            "no playback alternate on the sync endpoint carries the capture's rate and sample format"
                .into()
        } else {
            reasons.join("; ")
        }
    })
}

/// The sync OUT endpoint a standalone capture must run with silence, or
/// `None` when the device needs none ([`Settings::capture_sync_output`]),
/// the capture is vendor PCM (its profile has its own companion), or the
/// default policy leaves the source-backed fact unapplied: that capture opens
/// as before, and the gap is logged.
pub(super) fn sync_output_for(
    settings: &crate::settings::Settings,
    endpoint: &capture_stream::CaptureEndpoint,
) -> Option<u8> {
    let address = settings.capture_sync_output()?;
    if endpoint.vendor_pcm.is_some() {
        return None;
    }
    if settings.config.quirk_policy != crate::quirk::QuirkPolicy::SourceBacked {
        log_warn!(
            "[USB] this device's capture is synchronised to its playback endpoint {address:#04x} on Linux (implicit.c:77-81); standalone capture runs without that stream under the default policy and may deliver no frames or drift"
        );
        return None;
    }
    Some(address)
}

/// The companion a standalone capture must run, decided from the cached
/// descriptors before any write.
pub(super) fn plan(
    claimed: &ClaimedHandle,
    config: &ConfigDescriptor,
    endpoint: &capture_stream::CaptureEndpoint,
    claimed_interfaces: &[u8],
) -> Result<Option<CompanionOutput>, Error> {
    let Some(address) = sync_output_for(&settings(), endpoint) else {
        return Ok(None);
    };
    let speed = resolve_device_speed(&claimed.handle.device());
    let usb_id = claimed
        .handle
        .device()
        .device_descriptor()
        .ok()
        .map(|descriptor| (descriptor.vendor_id(), descriptor.product_id()));
    let alternates = alternates_on(config, address, speed, usb_id);
    let capture_clock = clock::strict_implicit_clock(
        config,
        &claimed.handle,
        endpoint.control,
        Some(endpoint.terminal),
    );
    // The OUT terminal resolves within the capture's own AudioControl
    // interface: one audio function, one clock graph.
    let same_clock = |alternate: &CompanionAlternate| {
        let (Some(input), Some(format)) = (capture_clock.as_ref(), alternate.format.as_ref())
        else {
            return false;
        };
        clock::strict_implicit_clock(
            config,
            &claimed.handle,
            endpoint.control,
            format.terminal_link,
        )
        .is_some_and(|output| scan::implicit_clocks_compatible(&output, input))
    };
    plan_from(
        address,
        &alternates,
        CaptureShape::of(endpoint),
        &same_clock,
        claimed_interfaces,
    )
    .map(Some)
}

/// [`plan`] once the descriptors are read: the chosen companion, or the
/// refusal that names why it cannot run.
pub(super) fn plan_from(
    address: u8,
    alternates: &[CompanionAlternate],
    capture: CaptureShape,
    same_clock: &dyn Fn(&CompanionAlternate) -> bool,
    claimed_interfaces: &[u8],
) -> Result<CompanionOutput, Error> {
    let refuse = |reason: String| {
        Error::Unsupported {
        reason: format!(
            "this device synchronises capture to its playback endpoint {address:#04x}, and the silent companion stream cannot run: {reason}"
        ),
        offered: vec![],
    }
    };
    let mut output = choose(alternates, capture, same_clock).map_err(refuse)?;
    output.address = address;
    if !claimed_interfaces.contains(&output.interface) {
        return Err(refuse(format!(
            "its interface {} is not claimed; claim the capture's whole audio function",
            output.interface
        )));
    }
    Ok(output)
}

/// The AudioStreaming alternates whose endpoint is `address`.
fn alternates_on(
    config: &ConfigDescriptor,
    address: u8,
    speed: Speed,
    usb_id: Option<(u16, u16)>,
) -> Vec<CompanionAlternate> {
    let source_backed = settings().config.quirk_policy == crate::quirk::QuirkPolicy::SourceBacked;
    let mut alternates = Vec::new();
    for interface in config.interfaces() {
        let alt_count = interface.descriptors().count();
        for alt in interface.descriptors() {
            if alt.class_code() != USB_CLASS_AUDIO
                || alt.sub_class_code() != USB_SUBCLASS_AUDIOSTREAMING
            {
                continue;
            }
            let Some(ep) = alt
                .endpoint_descriptors()
                .find(|ep| ep.address() == address)
            else {
                continue;
            };
            let protocol = scan::alsa_as_protocol(alt.protocol_code());
            alternates.push(CompanionAlternate {
                interface: alt.interface_number(),
                alternate: alt.setting_number(),
                protocol,
                isochronous_out: ep.transfer_type() == TransferType::Isochronous
                    && ep.direction() == Direction::Out,
                interval: ep.interval(),
                service_us: service_interval_micros(speed, ep.interval()),
                max_packet_bytes: effective_iso_packet_bytes(ep.max_packet_size(), speed),
                format: scan::parse_streaming_extra(alt.protocol_code(), alt.extra()),
                rate_rule: (protocol != 0)
                    .then(|| {
                        super::rate_filters::AlternateRateRule::for_alternate(
                            source_backed,
                            usb_id,
                            alt.setting_number(),
                            alt_count,
                            alt.extra(),
                        )
                    })
                    .flatten(),
            });
        }
    }
    alternates
}

/// Prepare the companion before the capture endpoint, as Linux prepares the
/// sync endpoint first (`pcm.c` 690-695): its interface through alternate 0
/// to the chosen alternate, then an advertised Pitch Control
/// (`snd_usb_endpoint_prepare` calls `snd_usb_init_pitch`, `endpoint.c`
/// 1521). The clock is the capture's, already programmed.
pub(super) fn activate(claimed: &ClaimedHandle, output: &CompanionOutput) -> Result<(), Error> {
    claimed
        .ensure_interface_claimed(output.interface)
        .map_err(Error::Claim)?;
    claimed
        .set_alternate_setting(output.interface, 0)
        .map_err(Error::Claim)?;
    claimed
        .set_alternate_setting(output.interface, output.alternate)
        .map_err(Error::Claim)?;
    match endpoint_pitch::selected(claimed, output.interface, output.alternate, output.address) {
        Ok(Some(request)) => {
            endpoint_pitch::enable(
                &mut endpoint_pitch::HandlePitchIo(&claimed.handle),
                output.address,
                request,
            )?;
        }
        Ok(None) => {}
        Err(error) => log_warn!("[USB] companion OUT Pitch Control not read: {error}"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn format(channels: u16, subslot: u8, bits: u8) -> StreamingInterfaceFormat {
        StreamingInterfaceFormat {
            format_tag: FORMAT_TAG_PCM,
            uac2_formats: Some(1),
            native_dsd: None,
            channels,
            subslot_size: subslot,
            bit_resolution: bits,
            terminal_link: Some(3),
            is_uac1: false,
            sample_rate_ranges: vec![],
        }
    }

    fn alternate(number: u8, format: StreamingInterfaceFormat) -> CompanionAlternate {
        CompanionAlternate {
            interface: 1,
            alternate: number,
            protocol: 0x20,
            isochronous_out: true,
            interval: 1,
            service_us: 125,
            max_packet_bytes: 1024,
            format: Some(format),
            rate_rule: None,
        }
    }

    fn capture(channels: u16) -> CaptureShape {
        CaptureShape {
            protocol: 0x20,
            rate: 48_000,
            channels,
            subslot_bytes: 3,
        }
    }

    const SAME: &dyn Fn(&CompanionAlternate) -> bool = &|_| true;

    // CAP2-3: Linux keeps the first alternate of the highest score, one point
    // for a matching sample format and rate and one more for the same channel
    // count (implicit.c 405-435, 478-488); another sample format is vetoed.
    #[test]
    fn the_companion_is_linux_s_best_matching_playback_format() {
        let alternates = [
            alternate(1, format(16, 4, 24)),
            alternate(2, format(8, 3, 20)),
            alternate(3, format(16, 3, 24)),
            alternate(4, format(16, 3, 24)),
        ];
        let chosen = choose(&alternates, capture(16), SAME).unwrap();
        assert_eq!((chosen.interface, chosen.alternate), (1, 3));
        assert_eq!((chosen.channels, chosen.subslot_bytes), (16, 3));
        // No equal channel count: the first matching format.
        let chosen = choose(&alternates, capture(2), SAME).unwrap();
        assert_eq!(chosen.alternate, 2);
        assert_eq!(chosen.stride(), 24);
        // No matching sample format at all.
        let refused = choose(&alternates[..1], capture(16), SAME).unwrap_err();
        assert!(refused.contains("sample format"), "{refused}");
    }

    // Whole-Low-wave review: Linux vetoes an alternate whose rate table does
    // not carry the capture rate (match_endpoint_audioformats, implicit.c
    // 419-429). A UAC 2.0 alternate's table is its clock's RANGE with the
    // per-alternate rate rule applied (format.c 448-466); the clock is the
    // capture's, so the rule decides. A table in the format descriptor is
    // checked directly.
    #[test]
    fn a_companion_alternate_without_the_capture_rate_is_vetoed() {
        let fixed_44k = StreamingInterfaceFormat {
            sample_rate_ranges: vec![SamplingFrequencySubrange {
                min: 44_100,
                max: 44_100,
                res: 0,
            }],
            ..format(16, 3, 24)
        };
        let refused = choose(&[alternate(1, fixed_44k.clone())], capture(16), SAME).unwrap_err();
        assert!(refused.contains("rate"), "{refused}");
        // PreSonus Studio alt 2 carries 88.2 and 96 kHz only (format.c 278-305).
        let studio_alt_2 = CompanionAlternate {
            rate_rule: Some(
                super::super::rate_filters::AlternateRateRule::PresonusStudio { alternate: 2 },
            ),
            ..alternate(2, format(16, 3, 24))
        };
        assert!(choose(std::slice::from_ref(&studio_alt_2), capture(16), SAME).is_err());
        // The first alternate that carries the rate is chosen instead.
        let chosen = choose(
            &[
                alternate(1, fixed_44k),
                studio_alt_2,
                alternate(3, format(16, 3, 24)),
            ],
            capture(16),
            SAME,
        )
        .unwrap();
        assert_eq!(chosen.alternate, 3);
        let mut at_96k = capture(16);
        at_96k.rate = 96_000;
        let studio = CompanionAlternate {
            rate_rule: Some(
                super::super::rate_filters::AlternateRateRule::PresonusStudio { alternate: 2 },
            ),
            ..alternate(2, format(16, 3, 24))
        };
        assert_eq!(choose(&[studio], at_96k, SAME).unwrap().alternate, 2);
    }

    // CAP2-3: the companion runs only where its rate is the capture's already
    // programmed one: a UAC 2.0 OUT on the capture's clock source, whose
    // packet carries the rate. Each veto keeps its reason for the refusal.
    #[test]
    fn a_companion_this_library_cannot_clock_is_refused_with_its_reason() {
        let other_clock: &dyn Fn(&CompanionAlternate) -> bool = &|_| false;
        let refused =
            choose(&[alternate(1, format(16, 3, 24))], capture(16), other_clock).unwrap_err();
        assert!(refused.contains("clock source"), "{refused}");
        let uac1 = CompanionAlternate {
            protocol: 0,
            ..alternate(1, format(16, 3, 24))
        };
        assert!(choose(&[uac1], capture(16), SAME)
            .unwrap_err()
            .contains("UAC 2.0"));
        let small = CompanionAlternate {
            max_packet_bytes: 100,
            ..alternate(1, format(16, 3, 24))
        };
        assert!(choose(&[small], capture(16), SAME)
            .unwrap_err()
            .contains("wMaxPacketSize"));
        let input = CompanionAlternate {
            isochronous_out: false,
            ..alternate(1, format(16, 3, 24))
        };
        assert!(choose(&[input], capture(16), SAME)
            .unwrap_err()
            .contains("isochronous OUT"));
        // A usable alternate beside a vetoed one is chosen.
        let chosen = choose(
            &[
                CompanionAlternate {
                    max_packet_bytes: 100,
                    ..alternate(1, format(16, 3, 24))
                },
                alternate(2, format(8, 3, 24)),
            ],
            capture(16),
            SAME,
        )
        .unwrap();
        assert_eq!(chosen.alternate, 2);
    }
}
