use super::constants::*;
use super::helpers::{checked_slice, descriptor_bytes, read_u16_le, read_u32_le, require_len};
use super::parser_trait::DescriptorParser;
use super::types::*;
use super::validation::{
    validate_ac_interface_header, validate_feature_unit, validate_input_terminal,
    validate_output_terminal,
};
use crate::descriptors::error::DescriptorError;

pub struct AudioControlParser;

impl AudioControlParser {
    pub fn parse_ac_header(&self, data: &[u8]) -> Result<AcInterfaceHeader, DescriptorError> {
        const HEADER_LEN: usize = 9;
        let data = descriptor_bytes(data, HEADER_LEN)?;
        if data[1] != USB_DT_CS_INTERFACE || data[2] != UAC2_AC_HEADER {
            return Err(DescriptorError::Invalid("not CS_AC header".to_string()));
        }
        let h = AcInterfaceHeader {
            bcd_adc: read_u16_le(data, 3)?,
            b_category: data[5],
            w_total_length: read_u16_le(data, 6)?,
            bm_controls: data[8] as u16,
        };
        validate_ac_interface_header(&h)?;
        Ok(h)
    }

    pub fn parse_ac_header_v1(&self, data: &[u8]) -> Result<AcInterfaceHeaderV1, DescriptorError> {
        let data = descriptor_bytes(data, 8)?;
        if data[1] != USB_DT_CS_INTERFACE || data[2] != UAC_AC_HEADER {
            return Err(DescriptorError::Invalid("not UAC1 AC header".to_string()));
        }
        let bcd_adc = read_u16_le(data, 3)?;
        let w_total_length = read_u16_le(data, 5)?;
        let b_in_collection = data[7];
        let len = data[0] as usize;
        if len != 8 + b_in_collection as usize {
            return Err(DescriptorError::Invalid(
                "UAC1 AC interface collection length mismatch".to_string(),
            ));
        }
        require_len(data, len)?;
        let ba_interface_nr: Vec<u8> = data[8..len].to_vec();
        Ok(AcInterfaceHeaderV1 {
            bcd_adc,
            w_total_length,
            b_in_collection,
            ba_interface_nr,
        })
    }

    fn detect_and_parse_ac_header(
        &self,
        data: &[u8],
    ) -> Result<AudioControlDescriptor, DescriptorError> {
        let data = descriptor_bytes(data, 5)?;
        match read_u16_le(data, 3)? {
            UAC1_BCD_ADC => self
                .parse_ac_header_v1(data)
                .map(AudioControlDescriptor::HeaderV1),
            UAC2_BCD_ADC => self
                .parse_ac_header(data)
                .map(AudioControlDescriptor::HeaderV2),
            version => Err(DescriptorError::Invalid(format!(
                "unsupported AudioControl version 0x{version:04x}"
            ))),
        }
    }

    pub fn parse_input_terminal(&self, data: &[u8]) -> Result<InputTerminal, DescriptorError> {
        const LEN: usize = 17;
        let data = descriptor_bytes(data, LEN)?;
        if data[1] != USB_DT_CS_INTERFACE || data[2] != UAC2_INPUT_TERMINAL {
            return Err(DescriptorError::Invalid("not input terminal".to_string()));
        }
        let t = InputTerminal {
            b_terminal_id: data[3],
            w_terminal_type: read_u16_le(data, 4)?,
            b_assoc_terminal: data[6],
            b_c_source_id: data[7],
            b_nr_channels: data[8] as u16,
            w_channel_config: read_u32_le(data, 9)?,
            i_terminal: data[16],
        };
        validate_input_terminal(&t)?;
        Ok(t)
    }

    pub fn parse_output_terminal(&self, data: &[u8]) -> Result<OutputTerminal, DescriptorError> {
        const LEN: usize = 12;
        let data = descriptor_bytes(data, LEN)?;
        if data[1] != USB_DT_CS_INTERFACE || data[2] != UAC2_OUTPUT_TERMINAL {
            return Err(DescriptorError::Invalid("not output terminal".to_string()));
        }
        let t = OutputTerminal {
            b_terminal_id: data[3],
            w_terminal_type: read_u16_le(data, 4)?,
            b_assoc_terminal: data[6],
            b_source_id: data[7],
            i_terminal: data[11],
        };
        validate_output_terminal(&t)?;
        Ok(t)
    }

