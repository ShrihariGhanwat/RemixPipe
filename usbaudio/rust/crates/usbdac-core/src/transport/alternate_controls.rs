//! Standard AudioStreaming alternate-setting controls (UAC2 and ADC3).

use crate::descriptors::DescriptorIter;
use log::warn as log_warn;

/// Selector of Active Alternate Setting (CS 0x01), which the library no longer reads.
#[cfg(test)]
pub(super) const AS_ACTIVE_ALT_SETTING_CONTROL: u16 = 0x0100;
pub(super) const AS_VALID_ALT_SETTINGS_CONTROL: u16 = 0x0200;
pub(super) const MAX_VALID_ALTERNATES_REPLY_LEN: usize = 33;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct AlternateControls {
    pub(super) active: bool,
    pub(super) valid: bool,
}

pub(super) fn advertised_controls(protocol: u8, extra: &[u8]) -> Result<AlternateControls, String> {
    let standard_length = match protocol {
        0x20 => 16,
        0x30 => 23,
        _ => return Ok(AlternateControls::default()),
    };
    let mut controls = None;
    for descriptor in DescriptorIter::new(extra) {
        // Short private UAC2 descriptors and absent BADD descriptors have no
        // standard bmControls field; retain their existing transport behavior.
        if descriptor.len() != standard_length || descriptor[1] != 0x24 || descriptor[2] != 1 {
            continue;
        }
        if controls.is_some() {
            return Err("duplicate standard AudioStreaming AS_GENERAL descriptor".into());
        }
        let bitmap = if protocol == 0x30 {
            u32::from_le_bytes(descriptor[4..8].try_into().unwrap())
        } else {
            u32::from(descriptor[4])
        };
        let active = read_only_control(bitmap & 3, "Active Alternate Setting")?;
        let valid = read_only_control((bitmap >> 2) & 3, "Valid Alternate Settings")?;
        if active && !valid {
            return Err(
                "Active Alternate Setting requires Valid Alternate Settings control".into(),
            );
        }
        controls = Some(AlternateControls { active, valid });
    }
    Ok(controls.unwrap_or_default())
}

fn read_only_control(value: u32, name: &str) -> Result<bool, String> {
    match value {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(format!("{name} control must be absent or read-only")),
    }
}

// A clear candidate bit is meaningful only after validating the entire reply
// against the owning interface's declared alternate settings.
pub(super) fn valid_alternate_is_available(
    response: &[u8],
    declared: &[u8],
    requested: u8,
) -> Result<bool, String> {
    let size = response.first().copied().unwrap_or(0) as usize;
    if !(1..=32).contains(&size) || response.len() != 1 + size {
        return Err("Valid Alternate Settings reply must contain bSize (1..32) and exactly that many bitmap bytes".into());
    }
    let bitmap = &response[1..];
    if declared
        .iter()
        .any(|&alternate| usize::from(alternate) / 8 >= size)
    {
        return Err(
            "Valid Alternate Settings bitmap does not cover all declared alternates".into(),
        );
    }
    if bitmap[0] & 1 == 0 {
        return Err("Valid Alternate Settings reply does not mark alternate zero valid".into());
    }
    for (byte_index, byte) in bitmap.iter().copied().enumerate() {
        for bit in 0..8 {
            if byte & (1 << bit) != 0 {
                let alternate = (byte_index * 8 + bit) as u8;
                if !declared.contains(&alternate) {
                    return Err(format!("Valid Alternate Settings reply marks undeclared alternate {alternate} valid"));
                }
            }
        }
    }
    if !declared.contains(&requested) {
        return Err(format!("requested alternate {requested} is not declared"));
    }
    let requested_index = usize::from(requested);
    Ok(bitmap[requested_index / 8] & (1 << (requested_index % 8)) != 0)
}

/// What the descriptors say about the standard controls of one non-zero
/// AudioStreaming alternate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct AlternateAdvertisement {
    /// This alternate's own AS_GENERAL bmControls (`Err` for a reserved bit
    /// pair or a duplicate descriptor).
    pub(super) own: Result<AlternateControls, String>,
    /// Another non-zero alternate of the interface, same protocol, advertises
    /// Valid Alternate Settings: the control describes the whole interface.
    pub(super) sibling_valid: bool,
    /// Every alternate setting number the interface declares.
    pub(super) declared: Vec<u8>,
}

