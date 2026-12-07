//! CLK-8: the endpoint Pitch Control a playback data endpoint advertises is
//! enabled after its alternate is active, as Linux does in
//! `snd_usb_init_pitch` (`references/linux/sound/usb/pcm.c:206-262`, called
//! from `snd_usb_endpoint_prepare`, `endpoint.c:1521`).
//!
//! UAC1 §5.2.3.2.3.2 (`uac1_audio10.txt:5064-5068`) and UAC2 §5.2.6.4.1
//! (`uac2_audio20.txt:6987-6996`): the control "enables or disables the
//! ability of an adaptive endpoint to dynamically track its sampling
//! frequency"; its CUR value is TRUE or FALSE.
use super::{log_warn, Error, TransferType};

/// The endpoint request that enables an advertised Pitch Control.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PitchRequest {
    /// UAC1 SET_CUR PITCH_CONTROL (selector 0x02, `uac1_audio10.txt:5512`).
    Uac1,
    /// UAC2 CUR EP_PITCH_CONTROL (selector 0x01, `uac2_audio20.txt:7982`).
    Uac2,
}

/// bmRequestType, bRequest, wValue, wIndex and data of the enabling request.
///
/// Both versions address the endpoint (bmRequestType 0b00100010) with the
/// endpoint in wIndex (UAC1 Table 5-56, `uac1_audio10.txt:4990-5000`; UAC2
/// §5.2.2, `uac2_audio20.txt:4926-4927`). Linux's UAC1 request is the same
/// (`pcm.c:206-217`). Its UAC2 request puts 0 in wIndex (`pcm.c:219-230`),
/// which addresses no audio endpoint; this follows the spec there.
pub(super) fn request_fields(endpoint: u8, request: PitchRequest) -> (u8, u8, u16, u16, [u8; 1]) {
    let selector: u16 = match request {
        PitchRequest::Uac1 => 0x02,
        PitchRequest::Uac2 => 0x01,
    };
    // SET_CUR (UAC1) and CUR (UAC2) are both 0x01; channel 0 in the low
    // byte of wValue (UAC2 §5.2.6.4.1: master Control).
    (0x22, 0x01, selector << 8, u16::from(endpoint), [1])
}

/// Whether this endpoint's class-specific EP_GENERAL descriptor advertises a
/// Pitch Control the host may set.
///
/// UAC1 (protocol 0x00, and any protocol Linux reads as v1, DESC-12):
/// bmAttributes D1 (`uac1_audio10.txt:3186`). UAC2 (protocol 0x20): bmControls
/// D1..0 must be 0b11, host programmable; 0b01 is read-only
/// (`uac2_audio20.txt:4665-4668`, `4704`). Linux sends the request for any
/// nonzero pair (`stream.c:623-625`). UAC3 has no request in Linux
/// (`pcm.c:251-253`) and none here.
///
/// `places` are where `parse_uac_endpoint_attributes` looks, in order
/// (`references/linux/sound/usb/stream.c:595-610`, `ep_general_places`):
/// endpoint[0]'s extra bytes, endpoint[1]'s, and the interface's, in
/// descriptor order. The first
/// CS_ENDPOINT descriptor found decides, as for the UAC1 rate control
/// (CLK2-3): one shorter than 7 bytes (8 for UAC2) or of another subtype
/// advertises nothing.
pub(super) fn advertised(
    protocol: u8,
    transfer: TransferType,
    places: &[&[u8]],
) -> Option<PitchRequest> {
    if transfer != TransferType::Isochronous {
        return None;
    }
    let (request, min_length) = match super::scan::alsa_as_protocol(protocol) {
        0x00 => (PitchRequest::Uac1, 7),
        0x20 => (PitchRequest::Uac2, 8),
        _ => return None,
    };
    let d = places
        .iter()
        .find_map(|place| super::first_cs_endpoint_descriptor(place))?;
    if d.len() < min_length || d[2] != 1 {
        return None;
    }
    let enabled = match request {
        PitchRequest::Uac1 => d[3] & 0x02 != 0,
        PitchRequest::Uac2 => d[4] & 0x03 == 0x03,
    };
    enabled.then_some(request)
}

/// The request seam: the stream open and the interface reset send it on the
/// claimed handle; tests record it.
pub(super) trait PitchIo {
    fn set_pitch(&mut self, endpoint: u8, request: PitchRequest) -> Result<(), String>;
}

