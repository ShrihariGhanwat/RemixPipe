//! Descriptor-backed playback identities in interleaved USB wire order.
use super::*;
use crate::capture::ChannelMap;

pub(super) fn for_candidate(
    device: &Device<Context>,
    handle: &DeviceHandle<Context>,
    candidate: &IsoStreamCandidate,
) -> Result<ChannelMap, String> {
    if vendor_pcm::for_candidate(handle, candidate)?.is_some() {
        return unnamed(candidate.channels);
    }
    // Standard ADC3 DSD carries the HC Cluster's declared channel identities.
    // Reconstruct the route before exposing its map, just as at stream open.
    if candidate
        .native_dsd
        .is_some_and(|profile| profile.origin == native_dsd::NativeDsdOrigin::StandardAdc3)
    {
        let route = adc3_route_for_candidate(device, handle, candidate)?
            .ok_or("standard ADC3 DSD channel route disappeared")?;
        return adc3::capture_channel_map(&route);
    }
    // Legacy RAW_DATA has transport channels, without a PCM speaker assignment.
    if candidate.format_tag == FORMAT_TAG_DSD {
        return unnamed(candidate.channels);
    }
    if let Some(route) = adc3_route_for_candidate(device, handle, candidate)? {
        return adc3::capture_channel_map(&route);
    }
    let config = device
        .active_config_descriptor()
        .map_err(|e| e.to_string())?;
    let raw = read_active_configuration_bytes(handle, &config)
        .ok_or("cannot read playback channel descriptors")?;
    from_raw(
        &raw,
        candidate.interface_number,
        candidate.alt_setting,
        candidate.channels,
    )
}

/// Strict native DSD projection and original HC channel records for pinning.
pub(super) fn strict_native_dsd_maps(
    device: &Device<Context>,
    handle: &DeviceHandle<Context>,
    candidate: &IsoStreamCandidate,
) -> Result<(ChannelMap, ChannelMap), String> {
    if !candidate
        .native_dsd
        .is_some_and(|profile| profile.origin == native_dsd::NativeDsdOrigin::StandardAdc3)
    {
        return Err("native DSD alternate lacks explicit ADC3 channel evidence".into());
    }
    let route = adc3_route_for_candidate(device, handle, candidate)?
        .ok_or("native DSD ADC3 route disappeared")?;
    adc3::strict_dsd_channel_maps(&route)
}

fn unnamed(channels: u16) -> Result<ChannelMap, String> {
    ChannelMap::uac2(channels, 0).map_err(|e| format!("playback channel map: {e:?}"))
}

struct Interface<'a> {
    number: u8,
    alt: u8,
    class: u8,
    subclass: u8,
    protocol: u8,
    descriptors: Vec<&'a [u8]>,
}

/// Missing or ambiguous identities stay unnamed. Malformed descriptor chains
/// refuse negotiation rather than letting the map drift at stream open.
pub(super) fn from_raw(
    raw: &[u8],
    number: u8,
    alternate: u8,
    channels: u16,
) -> Result<ChannelMap, String> {
    from_raw_inner(raw, number, alternate, channels, false)
}

pub(super) fn from_raw_strict(
    raw: &[u8],
    number: u8,
    alternate: u8,
    channels: u16,
) -> Result<ChannelMap, String> {
    from_raw_inner(raw, number, alternate, channels, true)
}