    pub fn parse_feature_unit(&self, data: &[u8]) -> Result<FeatureUnit, DescriptorError> {
        const MIN_LEN: usize = 10;
        let data = descriptor_bytes(data, MIN_LEN)?;
        if data[1] != USB_DT_CS_INTERFACE || data[2] != UAC2_FEATURE_UNIT {
            return Err(DescriptorError::Invalid("not feature unit".to_string()));
        }
        let len = data[0] as usize;
        // VOL-11 of the 2026-11-28 grounding review: ALSA requires only the
        // header, bmaControls(0) and iFeature (validate.c:201-210,
        // validate_uac2_feature_unit) and counts the control words by integer
        // division (mixer.c:2234-2238, "channels = (hdr->bLength - 6) / 4 -
        // 1"), so padding after the last whole word is ignored.
        if len < MIN_LEN {
            return Err(DescriptorError::Invalid(
                "invalid feature unit length".to_string(),
            ));
        }
        let n = (len - 6) / 4;
        require_len(data, len)?;
        let bma_controls: Vec<u32> = (0..n)
            .map(|i| read_u32_le(data, 5 + i * 4))
            .collect::<Result<_, _>>()?;
        let f = FeatureUnit {
            b_unit_id: data[3],
            b_source_id: data[4],
            // UAC2 has fixed 32-bit controls and no bControlSize byte.
            b_control_size: 4,
            bma_controls,
        };
        validate_feature_unit(&f)?;
        Ok(f)
    }

    pub fn parse_input_terminal_v1(&self, data: &[u8]) -> Result<InputTerminal, DescriptorError> {
        let data = descriptor_bytes(data, 12)?;
        if data[1] != USB_DT_CS_INTERFACE || data[2] != UAC_INPUT_TERMINAL {
            return Err(DescriptorError::Invalid(
                "not UAC1 input terminal".to_string(),
            ));
        }
        let terminal = InputTerminal {
            b_terminal_id: data[3],
            w_terminal_type: read_u16_le(data, 4)?,
            b_assoc_terminal: data[6],
            b_c_source_id: 0,
            b_nr_channels: data[7] as u16,
            w_channel_config: read_u16_le(data, 8)? as u32,
            i_terminal: data[11],
        };
        validate_input_terminal(&terminal)?;
        Ok(terminal)
    }

    pub fn parse_output_terminal_v1(&self, data: &[u8]) -> Result<OutputTerminal, DescriptorError> {
        let data = descriptor_bytes(data, 9)?;
        if data[1] != USB_DT_CS_INTERFACE || data[2] != UAC_OUTPUT_TERMINAL {
            return Err(DescriptorError::Invalid(
                "not UAC1 output terminal".to_string(),
            ));
        }
        let terminal = OutputTerminal {
            b_terminal_id: data[3],
            w_terminal_type: read_u16_le(data, 4)?,
            b_assoc_terminal: data[6],
            b_source_id: data[7],
            i_terminal: data[8],
        };
        validate_output_terminal(&terminal)?;
        Ok(terminal)
    }

    pub fn parse_feature_unit_v1(&self, data: &[u8]) -> Result<FeatureUnit, DescriptorError> {
        let data = descriptor_bytes(data, 7)?;
        if data[1] != USB_DT_CS_INTERFACE || data[2] != UAC_FEATURE_UNIT {
            return Err(DescriptorError::Invalid(
                "not UAC1 feature unit".to_string(),
            ));
        }
        let len = data[0] as usize;
        let size = data[5] as usize;
        // VOL-11: ALSA requires bControlSize, bmaControls(0) and iFeature
        // (validate.c:191-199, validate_uac1_feature_unit) and counts the
        // controls by integer division (mixer.c:2230-2232, "channels =
        // (hdr->bLength - 7) / csize - 1"): the last byte is iFeature and a
        // partial word before it is ignored.
        if !(1..=4).contains(&size) || len < 7 + size {
            return Err(DescriptorError::Invalid(
                "invalid UAC1 feature unit length".to_string(),
            ));
        }
        require_len(data, len)?;
        let bma_controls = data[6..len - 1]
            .chunks_exact(size)
            .map(|bytes| {
                let mut word = [0u8; 4];
                word[..size].copy_from_slice(bytes);
                u32::from_le_bytes(word)
            })
            .collect();
        let unit = FeatureUnit {
            b_unit_id: data[3],
            b_source_id: data[4],
            b_control_size: size as u8,
            bma_controls,
        };
        validate_feature_unit(&unit)?;
        Ok(unit)
    }

    pub fn parse_clock_source(&self, data: &[u8]) -> Result<ClockSource, DescriptorError> {
        const LEN: usize = 8;
        let data = descriptor_bytes(data, LEN)?;
        if data[1] != USB_DT_CS_INTERFACE || data[2] != UAC2_CLOCK_SOURCE {
            return Err(DescriptorError::Invalid("not clock source".to_string()));
        }
        Ok(ClockSource {
            b_clock_id: data[3],
            bm_attributes: data[4],
            bm_controls: data[5],
            b_assoc_terminal: data[6],
            i_clock_source: data[7],
        })
    }

