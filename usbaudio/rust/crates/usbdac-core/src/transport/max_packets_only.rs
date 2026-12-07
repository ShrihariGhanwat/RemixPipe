//! ISO-6 / DESC-10: MaxPacketsOnly (EP_GENERAL bmAttributes D7) on UAC 1.0
//! playback, as Linux honours it.
//!
//! UAC1 §4.6.1.2: "The MaxPacketsOnly bit indicates that the endpoint always
//! needs packets of wMaxPacketSize length" (`uac1_audio10.txt` 3151-3157,
//! Table 4-21 D7 at 3188-3190). Linux reads the bit from the EP_GENERAL
//! (`parse_uac_endpoint_attributes`, `references/linux/sound/usb/stream.c`
//! 595-621) into `ep->fill_max` (`endpoint.c` 1382), and then every packet of
//! a non-implicit playback endpoint carries `maxframesize` =
//! wMaxPacketSize / frame bytes audio frames (`next_packet_size` and
//! `synced_next_packet_size`, `endpoint.c` 163-200; `maxframesize`,
//! `endpoint.c` 1424; the packet length is frames x stride, `pcm.c`
//! 1573-1585). Every byte on the wire is audio: the device is fed faster
//! than the nominal rate, it does not get zero padding, and explicit
//! feedback no longer sizes the packets. That is the pacing Linux accepts;
//! the ring and the reported position follow the frames sent. An implicit
//! feedback sink takes its sizes from the IN packets instead
//! (`snd_usb_endpoint_next_packet_size`, `endpoint.c` 216-228), so it is not
//! filled here either.
//!
//! Linux clears the bit for two devices that set it wrongly
//! ([`crate::settings::Settings::clears_max_packets_only`],
//! `quirks.c` 2393-2407).
//!
//! UAC 2.0 keeps ignoring the bit on the Type I PCM and DoP alternates this
//! library plays: "This bit can only be used for Type II formatted data"
//! (`uac2_audio20.txt` 4655-4664). Linux honours it there too
//! (`stream.c` 621); that deviation is deliberate.
//!
//! Tier: `QuirkPolicy::SourceBacked` only. Feeding a DAC faster than its
//! rate is not verified on any hardware here, and the two Linux clears show
//! that a set bit can be wrong, so the default policy keeps nominal packets.
use super::TransferType;
use crate::settings::Settings;

/// Whether the EP_GENERAL Linux finds sets MaxPacketsOnly on a UAC 1.0
/// endpoint. `places` are searched in Linux's order (`ep_general_places`:
/// endpoint[0]'s extra bytes, endpoint[1]'s, the interface's; `stream.c` 595-610);
/// the first CS_ENDPOINT decides, and one shorter than 7 bytes or of another
/// subtype sets nothing (`stream.c` 612-614).
pub(super) fn advertised(protocol: u8, transfer: TransferType, places: &[&[u8]]) -> bool {
    if transfer != TransferType::Isochronous || super::scan::alsa_as_protocol(protocol) != 0 {
        return false;
    }
    places
        .iter()
        .find_map(|place| super::first_cs_endpoint_descriptor(place))
        .is_some_and(|d| d.len() >= 7 && d[2] == 1 && d[3] & 0x80 != 0)
}

/// The audio frames every packet carries, or `None` for nominal or
/// feedback-sized packets. `prefix_bytes` (a TX length prefix) is kept out
/// of the frames so the wire never exceeds wMaxPacketSize.
pub(super) fn fill_frames(
    settings: &Settings,
    set: bool,
    implicit_feedback: bool,
    max_packet_bytes: usize,
    prefix_bytes: usize,
    bytes_per_frame: usize,
) -> Option<usize> {
    if !set
        || implicit_feedback
        || settings.clears_max_packets_only()
        || settings.config.quirk_policy != crate::quirk::QuirkPolicy::SourceBacked
        || bytes_per_frame == 0
    {
        return None;
    }
    let frames = max_packet_bytes.saturating_sub(prefix_bytes) / bytes_per_frame;
    (frames > 0).then_some(frames)
}