fn from_raw_inner(
    raw: &[u8],
    number: u8,
    alternate: u8,
    channels: u16,
    strict: bool,
) -> Result<ChannelMap, String> {
    let mut interfaces: Vec<Interface<'_>> = Vec::new();
    let mut at = 0;
    while at < raw.len() {
        let length = usize::from(raw[at]);
        if length < 2 || length > raw.len() - at {
            return Err("malformed playback descriptor chain".into());
        }
        let d = &raw[at..at + length];
        match d[1] {
            4 => {
                if d.len() < 9 {
                    return Err("short playback interface descriptor".into());
                }
                interfaces.push(Interface {
                    number: d[2],
                    alt: d[3],
                    class: d[5],
                    subclass: d[6],
                    // DESC-12: an unknown AudioStreaming protocol is UAC1
                    // (stream.c:1178-1184).
                    protocol: if d[5] == 1 && d[6] == 2 {
                        super::scan::alsa_as_protocol(d[7])
                    } else {
                        d[7]
                    },
                    descriptors: Vec::new(),
                });
            }
            // Associations are read by `scan::audio_functions` (DESC-8).
            0x0b => {}
            _ => {
                if let Some(interface) = interfaces.last_mut() {
                    interface.descriptors.push(d);
                }
            }
        }
        at += length;
    }
    let selected: Vec<_> = interfaces
        .iter()
        .filter(|d| d.number == number && d.alt == alternate && d.class == 1 && d.subclass == 2)
        .collect();
    let [stream] = selected.as_slice() else {
        return Err("playback interface disappeared or duplicated".into());
    };
    let general: Vec<_> = stream
        .descriptors
        .iter()
        .copied()
        .filter(|d| d.len() >= 3 && d[1..3] == [0x24, 1])
        .collect();
    let [general] = general.as_slice() else {
        if strict && general.len() > 1 {
            return Err("duplicate playback general descriptors".into());
        }
        return unnamed(channels);
    };
    if strict {
        let formats: Vec<_> = stream
            .descriptors
            .iter()
            .copied()
            .filter(|d| d.len() >= 3 && d[1..3] == [0x24, 2])
            .collect();
        let [format] = formats.as_slice() else {
            return Err("missing or duplicate PCM format descriptor".into());
        };
        let valid = if stream.protocol == 0 {
            format.len() >= 8 && format[3] == 1 && {
                let rates = usize::from(format[7]);
                format.len() == if rates == 0 { 14 } else { 8 + rates * 3 }
            }
        } else {
            format.len() == 6 && format[3] == 1
        };
        if !valid {
            return Err("malformed PCM Type-I descriptor".into());
        }
        if stream.protocol == 0 && !negotiate::complete_uac1_type_i(&stream.descriptors.concat()) {
            return Err("incomplete UAC1 PCM Type-I descriptor".into());
        }
    }
    if strict
        && ((stream.protocol == 0 && general.len() != 7)
            || (stream.protocol == 0x20
                && (general.len() != 16 || u16::from(general[10]) != channels)))
    {
        return Err("malformed playback general descriptor".into());
    }
    let (terminal, as_mask) = match stream.protocol {
        0 if general.len() == 7 => (general[3], 0),
        0x20 if general.len() == 16 && u16::from(general[10]) == channels => (
            general[3],
            u32::from_le_bytes(general[11..15].try_into().unwrap()),
        ),
        _ => return unnamed(channels),
    };
    // FMT-5: masks are read as Linux's convert_chmap reads them, truncated to
    // the channel count with reserved bits ignored (stream.c:303-317).
    if as_mask != 0 {
        if strict {
            return ChannelMap::uac2(channels, as_mask)
                .map_err(|e| format!("malformed playback channel map: {e:?}"));
        }
        return Ok(ChannelMap::uac2_descriptor(channels, as_mask).unwrap_or(unnamed(channels)?));
    }
    // UAC2 needs one unambiguous owning IAD. UAC1 uses the AC header's
    // baInterfaceNr list; never search another audio function for a terminal ID.
    let functions = super::scan::audio_functions(raw);
    let owners: Vec<_> = interfaces.iter().filter(|ac| {
        if ac.class != 1 || ac.subclass != 1 || ac.alt != 0 || ac.protocol != stream.protocol { return false; }
        if stream.protocol == 0 {
            let headers: Vec<_> = ac.descriptors.iter().filter(|d| d.len() >= 8 && d[1..3] == [0x24, 1]).collect();
            matches!(headers.as_slice(), [h] if h.len() == 8 + usize::from(h[7]) && h[8..].contains(&number))
        } else {
            // DESC-8: the function as Linux associates it (card.c:397-441;
            // `scan::audio_functions`), sloppy and NuForce IADs included.
            let associations: Vec<_> = functions.iter().filter(|(_, ids)| ids.contains(&number)).collect();
            matches!(associations.as_slice(), [(control, _)] if *control == ac.number)
        }
    }).collect();
    let [owner] = owners.as_slice() else {
        return unnamed(channels);
    };
    // Duplicate entity IDs make even an otherwise valid Input Terminal ambiguous.
    let terminals: Vec<_> = owner
        .descriptors
        .iter()
        .copied()
        .filter(|d| d.len() >= 4 && d[1] == 0x24 && d[2] != 1 && d[3] == terminal)
        .collect();
    let [input] = terminals.as_slice() else {
        if strict && terminals.len() > 1 {
            return Err("duplicate playback terminal identity".into());
        }
        return unnamed(channels);
    };
    if input[2] != 2 || input.get(4..6) != Some(&[1, 1][..]) {
        return unnamed(channels);
    }
    let map = if stream.protocol == 0 && input.len() >= 12 && u16::from(input[7]) == channels {
        Some(if strict {
            ChannelMap::uac1(channels, u16::from_le_bytes([input[8], input[9]]))
        } else {
            ChannelMap::uac1_descriptor(channels, u16::from_le_bytes([input[8], input[9]]))
        })
    } else if stream.protocol == 0x20 && input.len() >= 17 && u16::from(input[8]) == channels {
        let mask = u32::from_le_bytes(input[9..13].try_into().unwrap());
        Some(if strict {
            ChannelMap::uac2(channels, mask)
        } else {
            ChannelMap::uac2_descriptor(channels, mask)
        })
    } else {
        None
    };
    match map {
        Some(Ok(map)) => Ok(map),
        Some(Err(error)) if strict => Err(format!("malformed playback channel map: {error:?}")),
        _ => unnamed(channels),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::ChannelPosition::*;
    #[test]
    fn strict_snapshot_rejects_malformed_type_and_mask() {
        let mut raw = uac2(3, 2, 3);
        raw.extend([6, 0x24, 2, 1, 4, 24]);
        assert_eq!(
            from_raw_strict(&raw, 1, 1, 2).unwrap().positions(),
            &[FrontLeft, FrontRight]
        );
        let mut invalid_format = raw.clone();
        let n = invalid_format.len();
        invalid_format[n - 3] = 2;
        assert!(from_raw_strict(&invalid_format, 1, 1, 2).is_err());
        let mut invalid_mask = uac2(0x8000_0001, 2, 3);
        invalid_mask.extend([6, 0x24, 2, 1, 4, 24]);
        assert!(from_raw_strict(&invalid_mask, 1, 1, 2).is_err());
    }
    fn interface(number: u8, alt: u8, subclass: u8, protocol: u8) -> Vec<u8> {
        vec![9, 4, number, alt, 0, 1, subclass, protocol, 0]
    }
    fn uac2(mask: u32, terminal_channels: u8, terminal_mask: u32) -> Vec<u8> {
        let mut raw = vec![8, 11, 0, 2, 1, 0, 0x20, 0];
        raw.extend(interface(0, 0, 1, 0x20));
        let mut terminal = vec![17, 0x24, 2, 7, 1, 1, 0, 9, terminal_channels];
        terminal.extend(terminal_mask.to_le_bytes());
        terminal.extend([0, 0, 0, 0]);
        raw.extend(terminal);
        raw.extend(interface(1, 1, 2, 0x20));
        let mut general = vec![16, 0x24, 1, 7, 0, 1, 1, 0, 0, 0, 2];
        general.extend(mask.to_le_bytes());
        general.push(0);
        raw.extend(general);
        raw
    }
    #[test]
    fn uac2_prefers_as_and_falls_back_only_for_equal_counts() {
        assert_eq!(
            from_raw(&uac2(0x30, 2, 3), 1, 1, 2).unwrap().positions(),
            &[BackLeft, BackRight]
        );
        assert_eq!(
            from_raw(&uac2(0, 2, 3), 1, 1, 2).unwrap().positions(),
            &[FrontLeft, FrontRight]
        );
        assert_eq!(
            from_raw(&uac2(0, 1, 3), 1, 1, 2).unwrap().positions(),
            &[Unspecified { index: 0 }, Unspecified { index: 1 }]
        );
    }
    // DESC-8: an IAD whose subclass or protocol is wrong still associates the
    // UAC2 control interface it holds (card.c:399-400).
    #[test]
    fn a_sloppy_iad_still_owns_its_terminal() {
        let mut raw = uac2(0, 2, 3);
        raw[5] = 1;
        raw[6] = 0;
        assert_eq!(
            from_raw(&raw, 1, 1, 2).unwrap().positions(),
            &[FrontLeft, FrontRight]
        );
    }
    #[test]
    fn absent_or_overlapping_association_never_borrows_terminal() {
        let raw = uac2(0, 2, 3);
        assert_eq!(from_raw(&raw[8..], 1, 1, 2).unwrap(), unnamed(2).unwrap());
        let mut overlap = vec![8, 11, 0, 2, 1, 0, 0x20, 0];
        overlap.extend(raw);
        assert_eq!(from_raw(&overlap, 1, 1, 2).unwrap(), unnamed(2).unwrap());
    }
    #[test]
    fn uac1_uses_linked_terminal_only_at_matching_count() {
        let mut raw = interface(0, 0, 1, 0);
        raw.extend([9, 0x24, 1, 0, 1, 0, 0, 1, 1]);
        raw.extend([12, 0x24, 2, 7, 1, 1, 0, 2, 0x30, 0, 0, 0]);
        raw.extend(interface(1, 1, 2, 0));
        raw.extend([7, 0x24, 1, 7, 0, 1, 0]);
        assert_eq!(
            from_raw(&raw, 1, 1, 2).unwrap().positions(),
            &[BackLeft, BackRight]
        );
        assert_eq!(from_raw(&raw, 1, 1, 1).unwrap(), unnamed(1).unwrap());
    }
    // FMT-5: Linux's convert_chmap labels set bits until it has `channels`
    // positions and ignores bits past its table (stream.c:303-317), so a
    // 2-channel alternate that copies a 5.1 mask is FL/FR, and a reserved bit
    // does not erase the named ones.
    #[test]
    fn over_populated_and_reserved_masks_truncate_as_linux_does() {
        assert_eq!(
            from_raw(&uac2(0x3f, 2, 3), 1, 1, 2).unwrap().positions(),
            &[FrontLeft, FrontRight]
        );
        assert_eq!(
            from_raw(&uac2(0x4000_0030, 2, 3), 1, 1, 2)
                .unwrap()
                .positions(),
            &[BackLeft, BackRight]
        );
        assert_eq!(
            from_raw(&uac2(0x8000_0004, 2, 3), 1, 1, 2)
                .unwrap()
                .positions(),
            &[FrontCenter, Unspecified { index: 1 }]
        );
        // The terminal fallback (AS mask 0) truncates the same way.
        assert_eq!(
            from_raw(&uac2(0, 2, 0x3f), 1, 1, 2).unwrap().positions(),
            &[FrontLeft, FrontRight]
        );
        let mut raw = interface(0, 0, 1, 0);
        raw.extend([9, 0x24, 1, 0, 1, 0, 0, 1, 1]);
        raw.extend([12, 0x24, 2, 7, 1, 1, 0, 2, 0x3f, 0x10, 0, 0]);
        raw.extend(interface(1, 1, 2, 0));
        raw.extend([7, 0x24, 1, 7, 0, 1, 0]);
        assert_eq!(
            from_raw(&raw, 1, 1, 2).unwrap().positions(),
            &[FrontLeft, FrontRight]
        );
    }
    #[test]
    fn malformed_and_unknown_masks_do_not_invent_speakers() {
        assert!(from_raw(&[1], 1, 1, 2).is_err());
        assert_eq!(
            from_raw(&uac2(1 << 30, 2, 3), 1, 1, 2).unwrap(),
            unnamed(2).unwrap()
        );
        assert_eq!(
            from_raw(&uac2(0x8000_0000, 2, 3), 1, 1, 2).unwrap(),
            unnamed(2).unwrap()
        );
    }
}
