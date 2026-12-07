//! Class-specific AudioStreaming descriptor decoders (DESC-11).
//!
//! UAC 1.0 and UAC 2.0 reuse the same subtypes with different layouts, and a
//! descriptor does not say which version it is: the interface protocol does
//! (`references/linux/sound/usb/stream.c` reads the protocol first). These
//! byte-slice decoders tell the layouts apart by `bLength`, which the specs
//! keep apart for every valid descriptor:
//! - Format Type I and III: UAC 2.0 is 6 bytes (`include/linux/usb/audio-v2.h`
//!   56-63; Focusrite extends it to 10), a UAC 1.0 rate table needs at least
//!   11 (`8 + 3n`, or 14 continuous; `include/uapi/linux/usb/audio.h` 511-536,
//!   `references/linux/sound/usb/format.c:211`).
//! - Format Type II: UAC 2.0 is 8 bytes (Frmts20 Table 2-3), UAC 1.0 is
//!   `9 + 3n` (`audio.h` 563-571).
//! - CS isochronous endpoint: UAC 1.0 is 7 bytes (`audio.h` 608-615), UAC 2.0
//!   is 8 (`audio-v2.h` 201-209).
//! - AS_GENERAL: UAC 1.0 is 7 bytes (`audio.h` 491-498), UAC 2.0 is 16
//!   (`audio-v2.h` 184-195); use [`parse_uac1_as_general`] or
//!   [`parse_uac2_as_general`] when the protocol is known.

use super::constants::*;
use super::helpers::{descriptor_bytes, read_u16_le, read_u32_le, require_len};
use super::parser_trait::DescriptorParser;
use super::types::*;
use super::validation::{
    validate_as_interface_general, validate_format_type_i, validate_format_type_ii,
    validate_format_type_iii,
};
use crate::descriptors::error::DescriptorError;

pub struct AudioStreamingParser;

/// The shortest UAC 1.0 Type I or III descriptor: one 3-byte rate after the
/// 8-byte header. Shorter ones are the UAC 2.0 layout.
const UAC1_TYPE_I_MIN_LEN: usize = 11;
/// The UAC 2.0 Type II descriptor is 8 bytes; UAC 1.0 has a rate table after it.
const UAC2_TYPE_II_LEN: usize = 8;
/// The UAC 2.0 CS isochronous endpoint descriptor is 8 bytes, UAC 1.0 is 7.
const UAC2_EP_GENERAL_LEN: usize = 8;
/// The UAC 2.0 AS_GENERAL descriptor is 16 bytes, UAC 1.0 is 7.
const UAC2_AS_GENERAL_LEN: usize = 16;

fn read_u24_le(data: &[u8], offset: usize) -> Result<u32, DescriptorError> {
    require_len(data, offset + 3)?;
    Ok(u32::from_le_bytes([
        data[offset],
        data[offset + 1],
        data[offset + 2],
        0,
    ]))
}

/// A UAC 1.0 sampling frequency table at `offset` (bSamFreqType there, rates
/// after it): `[tLower, tUpper]` when continuous, else each discrete rate.
fn uac1_rates(data: &[u8], offset: usize) -> Result<(u8, Vec<u32>), DescriptorError> {
    let kind = *data
        .get(offset)
        .ok_or_else(|| DescriptorError::Invalid("missing bSamFreqType".to_string()))?;
    // format.c:211: `fmt[0] < offset + 1 + 3 * (nr_rates ? nr_rates : 2)`.
    let count = if kind == 0 { 2 } else { usize::from(kind) };
    require_len(data, offset + 1 + 3 * count)?;
    let rates = (0..count)
        .map(|i| read_u24_le(data, offset + 1 + 3 * i))
        .collect::<Result<_, _>>()?;
    Ok((kind, rates))
}

/// The UAC 2.0 AS_GENERAL bmFormats as a single format tag, for the legacy
/// [`AsInterfaceGeneralV2::w_format_tag`]: the lowest set Type I bit plus one
/// (PCM 1, PCM8 2, IEEE_FLOAT 3, ...), and PCM for an empty bitmap, as Linux
/// reads it (`format.c:91-97`).
fn uac2_format_tag(bm_formats: u32) -> u16 {
    if bm_formats == 0 {
        1
    } else {
        bm_formats.trailing_zeros() as u16 + 1
    }
}