/// The requests the alternate-setting checks send, apart from usbfs so the
/// host tests can record the sequence.
pub(super) trait AlternateBus {
    /// Class GET_CUR of an AudioStreaming interface control (`value` is
    /// CS << 8), into `response`; the reply length.
    fn get_alternate_control(
        &mut self,
        interface: u8,
        value: u16,
        response: &mut [u8],
    ) -> Result<usize, String>;
    /// SET_INTERFACE, including any retry and interface delay.
    fn set_interface(&mut self, interface: u8, alternate: u8) -> Result<(), String>;
}

/// Whether `alternate` may be selected now. `advertisement` is `None` for
/// alternate 0 and for a non-AudioStreaming interface (always available).
///
/// The Valid Alternate Settings control is optional (UAC2 §5.2.6.1.2, ADC3
/// §5.2.2.1.2), and Linux reads it only for the devices with
/// `QUIRK_FLAG_VALIDATE_RATES`, warning that the request "may lead to
/// unexpected USB bus behavior" (`references/linux/sound/usb/format.c:556-561`,
/// `validate_sample_rate_table_v2v3`); even then a failed read is "not valid
/// information", never fatal (`format.c:524-538`, `check_valid_altsetting_v2v3`).
/// So it is a hint here: a reserved bmControls pair (UAC2 §4.9.2), a stall,
/// or a short, padded or inconsistent reply is logged and the alternate is
/// treated as available, as the descriptors select it. Only a well-formed
/// reply that clears the alternate refuses it (`Ok(false)`): the callers that
/// pick another alternate, or refuse an alternate the device marks invalid at
/// the programmed rate, act only on that. A gone device is still an error.
/// The request is sent only where that decision is made: before a
/// SET_INTERFACE and by the live-alternate recovery paths.
pub(super) fn live_availability(
    bus: &mut impl AlternateBus,
    interface: u8,
    alternate: u8,
    advertisement: Option<&AlternateAdvertisement>,
) -> Result<bool, String> {
    let Some(advertisement) = advertisement else {
        return Ok(true);
    };
    let own_valid = match &advertisement.own {
        Ok(controls) => controls.valid,
        Err(reason) => {
            log_warn!(
                "[USB] interface {interface} alternate {alternate}: AS_GENERAL bmControls ignored ({reason}); Valid Alternate Settings is used only if another alternate advertises it"
            );
            false
        }
    };
    if !(own_valid || advertisement.sibling_valid) {
        return Ok(true);
    }
    let mut response = [0; MAX_VALID_ALTERNATES_REPLY_LEN];
    let reply = bus
        .get_alternate_control(interface, AS_VALID_ALT_SETTINGS_CONTROL, &mut response)
        .and_then(|length| {
            if length > response.len() {
                Err("Alternate control response exceeds requested length".into())
            } else {
                valid_alternate_is_available(
                    &response[..length],
                    &advertisement.declared,
                    alternate,
                )
            }
        });
    match reply {
        Ok(available) => Ok(available),
        Err(error) if crate::error::is_device_gone(&error) => Err(error),
        Err(reason) => {
            log_warn!(
                "[USB] interface {interface} alternate {alternate}: Valid Alternate Settings unavailable ({reason}); selecting the alternate the descriptors chose"
            );
            Ok(true)
        }
    }
}

/// Selects `alternate` unless the live check refuses it: `Ok(false)` before
/// any SET_INTERFACE. No Active Alternate Setting read follows the
/// SET_INTERFACE: it decides nothing, and Linux never sends it
/// (`references/linux/sound/usb/endpoint.c:920-955`, `endpoint_set_interface`).
pub(super) fn select_alternate(
    bus: &mut impl AlternateBus,
    interface: u8,
    alternate: u8,
    advertisement: Option<&AlternateAdvertisement>,
) -> Result<bool, String> {
    if !live_availability(bus, interface, alternate, advertisement)? {
        return Ok(false);
    }
    bus.set_interface(interface, alternate)?;
    Ok(true)
}