/// The selected UAC 1.0 playback alternate's MaxPacketsOnly, read from
/// libusb's cached active configuration.
pub(super) fn selected(
    claimed: &super::ClaimedHandle,
    candidate: &super::IsoStreamCandidate,
) -> Result<bool, String> {
    if !candidate.is_uac1 {
        return Ok(false);
    }
    let config = claimed
        .handle
        .device()
        .active_config_descriptor()
        .map_err(|e| e.to_string())?;
    for itf in config.interfaces() {
        for alt in itf.descriptors() {
            if alt.interface_number() != candidate.interface_number
                || alt.setting_number() != candidate.alt_setting
            {
                continue;
            }
            if alt.class_code() != 1 || alt.sub_class_code() != 2 {
                return Ok(false);
            }
            let address = candidate.endpoint_address;
            let Some(ep) = alt
                .endpoint_descriptors()
                .find(|ep| ep.address() == address)
            else {
                return Ok(false);
            };
            // Linux's places in descriptor order (`ep_general_places`,
            // stream.c:595-607).
            let places = super::alternate_ep_general_places(&alt);
            let places = [&places[0][..], &places[1][..], &places[2][..]];
            return Ok(advertised(alt.protocol_code(), ep.transfer_type(), &places));
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn general(attributes: u8) -> Vec<u8> {
        vec![7, 0x25, 1, attributes, 0, 0, 0]
    }

    fn with_device<T>(policy: crate::QuirkPolicy, id: (u16, u16), test: impl FnOnce() -> T) -> T {
        let context = super::super::context::SessionContext::unregistered();
        let _entered = context.enter();
        let config = crate::DacConfig {
            quirk_policy: policy,
            ..crate::DacConfig::default()
        };
        crate::settings::install(Settings::for_device(
            config,
            &crate::DeviceInfo::new(id.0, id.1, "dac"),
        ));
        crate::settings::install_descriptor_identity(id.0, id.1, 0x0100);
        test()
    }

    // ISO-6: the bit is UAC1 bmAttributes D7 of the EP_GENERAL Linux finds
    // (stream.c 595-621); UAC2 and UAC3 alternates ignore it here
    // (uac2_audio20.txt 4655-4664).
    #[test]
    fn max_packets_only_is_d7_of_the_uac1_ep_general() {
        let set = general(0x80);
        let clear = general(0x01);
        let iso = TransferType::Isochronous;
        assert!(advertised(0x00, iso, &[&set]));
        // An unknown protocol is read as UAC1 (DESC-12).
        assert!(advertised(0x07, iso, &[&set]));
        assert!(!advertised(0x00, iso, &[&clear]));
        assert!(!advertised(0x20, iso, &[&set]));
        assert!(!advertised(0x30, iso, &[&set]));
        assert!(!advertised(0x00, TransferType::Bulk, &[&set]));
        // The first CS_ENDPOINT decides, wherever Linux finds it.
        assert!(advertised(0x00, iso, &[&[], &set]));
        assert!(!advertised(0x00, iso, &[&clear, &set]));
        // Too short or another subtype sets nothing.
        assert!(!advertised(0x00, iso, &[&set[..6]]));
        assert!(!advertised(0x00, iso, &[&[7, 0x25, 2, 0x80, 0, 0, 0]]));
    }

    // ISO-6: under SourceBacked every packet carries wMaxPacketSize / frame
    // bytes frames (endpoint.c 1424, 163-200), except for an implicit
    // feedback sink (endpoint.c 216-228) and the two devices Linux clears
    // (quirks.c 2393-2407). The default policy keeps nominal packets.
    #[test]
    fn a_set_bit_fills_every_packet_under_source_backed_only() {
        let source = crate::QuirkPolicy::SourceBacked;
        with_device(source, (0x1234, 0x5678), || {
            let s = crate::settings::settings();
            // 196 bytes of 6-byte frames: 32 frames, the 4 spare bytes unsent.
            assert_eq!(fill_frames(&s, true, false, 196, 0, 6), Some(32));
            assert_eq!(fill_frames(&s, true, false, 196, 4, 6), Some(32));
            assert_eq!(fill_frames(&s, true, false, 200, 4, 6), Some(32));
            assert_eq!(fill_frames(&s, false, false, 196, 0, 6), None);
            assert_eq!(fill_frames(&s, true, true, 196, 0, 6), None);
            assert_eq!(fill_frames(&s, true, false, 4, 0, 6), None);
        });
        with_device(crate::QuirkPolicy::default(), (0x1234, 0x5678), || {
            let s = crate::settings::settings();
            assert_eq!(fill_frames(&s, true, false, 196, 0, 6), None);
        });
        for id in [(0x07fd, 0x0004), (0x0a12, 0x1244)] {
            with_device(source, id, || {
                let s = crate::settings::settings();
                assert!(s.clears_max_packets_only());
                assert_eq!(fill_frames(&s, true, false, 196, 0, 6), None);
            });
        }
        with_device(source, (0x0a12, 0x1243), || {
            assert!(!crate::settings::settings().clears_max_packets_only());
        });
    }
}