/// Decode a UAC 1.0 AS_GENERAL descriptor (`uac1_as_header_descriptor`,
/// `include/uapi/linux/usb/audio.h` 491-498): bTerminalLink, bDelay,
/// wFormatTag. Linux needs at least 7 bytes (`stream.c` 743-748).
pub fn parse_uac1_as_general(data: &[u8]) -> Result<AsInterfaceGeneralV1, DescriptorError> {
    let data = descriptor_bytes(data, 7)?;
    if data[1] != USB_DT_CS_INTERFACE || data[2] != UAC2_AS_GENERAL {
        return Err(DescriptorError::Invalid("not AS general".to_string()));
    }
    Ok(AsInterfaceGeneralV1 {
        b_terminal_link: data[3],
        b_delay: data[4],
        w_format_tag: read_u16_le(data, 5)?,
    })
}

/// Decode a UAC 2.0 AS_GENERAL descriptor (`uac2_as_header_descriptor`,
/// `include/linux/usb/audio-v2.h` 184-195). Linux needs at least 16 bytes
/// (`stream.c` 774-779).
pub fn parse_uac2_as_general(data: &[u8]) -> Result<Uac2AsGeneral, DescriptorError> {
    let data = descriptor_bytes(data, UAC2_AS_GENERAL_LEN)?;
    if data[1] != USB_DT_CS_INTERFACE || data[2] != UAC2_AS_GENERAL {
        return Err(DescriptorError::Invalid("not AS general".to_string()));
    }
    Ok(Uac2AsGeneral {
        b_terminal_link: data[3],
        bm_controls: data[4],
        b_format_type: data[5],
        bm_formats: read_u32_le(data, 6)?,
        b_nr_channels: data[10],
        bm_channel_config: read_u32_le(data, 11)?,
        i_channel_names: data[15],
    })
}