/// [`select_alternate`] for a caller that has no other alternate to try:
/// a refusal is an error. Every `ClaimedHandle::set_alternate_setting` is
/// this, including the `FORCE_IFACE_RESET` reset's alt 0 and alt N
/// (`iface_reset`), so a device that advertises Valid Alternate Settings is
/// asked for it before alt N there too.
pub(super) fn set_alternate(
    bus: &mut impl AlternateBus,
    interface: u8,
    alternate: u8,
    advertisement: Option<&AlternateAdvertisement>,
) -> Result<(), String> {
    if select_alternate(bus, interface, alternate, advertisement)? {
        Ok(())
    } else {
        Err(format!(
            "requested alternate {alternate} is not currently valid"
        ))
    }
}

/// [`advertised_controls`] for a check that only uses the answer as a hint:
/// a reserved bit pair, Active without Valid, or a duplicate AS_GENERAL is
/// logged and read as no control advertised.
pub(super) fn advisory_controls(
    protocol: u8,
    extra: &[u8],
    interface: u8,
    alternate: u8,
) -> AlternateControls {
    advertised_controls(protocol, extra).unwrap_or_else(|reason| {
        log_warn!(
            "[USB] interface {interface} alternate {alternate}: AS_GENERAL bmControls ignored ({reason})"
        );
        AlternateControls::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn general(protocol: u8, controls: u32) -> Vec<u8> {
        let mut descriptor = vec![0; if protocol == 0x20 { 16 } else { 23 }];
        descriptor[0] = descriptor.len() as u8;
        descriptor[1] = 0x24;
        descriptor[2] = 1;
        descriptor[4..8].copy_from_slice(&controls.to_le_bytes());
        descriptor
    }

    #[test]
    fn standard_controls_are_read_only_and_active_requires_valid() {
        for protocol in [0x20, 0x30] {
            for (bitmap, expected) in [(0, (false, false)), (4, (false, true)), (5, (true, true))] {
                let result = advertised_controls(protocol, &general(protocol, bitmap)).unwrap();
                assert_eq!((result.active, result.valid), expected);
            }
            for bitmap in [1, 2, 3, 6, 7, 8, 12, 13] {
                assert!(advertised_controls(protocol, &general(protocol, bitmap)).is_err());
            }
            let mut duplicate = general(protocol, 5);
            duplicate.extend(general(protocol, 5));
            assert!(advertised_controls(protocol, &duplicate).is_err());
        }
    }

    #[test]
    fn absent_and_private_descriptors_do_not_advertise_standard_controls() {
        for protocol in [0, 0x20, 0x30] {
            assert_eq!(
                advertised_controls(protocol, &[]).unwrap(),
                AlternateControls::default()
            );
        }
        assert_eq!(
            advertised_controls(0x20, &[7, 0x24, 1, 1, 0xff, 0xff, 0xff]).unwrap(),
            AlternateControls::default()
        );
    }

    #[test]
    fn valid_alternates_enforce_exact_size_zero_and_sparse_membership() {
        assert_eq!(
            valid_alternate_is_available(&[1, 0b1001], &[0, 3], 3),
            Ok(true)
        );
        for response in [
            vec![],
            vec![0],
            vec![33],
            vec![1],
            vec![1, 9, 0],
            vec![2, 9],
            vec![1, 8],
            vec![1, 11],
        ] {
            assert!(valid_alternate_is_available(&response, &[0, 3], 3).is_err());
        }
        assert_eq!(valid_alternate_is_available(&[1, 1], &[0, 3], 3), Ok(false));
        assert!(valid_alternate_is_available(&[1, 1], &[0, 8], 8).is_err());
        assert!(valid_alternate_is_available(&[1, 1], &[3], 0).is_err());
        assert!(valid_alternate_is_available(&[1, 1], &[0, 3], 2).is_err());
        assert!(valid_alternate_is_available(&[1, 1], &[0, 3], 255).is_err());
    }

    #[test]
    fn bitmap_covers_alternate_255_without_wrapping() {
        let mut response = vec![0; MAX_VALID_ALTERNATES_REPLY_LEN];
        response[0] = 32;
        response[1] = 1;
        response[32] = 0x80;
        assert_eq!(
            valid_alternate_is_available(&response, &[0, 255], 255),
            Ok(true)
        );
        assert!(valid_alternate_is_available(&response, &[0, 254], 254).is_err());
        assert!(valid_alternate_is_available(&[1, 3], &[0, 1, 255], 1).is_err());
        response[32] = 0;
        assert_eq!(
            valid_alternate_is_available(&response, &[0, 255], 255),
            Ok(false)
        );
        assert_eq!(
            valid_alternate_is_available(&response, &[0, 255], 0),
            Ok(true)
        );
    }

    /// A fake AudioStreaming interface: answers Valid and Active Alternate
    /// Settings GET_CUR from a script and records every request in order.
    #[derive(Default)]
    struct FakeBus {
        /// `Err` stalls; `Ok(bytes)` is the reply (truncated to wLength).
        valid: Option<Result<Vec<u8>, String>>,
        active: Option<Result<Vec<u8>, String>>,
        requests: Vec<Request>,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Request {
        GetValid,
        GetActive,
        SetInterface(u8, u8),
    }

    impl AlternateBus for FakeBus {
        fn get_alternate_control(
            &mut self,
            _interface: u8,
            value: u16,
            response: &mut [u8],
        ) -> Result<usize, String> {
            let reply = match value {
                AS_VALID_ALT_SETTINGS_CONTROL => {
                    self.requests.push(Request::GetValid);
                    self.valid.clone()
                }
                AS_ACTIVE_ALT_SETTING_CONTROL => {
                    self.requests.push(Request::GetActive);
                    self.active.clone()
                }
                other => panic!("unexpected control {other:#06x}"),
            }
            .unwrap_or_else(|| Err("unanswered".into()))?;
            let length = reply.len().min(response.len());
            response[..length].copy_from_slice(&reply[..length]);
            Ok(length)
        }

        fn set_interface(&mut self, interface: u8, alternate: u8) -> Result<(), String> {
            self.requests
                .push(Request::SetInterface(interface, alternate));
            Ok(())
        }
    }

    /// Alternate 1 of interface 2 (alternates 0 and 1) advertising both
    /// controls read-only, as `general(0x20, 5)` decodes.
    fn advertises_both() -> AlternateAdvertisement {
        AlternateAdvertisement {
            own: Ok(AlternateControls {
                active: true,
                valid: true,
            }),
            sibling_valid: false,
            declared: vec![0, 1],
        }
    }

    // ALSA reads Valid Alternate Settings only with QUIRK_FLAG_VALIDATE_RATES
    // and treats a failed read as "no information" (format.c:524-538,
    // 556-561); it never reads Active Alternate Setting
    // (endpoint.c:920-955 sends SET_INTERFACE alone).
    #[test]
    fn a_stalled_valid_alternates_read_does_not_fail_the_switch() {
        let mut bus = FakeBus {
            valid: Some(Err("Broken pipe (os error 32)".into())),
            ..Default::default()
        };
        assert_eq!(
            select_alternate(&mut bus, 2, 1, Some(&advertises_both())),
            Ok(true)
        );
        assert_eq!(
            bus.requests,
            vec![Request::GetValid, Request::SetInterface(2, 1)]
        );
    }

    #[test]
    fn short_padded_or_inconsistent_valid_replies_are_no_information() {
        for reply in [
            vec![],              // nothing
            vec![1],             // bSize without its bitmap
            vec![1, 0b11, 0, 0], // padded past bSize
            vec![1, 0b10],       // alternate 0 not marked valid
            vec![1, 0b111],      // undeclared alternate 2 marked valid
            vec![0],             // bSize 0
        ] {
            let mut bus = FakeBus {
                valid: Some(Ok(reply.clone())),
                active: Some(Ok(vec![1])),
                ..Default::default()
            };
            assert_eq!(
                select_alternate(&mut bus, 2, 1, Some(&advertises_both())),
                Ok(true),
                "reply {reply:?}"
            );
            assert_eq!(
                bus.requests,
                vec![Request::GetValid, Request::SetInterface(2, 1)],
                "reply {reply:?}"
            );
        }
    }

    #[test]
    fn a_well_formed_clear_bit_still_refuses_the_alternate_before_set_interface() {
        let mut bus = FakeBus {
            valid: Some(Ok(vec![1, 0b01])),
            ..Default::default()
        };
        assert_eq!(
            select_alternate(&mut bus, 2, 1, Some(&advertises_both())),
            Ok(false)
        );
        assert_eq!(bus.requests, vec![Request::GetValid]);
        let mut bus = FakeBus {
            valid: Some(Ok(vec![1, 0b01])),
            ..Default::default()
        };
        assert_eq!(
            live_availability(&mut bus, 2, 1, Some(&advertises_both())),
            Ok(false)
        );
    }

    #[test]
    fn no_active_alternate_read_follows_set_interface() {
        // A wrong, stalled or well-formed Active reply: never asked for.
        for active in [Ok(vec![0]), Err("stall".to_string()), Ok(vec![1])] {
            let mut bus = FakeBus {
                valid: Some(Ok(vec![1, 0b11])),
                active: Some(active),
                ..Default::default()
            };
            assert_eq!(
                select_alternate(&mut bus, 2, 1, Some(&advertises_both())),
                Ok(true)
            );
            assert_eq!(
                bus.requests,
                vec![Request::GetValid, Request::SetInterface(2, 1)]
            );
        }
    }

    #[test]
    fn a_reserved_bit_pair_sends_no_control_request_and_does_not_fail() {
        for bitmap in [3, 2, 0b1100, 0b1000, 1] {
            let mut bus = FakeBus::default();
            let advertisement = AlternateAdvertisement {
                own: advertised_controls(0x20, &general(0x20, bitmap)),
                sibling_valid: false,
                declared: vec![0, 1],
            };
            assert!(advertisement.own.is_err(), "bitmap {bitmap:#b}");
            assert_eq!(
                select_alternate(&mut bus, 2, 1, Some(&advertisement)),
                Ok(true),
                "bitmap {bitmap:#b}"
            );
            assert_eq!(bus.requests, vec![Request::SetInterface(2, 1)]);
        }
    }

    #[test]
    fn a_reserved_own_pair_still_reads_a_siblings_valid_control() {
        let mut bus = FakeBus {
            valid: Some(Ok(vec![1, 0b001])),
            ..Default::default()
        };
        let advertisement = AlternateAdvertisement {
            own: advertised_controls(0x20, &general(0x20, 3)),
            sibling_valid: true,
            declared: vec![0, 1, 2],
        };
        assert_eq!(
            select_alternate(&mut bus, 2, 1, Some(&advertisement)),
            Ok(false)
        );
        assert_eq!(bus.requests, vec![Request::GetValid]);
    }

    #[test]
    fn a_gone_device_is_still_an_error() {
        let mut bus = FakeBus {
            valid: Some(Err(
                "USB interface 2 alternate control 0x0200: No such device (os error 19)".into(),
            )),
            ..Default::default()
        };
        assert!(select_alternate(&mut bus, 2, 1, Some(&advertises_both())).is_err());
        assert!(bus
            .requests
            .iter()
            .all(|request| *request == Request::GetValid));
    }

    #[test]
    fn alternate_zero_and_non_streaming_interfaces_send_set_interface_alone() {
        let mut bus = FakeBus::default();
        assert_eq!(select_alternate(&mut bus, 2, 0, None), Ok(true));
        assert_eq!(bus.requests, vec![Request::SetInterface(2, 0)]);
    }

    #[test]
    fn the_status_monitor_reads_a_reserved_pair_as_no_control() {
        for bitmap in [1, 2, 3, 6, 7, 8, 12, 13] {
            assert_eq!(
                advisory_controls(0x20, &general(0x20, bitmap), 2, 1),
                AlternateControls::default(),
                "bitmap {bitmap:#b}"
            );
        }
        assert_eq!(
            advisory_controls(0x30, &general(0x30, 5), 2, 1),
            AlternateControls {
                active: true,
                valid: true
            }
        );
    }
}