    pub fn parse_clock_selector(&self, data: &[u8]) -> Result<ClockSelector, DescriptorError> {
        const MIN_LEN: usize = 7;
        let data = descriptor_bytes(data, MIN_LEN)?;
        if data[1] != USB_DT_CS_INTERFACE || data[2] != UAC2_CLOCK_SELECTOR {
            return Err(DescriptorError::Invalid("not clock selector".to_string()));
        }
        let len = data[0] as usize;
        require_len(data, len)?;
        let b_nr_in_pins = data[4];
        let expected_len = 7 + b_nr_in_pins as usize;
        if len < expected_len {
            return Err(DescriptorError::Invalid(
                "clock selector length mismatch".to_string(),
            ));
        }
        let ba_c_source_id: Vec<u8> = data[5..5 + b_nr_in_pins as usize].to_vec();
        let bm_controls_offset = 5 + b_nr_in_pins as usize;
        let bm_controls = data.get(bm_controls_offset).copied().unwrap_or(0);
        let i_clock_selector = data.get(bm_controls_offset + 1).copied().unwrap_or(0);
        Ok(ClockSelector {
            b_clock_id: data[3],
            b_nr_in_pins,
            ba_c_source_id,
            bm_controls,
            i_clock_selector,
        })
    }

    pub fn parse_clock_multiplier(&self, data: &[u8]) -> Result<ClockMultiplier, DescriptorError> {
        const LEN: usize = 7;
        let data = descriptor_bytes(data, LEN)?;
        if data[1] != USB_DT_CS_INTERFACE || data[2] != UAC2_CLOCK_MULTIPLIER {
            return Err(DescriptorError::Invalid("not clock multiplier".to_string()));
        }
        Ok(ClockMultiplier {
            b_clock_id: data[3],
            b_c_source_id: data[4],
            bm_controls: data[5],
            i_clock_multiplier: data[6],
        })
    }

    pub fn parse_mixer_unit(&self, data: &[u8]) -> Result<MixerUnit, DescriptorError> {
        const MIN_LEN: usize = 10;
        let data = descriptor_bytes(data, MIN_LEN)?;
        if data[1] != USB_DT_CS_INTERFACE || data[2] != UAC_MIXER_UNIT {
            return Err(DescriptorError::Invalid("not mixer unit".to_string()));
        }
        let len = data[0] as usize;
        require_len(data, len)?;
        let b_nr_in_pins = data[5];
        // For UAC1: fixed length; we'll be lenient
        let ba_source_id = checked_slice(data, 6, usize::from(b_nr_in_pins))?.to_vec();
        let channels_offset = 6 + b_nr_in_pins as usize;
        require_len(data, channels_offset + 7)?;
        let b_nr_channels = read_u16_le(data, channels_offset)?;
        let w_channel_config = read_u32_le(data, channels_offset + 2)?;
        let i_mixer_offset = channels_offset + 6;
        let i_mixer = data[i_mixer_offset];
        let bm_controls =
            checked_slice(data, i_mixer_offset + 1, len - (i_mixer_offset + 1))?.to_vec();
        Ok(MixerUnit {
            b_unit_id: data[3],
            b_nr_in_pins,
            ba_source_id,
            b_nr_channels,
            w_channel_config,
            i_mixer,
            bm_controls,
        })
    }

    pub fn parse_selector_unit(&self, data: &[u8]) -> Result<SelectorUnit, DescriptorError> {
        const MIN_LEN: usize = 6;
        let data = descriptor_bytes(data, MIN_LEN)?;
        if data[1] != USB_DT_CS_INTERFACE || data[2] != UAC_SELECTOR_UNIT {
            return Err(DescriptorError::Invalid("not selector unit".to_string()));
        }
        let len = data[0] as usize;
        require_len(data, len)?;
        let b_nr_in_pins = data[5];
        let ba_source_id = checked_slice(data, 6, usize::from(b_nr_in_pins))?.to_vec();
        let i_sel_offset = 6 + b_nr_in_pins as usize;
        require_len(data, i_sel_offset + 1)?;
        let i_selector = data[i_sel_offset];
        let bm_controls = data.get(i_sel_offset + 1).copied();
        Ok(SelectorUnit {
            b_unit_id: data[3],
            b_nr_in_pins,
            ba_source_id,
            i_selector,
            bm_controls,
        })
    }

    pub fn parse_effect_unit(&self, data: &[u8]) -> Result<EffectUnit, DescriptorError> {
        const LEN: usize = 8;
        let data = descriptor_bytes(data, LEN)?;
        if data[1] != USB_DT_CS_INTERFACE || data[2] != UAC_EFFECT_UNIT {
            return Err(DescriptorError::Invalid("not effect unit".to_string()));
        }
        Ok(EffectUnit {
            b_unit_id: data[3],
            b_source_id: data[4],
            b_effect_id: read_u16_le(data, 5)?,
            i_effect: data[7],
        })
    }