impl AudioStreamingParser {
    /// A UAC 1.0 header (under 16 bytes) is `GeneralV1`. A 16-byte UAC 2.0
    /// header does not fit [`AsInterfaceGeneralV2`]: it is returned as
    /// `GeneralV2` with `b_delay` 0, `bm_controls` its one-byte bmControls and
    /// `w_format_tag` the lowest bmFormats bit as a tag.
    #[deprecated(
        note = "AsInterfaceGeneralV2 cannot hold a UAC 2.0 AS_GENERAL; use parse_uac1_as_general or parse_uac2_as_general"
    )]
    pub fn parse_as_general(
        &self,
        data: &[u8],
    ) -> Result<AudioStreamingDescriptor, DescriptorError> {
        let data = descriptor_bytes(data, 7)?;
        if data[1] != USB_DT_CS_INTERFACE || data[2] != UAC2_AS_GENERAL {
            return Err(DescriptorError::Invalid("not AS general".to_string()));
        }
        if data.len() < UAC2_AS_GENERAL_LEN {
            return parse_uac1_as_general(data).map(AudioStreamingDescriptor::GeneralV1);
        }
        let uac2 = parse_uac2_as_general(data)?;
        let g = AsInterfaceGeneralV2 {
            b_terminal_link: uac2.b_terminal_link,
            b_delay: 0,
            bm_controls: u16::from(uac2.bm_controls),
            w_format_tag: uac2_format_tag(uac2.bm_formats),
        };
        validate_as_interface_general(&g)?;
        Ok(AudioStreamingDescriptor::GeneralV2(g))
    }

    /// Either layout as [`AsInterfaceGeneral`], with the mapping of
    /// [`Self::parse_as_general`]; a UAC 1.0 header has `bm_controls` 0.
    #[deprecated(
        note = "AsInterfaceGeneral cannot hold a UAC 2.0 AS_GENERAL; use parse_uac1_as_general or parse_uac2_as_general"
    )]
    pub fn parse_as_general_v2(&self, data: &[u8]) -> Result<AsInterfaceGeneral, DescriptorError> {
        #[allow(deprecated)]
        let g = match self.parse_as_general(data)? {
            AudioStreamingDescriptor::GeneralV2(g) => g,
            AudioStreamingDescriptor::GeneralV1(g) => AsInterfaceGeneral {
                b_terminal_link: g.b_terminal_link,
                b_delay: g.b_delay,
                w_format_tag: g.w_format_tag,
                bm_controls: 0,
            },
            _ => unreachable!("parse_as_general returns a general descriptor"),
        };
        validate_as_interface_general(&g)?;
        Ok(g)
    }

    /// Format Type I, either layout (see the module notes). UAC 1.0 fills
    /// `b_subslot_size` from bSubframeSize and `sample_rates` from its table
    /// (`[tLower, tUpper]` when `b_sam_freq_type` is 0); UAC 2.0 has no rate
    /// table, so `b_sam_freq_type` is 0 and `sample_rates` is empty.
    pub fn parse_format_type_i(&self, data: &[u8]) -> Result<FormatTypeI, DescriptorError> {
        let data = descriptor_bytes(data, 6)?;
        if data[1] != USB_DT_CS_INTERFACE
            || data[2] != UAC2_FORMAT_TYPE
            || data[3] != UAC2_FORMAT_TYPE_I
        {
            return Err(DescriptorError::Invalid("not format type I".to_string()));
        }
        let f = if data.len() >= UAC1_TYPE_I_MIN_LEN {
            let (b_sam_freq_type, sample_rates) = uac1_rates(data, 7)?;
            FormatTypeI {
                b_subslot_size: data[5],
                b_bit_resolution: data[6],
                b_sam_freq_type,
                sample_rates,
            }
        } else {
            FormatTypeI {
                b_subslot_size: data[4],
                b_bit_resolution: data[5],
                b_sam_freq_type: 0,
                sample_rates: Vec::new(),
            }
        };
        validate_format_type_i(&f)?;
        Ok(f)
    }

    /// Format Type II, either layout. UAC 2.0 has wSlotsPerFrame where UAC 1.0
    /// has wSamplesPerFrame, both in `w_samples_per_frame`, and no rate table.
    pub fn parse_format_type_ii(&self, data: &[u8]) -> Result<FormatTypeII, DescriptorError> {
        let data = descriptor_bytes(data, UAC2_TYPE_II_LEN)?;
        if data[1] != USB_DT_CS_INTERFACE
            || data[2] != UAC2_FORMAT_TYPE
            || data[3] != UAC2_FORMAT_TYPE_II
        {
            return Err(DescriptorError::Invalid("not format type II".to_string()));
        }
        let (b_sam_freq_type, sample_rates) = if data.len() > UAC2_TYPE_II_LEN {
            uac1_rates(data, 8)?
        } else {
            (0, Vec::new())
        };
        let f = FormatTypeII {
            w_max_bit_rate: read_u16_le(data, 4)?,
            w_samples_per_frame: read_u16_le(data, 6)?,
            b_sam_freq_type,
            sample_rates,
        };
        validate_format_type_ii(&f)?;
        Ok(f)
    }

    /// Format Type III, either layout: UAC 1.0 has the Type I layout
    /// (bSubframeSize at 5), UAC 2.0 is 6 bytes (bSubslotSize at 4).
    pub fn parse_format_type_iii(&self, data: &[u8]) -> Result<FormatTypeIII, DescriptorError> {
        let data = descriptor_bytes(data, 6)?;
        if data[1] != USB_DT_CS_INTERFACE
            || data[2] != UAC2_FORMAT_TYPE
            || data[3] != UAC2_FORMAT_TYPE_III
        {
            return Err(DescriptorError::Invalid("not format type III".to_string()));
        }
        let at = if data.len() >= UAC1_TYPE_I_MIN_LEN {
            5
        } else {
            4
        };
        let f = FormatTypeIII {
            b_subslot_size: data[at],
            b_bit_resolution: data[at + 1],
        };
        validate_format_type_iii(&f)?;
        Ok(f)
    }

    /// The CS isochronous endpoint descriptor, either layout. The UAC 2.0
    /// bmControls byte (offset 4) has no field here; `bm_attributes` is
    /// bmAttributes in both versions.
    pub fn parse_endpoint_specific(
        &self,
        data: &[u8],
    ) -> Result<EndpointSpecific, DescriptorError> {
        const LEN: usize = 5;
        let data = descriptor_bytes(data, LEN)?;
        if data[1] != USB_DT_CS_ENDPOINT {
            return Err(DescriptorError::Invalid("not CS endpoint".to_string()));
        }
        let (units, delay) = if data.len() >= UAC2_EP_GENERAL_LEN {
            (data[5], read_u16_le(data, 6)?)
        } else {
            (
                data[4],
                if data.len() >= 7 {
                    read_u16_le(data, 5)?
                } else {
                    0
                },
            )
        };
        #[allow(deprecated)]
        Ok(EndpointSpecific {
            b_endpoint_address: data[2],
            bm_attributes: data[3],
            b_lock_delay_units: units,
            w_lock_delay: delay,
        })
    }
}

impl DescriptorParser for AudioStreamingParser {
    type Output = AudioStreamingDescriptor;