/// Enable the advertised Pitch Control, as `snd_usb_init_pitch` does at every
/// endpoint prepare (`references/linux/sound/usb/endpoint.c:1521-1523`,
/// `pcm.c:237-262`). There Linux fails the prepare when the request fails;
/// only the probe-time call (`stream.c:1264`) ignores the result.
///
/// - UAC1: the request is Linux's own (`pcm.c:206-217`), so a refusal fails
///   the open with `Error::Control`, as Linux fails the prepare.
/// - UAC2: Linux sends wIndex 0 (`pcm.c:219-230`) and this sends the
///   endpoint, as UAC2 §5.2.2 addresses it, so a device that refuses this
///   request may be one Linux plays. A refusal is logged and the stream
///   continues (`Ok(false)`): a recorded deviation (whole-Low-wave review).
///
/// A gone device is `Error::DeviceLost`. `Ok(true)`: the control is enabled.
pub(super) fn enable(
    io: &mut impl PitchIo,
    endpoint: u8,
    request: PitchRequest,
) -> Result<bool, Error> {
    match io.set_pitch(endpoint, request) {
        Ok(()) => {
            dev_eprintln!(
                "[USB] Pitch Control enabled on endpoint 0x{:02x} ({:?})",
                endpoint,
                request
            );
            Ok(true)
        }
        Err(error) if crate::error::is_device_gone(&error) => Err(Error::DeviceLost),
        Err(error) if request == PitchRequest::Uac1 => {
            log_warn!(
                "[USB] Pitch Control SET_CUR on endpoint 0x{:02x} failed: {error}",
                endpoint
            );
            Err(Error::Control(format!(
                "failed to enable the Pitch Control of endpoint 0x{endpoint:02x}: {error}"
            )))
        }
        Err(error) => {
            log_warn!(
                "[USB] Pitch Control SET_CUR on endpoint 0x{:02x} failed, continuing: {error}",
                endpoint
            );
            Ok(false)
        }
    }
}

/// The Pitch Control of the selected playback alternate's data endpoint, read
/// from libusb's cached active configuration only.
pub(super) fn selected(
    claimed: &super::ClaimedHandle,
    interface: u8,
    alternate: u8,
    address: u8,
) -> Result<Option<PitchRequest>, String> {
    let config = claimed
        .handle
        .device()
        .active_config_descriptor()
        .map_err(|e| e.to_string())?;
    for itf in config.interfaces() {
        for alt in itf.descriptors() {
            if alt.interface_number() != interface || alt.setting_number() != alternate {
                continue;
            }
            if alt.class_code() != 1 || alt.sub_class_code() != 2 {
                return Ok(None);
            }
            let Some(ep) = alt
                .endpoint_descriptors()
                .find(|ep| ep.address() == address)
            else {
                return Ok(None);
            };
            // Linux's places in descriptor order, as the UAC1 rate profile
            // reads them (`ep_general_places`, stream.c:595-607).
            let places = super::alternate_ep_general_places(&alt);
            let places = [&places[0][..], &places[1][..], &places[2][..]];
            return Ok(advertised(alt.protocol_code(), ep.transfer_type(), &places));
        }
    }
    Ok(None)
}

/// The same request on a live handle.
pub(super) struct HandlePitchIo<'a>(pub(super) &'a rusb::DeviceHandle<rusb::Context>);