    pub fn parse_processing_unit(&self, data: &[u8]) -> Result<ProcessingUnit, DescriptorError> {
        const MIN_LEN: usize = 14;
        let data = descriptor_bytes(data, MIN_LEN)?;
        if data[1] != USB_DT_CS_INTERFACE || data[2] != UAC_PROCESSING_UNIT {
            return Err(DescriptorError::Invalid("not processing unit".to_string()));
        }
        let len = data[0] as usize;
        require_len(data, len)?;
        let b_nr_channels = read_u16_le(data, 7)?;
        let w_channel_config = read_u32_le(data, 9)?;
        let i_processing = data[13];
        let bm_controls = checked_slice(data, 14, len - 14)?.to_vec();
        Ok(ProcessingUnit {
            b_unit_id: data[3],
            b_source_id: data[4],
            w_process_type: read_u16_le(data, 5)?,
            b_nr_channels,
            w_channel_config,
            i_processing,
            bm_controls,
        })
    }

    pub fn parse_extension_unit(&self, data: &[u8]) -> Result<ExtensionUnit, DescriptorError> {
        const MIN_LEN: usize = 13;
        let data = descriptor_bytes(data, MIN_LEN)?;
        if data[1] != USB_DT_CS_INTERFACE || data[2] != UAC_EXTENSION_UNIT {
            return Err(DescriptorError::Invalid("not extension unit".to_string()));
        }
        let len = data[0] as usize;
        require_len(data, len)?;
        let b_nr_in_pins = data[7];
        let ba_source_id = checked_slice(data, 8, usize::from(b_nr_in_pins))?.to_vec();
        let ch_offset = 8 + usize::from(b_nr_in_pins);
        require_len(data, ch_offset + 7)?;
        let b_nr_channels = read_u16_le(data, ch_offset)?;
        let w_channel_config = read_u32_le(data, ch_offset + 2)?;
        let i_extension = data[ch_offset + 6];
        let bm_controls = checked_slice(data, ch_offset + 7, len - (ch_offset + 7))?.to_vec();
        Ok(ExtensionUnit {
            b_unit_id: data[3],
            w_extension_code: read_u16_le(data, 5)?,
            b_nr_in_pins,
            ba_source_id,
            b_nr_channels,
            w_channel_config,
            i_extension,
            bm_controls,
        })
    }
}

impl DescriptorParser for AudioControlParser {
    type Output = AudioControlDescriptor;

    fn parse(&self, data: &[u8]) -> Result<Self::Output, DescriptorError> {
        if data.len() < 3 {
            return Err(DescriptorError::Invalid("descriptor too short".to_string()));
        }
        let data = descriptor_bytes(data, 3)?;
        if data[1] != USB_DT_CS_INTERFACE {
            return Err(DescriptorError::Invalid("not CS interface".to_string()));
        }
        match data[2] {
            UAC_AC_HEADER => self.detect_and_parse_ac_header(data),
            UAC_INPUT_TERMINAL => self
                .parse_input_terminal(data)
                .map(AudioControlDescriptor::InputTerminal),
            UAC_OUTPUT_TERMINAL => self
                .parse_output_terminal(data)
                .map(AudioControlDescriptor::OutputTerminal),
            UAC_FEATURE_UNIT => self
                .parse_feature_unit(data)
                .map(AudioControlDescriptor::FeatureUnit),
            UAC2_CLOCK_SOURCE => self
                .parse_clock_source(data)
                .map(AudioControlDescriptor::ClockSource),
            UAC2_CLOCK_SELECTOR => self
                .parse_clock_selector(data)
                .map(AudioControlDescriptor::ClockSelector),
            UAC2_CLOCK_MULTIPLIER => self
                .parse_clock_multiplier(data)
                .map(AudioControlDescriptor::ClockMultiplier),
            UAC_MIXER_UNIT => self
                .parse_mixer_unit(data)
                .map(AudioControlDescriptor::MixerUnit),
            UAC_SELECTOR_UNIT => self
                .parse_selector_unit(data)
                .map(AudioControlDescriptor::SelectorUnit),
            UAC_EFFECT_UNIT => self
                .parse_effect_unit(data)
                .map(AudioControlDescriptor::EffectUnit),
            UAC_PROCESSING_UNIT => self
                .parse_processing_unit(data)
                .map(AudioControlDescriptor::ProcessingUnit),
            UAC_EXTENSION_UNIT => self
                .parse_extension_unit(data)
                .map(AudioControlDescriptor::ExtensionUnit),
            _ => Err(DescriptorError::Invalid(format!(
                "unknown AC descriptor subtype {}",
                data[2]
            ))),
        }
    }
}