    fn parse(&self, data: &[u8]) -> Result<Self::Output, DescriptorError> {
        if data.len() < 4 {
            return Err(DescriptorError::Invalid("descriptor too short".to_string()));
        }
        let data = descriptor_bytes(data, 4)?;
        // CS_ENDPOINT descriptors are on the endpoint, not interface
        if data[1] == USB_DT_CS_ENDPOINT {
            return self
                .parse_endpoint_specific(data)
                .map(AudioStreamingDescriptor::EndpointSpecific);
        }
        if data[1] != USB_DT_CS_INTERFACE {
            return Err(DescriptorError::Invalid("not CS interface".to_string()));
        }
        match (data[2], data.get(3).copied().unwrap_or(0)) {
            #[allow(deprecated)]
            (UAC2_AS_GENERAL, _) => self.parse_as_general(data),
            (UAC2_FORMAT_TYPE, UAC2_FORMAT_TYPE_I) => self
                .parse_format_type_i(data)
                .map(AudioStreamingDescriptor::FormatTypeI),
            (UAC2_FORMAT_TYPE, UAC2_FORMAT_TYPE_II) => self
                .parse_format_type_ii(data)
                .map(AudioStreamingDescriptor::FormatTypeII),
            (UAC2_FORMAT_TYPE, UAC2_FORMAT_TYPE_III) => self
                .parse_format_type_iii(data)
                .map(AudioStreamingDescriptor::FormatTypeIII),
            _ => Err(DescriptorError::Invalid(format!(
                "unknown AS descriptor subtype {} {}",
                data[2],
                data.get(3).unwrap_or(&0)
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const AS: AudioStreamingParser = AudioStreamingParser;

    // DESC-11: the UAC 1.0 Type I layout (include/uapi/linux/usb/audio.h:
    // 511-536): bNrChannels 4, bSubframeSize 5, bBitResolution 6,
    // bSamFreqType 7, 3-byte rates from 8.
    #[test]
    fn format_type_i_decodes_the_uac1_layout() {
        let discrete = [14, 0x24, 2, 1, 2, 3, 24, 2, 0x44, 0xac, 0, 0x80, 0xbb, 0];
        let f = AS.parse_format_type_i(&discrete).unwrap();
        assert_eq!((f.b_subslot_size, f.b_bit_resolution), (3, 24));
        assert_eq!(f.b_sam_freq_type, 2);
        assert_eq!(f.sample_rates, vec![44_100, 48_000]);
        let continuous = [14, 0x24, 2, 1, 2, 2, 16, 0, 0x40, 0x1f, 0, 0x80, 0xbb, 0];
        let f = AS.parse_format_type_i(&continuous).unwrap();
        assert_eq!((f.b_subslot_size, f.b_bit_resolution), (2, 16));
        assert_eq!(f.b_sam_freq_type, 0);
        assert_eq!(f.sample_rates, vec![8_000, 48_000]);
        // A table shorter than bSamFreqType says is refused (format.c:211).
        assert!(AS
            .parse_format_type_i(&[11, 0x24, 2, 1, 2, 2, 16, 2, 0x80, 0xbb, 0])
            .is_err());
    }

    // DESC-11: the UAC 2.0 Type I layout (include/linux/usb/audio-v2.h:56-63):
    // 6 bytes, bSubslotSize 4, bBitResolution 5, no rates (they come from the
    // clock). A vendor extension (Focusrite's 10 bytes) is the same layout.
    #[test]
    fn format_type_i_decodes_the_uac2_layout() {
        for d in [
            &[6u8, 0x24, 2, 1, 4, 24][..],
            &[10, 0x24, 2, 1, 3, 24, 0x00, 0x77, 0x01, 0x00][..],
        ] {
            let f = AS.parse_format_type_i(d).unwrap();
            assert_eq!((f.b_subslot_size, f.b_bit_resolution), (d[4], 24));
            assert_eq!(f.b_sam_freq_type, 0);
            assert!(f.sample_rates.is_empty());
        }
    }

    // DESC-11: Type II, UAC 1.0 (audio.h:563-571, 9 + 3n bytes) and UAC 2.0
    // (Frmts20 Table 2-3, 8 bytes: wMaxBitRate, wSlotsPerFrame).
    #[test]
    fn format_type_ii_decodes_both_layouts() {
        let uac1 = [12, 0x24, 2, 2, 0x80, 0x01, 0x00, 0x06, 1, 0x80, 0xbb, 0];
        let f = AS.parse_format_type_ii(&uac1).unwrap();
        assert_eq!((f.w_max_bit_rate, f.w_samples_per_frame), (384, 1536));
        assert_eq!(f.b_sam_freq_type, 1);
        assert_eq!(f.sample_rates, vec![48_000]);
        let uac2 = [8, 0x24, 2, 2, 0x80, 0x01, 0x00, 0x06];
        let f = AS.parse_format_type_ii(&uac2).unwrap();
        assert_eq!((f.w_max_bit_rate, f.w_samples_per_frame), (384, 1536));
        assert_eq!(f.b_sam_freq_type, 0);
        assert!(f.sample_rates.is_empty());
    }

    // DESC-11: Type III, UAC 1.0 (the Type I layout) and UAC 2.0 (6 bytes).
    #[test]
    fn format_type_iii_decodes_both_layouts() {
        let uac1 = [11, 0x24, 2, 3, 2, 2, 16, 1, 0x80, 0xbb, 0];
        let f = AS.parse_format_type_iii(&uac1).unwrap();
        assert_eq!((f.b_subslot_size, f.b_bit_resolution), (2, 16));
        let uac2 = [6, 0x24, 2, 3, 2, 16];
        let f = AS.parse_format_type_iii(&uac2).unwrap();
        assert_eq!((f.b_subslot_size, f.b_bit_resolution), (2, 16));
    }

    // DESC-11: CS isochronous endpoint, UAC 1.0 (audio.h:608-615, 7 bytes:
    // bmAttributes 3, bLockDelayUnits 4, wLockDelay 5) and UAC 2.0
    // (audio-v2.h:201-209, 8 bytes: bmAttributes 3, bmControls 4,
    // bLockDelayUnits 5, wLockDelay 6).
    #[test]
    fn endpoint_specific_decodes_both_layouts() {
        let uac1 = [7, 0x25, 1, 0x81, 2, 0x34, 0x12];
        let e = AS.parse_endpoint_specific(&uac1).unwrap();
        assert_eq!(e.bm_attributes, 0x81);
        assert!(e.max_packets_only());
        assert_eq!((e.b_lock_delay_units, e.w_lock_delay), (2, 0x1234));
        let uac2 = [8, 0x25, 1, 0x80, 0x03, 1, 0x34, 0x12];
        let e = AS.parse_endpoint_specific(&uac2).unwrap();
        assert_eq!(e.bm_attributes, 0x80);
        assert_eq!((e.b_lock_delay_units, e.w_lock_delay), (1, 0x1234));
    }

    // DESC-11: AS_GENERAL, UAC 1.0 (audio.h:491-498, 7 bytes) and UAC 2.0
    // (audio-v2.h:184-195, 16 bytes).
    #[test]
    fn as_general_decodes_both_layouts() {
        let uac1 = [7, 0x24, 1, 3, 1, 0x01, 0x00];
        let g = parse_uac1_as_general(&uac1).unwrap();
        assert_eq!((g.b_terminal_link, g.b_delay, g.w_format_tag), (3, 1, 1));
        let uac2 = [
            16, 0x24, 1, 3, 0x05, 1, 0x05, 0, 0, 0x80, 2, 0x03, 0, 0, 0, 7,
        ];
        let g = parse_uac2_as_general(&uac2).unwrap();
        assert_eq!(g.b_terminal_link, 3);
        assert_eq!(g.bm_controls, 0x05);
        assert_eq!(g.b_format_type, 1);
        assert_eq!(g.bm_formats, 0x8000_0005);
        assert_eq!(g.b_nr_channels, 2);
        assert_eq!(g.bm_channel_config, 3);
        assert_eq!(g.i_channel_names, 7);
        assert!(parse_uac2_as_general(&uac2[..15]).is_err());
        assert!(parse_uac1_as_general(&uac1[..6]).is_err());
        // The legacy entry points no longer read a UAC 1.0 header as UAC 2.0.
        #[allow(deprecated)]
        {
            let mut padded = uac1.to_vec();
            padded.extend([0, 0]);
            padded[0] = 9;
            match AS.parse_as_general(&padded).unwrap() {
                AudioStreamingDescriptor::GeneralV1(g) => assert_eq!(g.w_format_tag, 1),
                other => panic!("{other:?}"),
            }
            match AS.parse_as_general(&uac2).unwrap() {
                AudioStreamingDescriptor::GeneralV2(g) => {
                    assert_eq!(
                        (g.b_terminal_link, g.bm_controls, g.w_format_tag),
                        (3, 5, 1)
                    )
                }
                other => panic!("{other:?}"),
            }
        }
    }
}