impl PitchIo for HandlePitchIo<'_> {
    fn set_pitch(&mut self, endpoint: u8, request: PitchRequest) -> Result<(), String> {
        super::set_endpoint_pitch(self.0, endpoint, request)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn uac1_general(attributes: u8) -> Vec<u8> {
        vec![7, 0x25, 1, attributes, 0, 0, 0]
    }

    fn uac2_general(controls: u8) -> Vec<u8> {
        vec![8, 0x25, 1, 0, controls, 0, 0, 0]
    }

    #[test]
    fn pitch_is_read_from_ep_general_of_each_version() {
        let iso = TransferType::Isochronous;
        assert_eq!(
            advertised(0x00, iso, &[&uac1_general(0x02)]),
            Some(PitchRequest::Uac1)
        );
        // D0 (sampling frequency) and D7 (MaxPacketsOnly) are not pitch.
        assert_eq!(advertised(0x00, iso, &[&uac1_general(0x81)]), None);
        assert_eq!(
            advertised(0x20, iso, &[&uac2_general(0x03)]),
            Some(PitchRequest::Uac2)
        );
        // Read-only pitch (0b01) cannot be set.
        assert_eq!(advertised(0x20, iso, &[&uac2_general(0x01)]), None);
        assert_eq!(advertised(0x20, iso, &[&uac2_general(0x0c)]), None);
        // An SS companion first is skipped by its own length.
        let mut extra = vec![6, 0x30, 0, 0, 0, 0];
        extra.extend(uac1_general(0x02));
        assert_eq!(advertised(0x00, iso, &[&extra]), Some(PitchRequest::Uac1));
        // Short or malformed descriptors, UAC3 and non-isochronous: nothing.
        assert_eq!(advertised(0x00, iso, &[&[6, 0x25, 1, 0x02, 0, 0]]), None);
        assert_eq!(advertised(0x20, iso, &[&uac1_general(0x03)]), None);
        assert_eq!(advertised(0x00, iso, &[&[9, 0x25, 1]]), None);
        assert_eq!(advertised(0x30, iso, &[&uac2_general(0x03)]), None);
        assert_eq!(
            advertised(0x00, TransferType::Bulk, &[&uac1_general(0x02)]),
            None
        );
    }

    // With CLK2-3 / CAP-6 the UAC1 rate control is read from the EP_GENERAL
    // Linux finds (stream.c:595-610): after the data endpoint, after the
    // other endpoint, then among the interface's descriptors. The same
    // descriptor carries the Pitch Control bit, so pitch is read from the same
    // place. DESC-12: an unknown AS protocol is UAC1 (stream.c:1178-1184).
    #[test]
    fn pitch_is_read_from_the_ep_general_linux_finds_on_any_v1_protocol() {
        let iso = TransferType::Isochronous;
        let general = uac1_general(0x02);
        // After the second endpoint ("Creamware Noah").
        assert_eq!(
            advertised(0x00, iso, &[&[], &general, &[]]),
            Some(PitchRequest::Uac1)
        );
        // Before the endpoints, in the interface's own descriptors.
        assert_eq!(
            advertised(0x00, iso, &[&[], &[], &general]),
            Some(PitchRequest::Uac1)
        );
        // The first place with a CS_ENDPOINT descriptor decides.
        assert_eq!(
            advertised(0x00, iso, &[&uac1_general(0x01), &general, &[]]),
            None
        );
        assert_eq!(
            advertised(0x20, iso, &[&[], &[], &uac2_general(0x03)]),
            Some(PitchRequest::Uac2)
        );
        // An unknown protocol byte is UAC1, as in Linux.
        for protocol in [0x01, 0x10, 0xff] {
            assert_eq!(
                advertised(protocol, iso, &[&general]),
                Some(PitchRequest::Uac1)
            );
        }
        assert_eq!(advertised(0x30, iso, &[&uac2_general(0x03)]), None);
    }

    #[test]
    fn the_request_addresses_the_endpoint_with_the_versions_selector() {
        assert_eq!(
            request_fields(0x01, PitchRequest::Uac1),
            (0x22, 0x01, 0x0200, 0x0001, [1])
        );
        assert_eq!(
            request_fields(0x03, PitchRequest::Uac2),
            (0x22, 0x01, 0x0100, 0x0003, [1])
        );
    }

    struct Io(Vec<(u8, PitchRequest)>, Option<&'static str>);
    impl PitchIo for Io {
        fn set_pitch(&mut self, endpoint: u8, request: PitchRequest) -> Result<(), String> {
            self.0.push((endpoint, request));
            self.1.map_or(Ok(()), |error| Err(error.into()))
        }
    }

    // Whole-Low-wave review: Linux fails the endpoint prepare when the
    // Pitch Control SET fails (endpoint.c:1521-1523 -> pcm.c:255-259); only
    // the probe-time call ignores it (stream.c:1264). The UAC1 request is
    // Linux's own, so its refusal fails the open as on Linux. The UAC2
    // request is not (wIndex is the endpoint here, 0 in Linux, pcm.c:219-230),
    // so a device that refuses it may still be one Linux plays: logged, and
    // the stream continues (a recorded deviation).
    #[test]
    fn a_refused_uac1_pitch_fails_as_on_linux_and_a_refused_uac2_pitch_continues() {
        let mut io = Io(vec![], None);
        assert_eq!(enable(&mut io, 0x01, PitchRequest::Uac1), Ok(true));
        assert_eq!(io.0, [(0x01, PitchRequest::Uac1)]);
        let mut stalled = Io(vec![], Some("Pipe error"));
        assert!(matches!(
            enable(&mut stalled, 0x01, PitchRequest::Uac1),
            Err(Error::Control(_))
        ));
        let mut stalled = Io(vec![], Some("Pipe error"));
        assert_eq!(enable(&mut stalled, 0x02, PitchRequest::Uac2), Ok(false));
        let mut gone = Io(vec![], Some("pitch SET_CUR: no device"));
        assert_eq!(
            enable(&mut gone, 0x02, PitchRequest::Uac2),
            Err(Error::DeviceLost)
        );
    }
}
