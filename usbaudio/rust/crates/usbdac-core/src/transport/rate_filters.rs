//! Per-alternate rate exclusions that Linux applies while it turns a UAC2
//! clock's RANGE into one alternate's rate table
//! (references/linux/sound/usb/format.c:421-480, `parse_uac2_sample_rate_range`).
//! Some interfaces report every rate of their shared clock on each alternate
//! although each alternate carries only some of them. The rules only remove
//! rates; they never add a rate or stand in for clock readback. The one rule
//! that adds a rate, Linux's fixed 48 kHz table for devices that do not answer
//! the RANGE request (`range_request_failed`), replaces a missing table and
//! never stands in for clock readback either. Like the
//! other source-backed descriptor corrections (`uac1_sampling_attribute_correction`
//! in `transport/clock.rs`) they apply only under `QuirkPolicy::SourceBacked`.

use super::*;
use crate::descriptors::DescriptorIter;

const CS_INTERFACE: u8 = 0x24;
/// UAC_AS_GENERAL and UAC_FORMAT_TYPE (include/uapi/linux/usb/audio.h:48-49).
const AS_GENERAL: u8 = 0x01;
const FORMAT_TYPE: u8 = 0x02;
/// MAX_NR_RATES (sound/usb/card.h:5).
const MAX_RATES: usize = 1024;

/// A device rule that limits which of the clock's rates one alternate carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AlternateRateRule {
    /// PreSonus Studio 1810c `194f:010c`, 1824c `194f:010d` and 1824
    /// `194f:0107` (format.c:450-461), `s1810c_valid_sample_rate`
    /// (format.c:278-305): alt 1 up to 48 kHz, alt 2 88.2/96 kHz, alt 3 from
    /// 176.4 kHz, no rate on any other alternate. Upstream notes that
    /// configuring another rate hangs the device until a hard reset.
    PresonusStudio { alternate: u8 },
    /// Every Focusrite device, vendor `0x1235` as Linux matches it
    /// (format.c:463-466), `focusrite_valid_sample_rate` (format.c:322-406, the function at 340).
    /// `max_rate` is the 10-byte Format Type extension (bytes 6..9), or None
    /// for the alt 1/2/3 = 48/96/192 kHz convention.
    Focusrite {
        max_rate: Option<u32>,
        val_alt: bool,
        alternate: u8,
    },
}

/// First class-specific interface descriptor of this subtype, as
/// `snd_usb_find_csint_desc` finds it (sound/usb/helper.c:54-64).
fn find_csint(extra: &[u8], subtype: u8) -> Option<&[u8]> {
    DescriptorIter::new(extra).find(|descriptor| {
        descriptor.len() >= 3 && descriptor[1] == CS_INTERFACE && descriptor[2] == subtype
    })
}

impl AlternateRateRule {
    /// `alt_count` counts the interface's alternates including alt 0
    /// (`iface->num_altsetting`); `extra` is this alternate's class-specific
    /// interface descriptors.
    pub(super) fn for_alternate(
        source_backed: bool,
        usb_id: Option<(u16, u16)>,
        alternate: u8,
        alt_count: usize,
        extra: &[u8],
    ) -> Option<Self> {
        let (vendor, product) = usb_id.filter(|_| source_backed)?;
        if vendor == 0x194f && matches!(product, 0x010c | 0x010d | 0x0107) {
            return Some(Self::PresonusStudio { alternate });
        }
        if vendor != 0x1235 {
            return None;
        }
        let format = find_csint(extra, FORMAT_TYPE)?;
        let general = find_csint(extra, AS_GENERAL)?;
        // UAC2_AS_VAL_ALT_SETTINGS (0x02) readable: bmControls D2
        // (uac_v2v3_control_is_readable, include/linux/usb/audio-v2.h:34-37).
        let val_alt = general.get(4).is_some_and(|controls| controls & 0x04 != 0);
        if format[0] == 10 {
            let max_rate = u32::from_le_bytes(format.get(6..10)?.try_into().ok()?);
            return Some(Self::Focusrite {
                max_rate: Some(max_rate),
                val_alt,
                alternate,
            });
        }
        // No extension: only a VAL_ALT device with more than one streaming
        // alternate uses the alt-number convention (format.c:393-406).
        (val_alt && alt_count > 2 && (1..=3).contains(&alternate)).then_some(Self::Focusrite {
            max_rate: None,
            val_alt,
            alternate,
        })
    }

    /// Whether the rule gives the alternate no rate at all: a PreSonus Studio
    /// alternate other than 1 to 3 (`s1810c_valid_sample_rate`, format.c:
    /// 278-305). Every Focusrite rule admits some rate.
    pub(super) fn admits_no_rate(self) -> bool {
        matches!(self, Self::PresonusStudio { alternate } if !(1..=3).contains(&alternate))
    }

    pub(super) fn allows(self, rate: u32) -> bool {
        match self {
            Self::PresonusStudio { alternate } => match alternate {
                1 => rate <= 48_000,
                2 => rate == 88_200 || rate == 96_000,
                3 => rate >= 176_400,
                _ => false,
            },
            Self::Focusrite {
                max_rate: None,
                alternate,
                ..
            } => match alternate {
                1 => focusrite_rate_pair(rate, 48_000),
                2 => focusrite_rate_pair(rate, 96_000),
                3 => focusrite_rate_pair(rate, 192_000),
                _ => true,
            },
            Self::Focusrite {
                max_rate: Some(max_rate),
                val_alt: true,
                ..
            } => focusrite_rate_pair(rate, max_rate),
            // Without VAL_ALT every pair up to the maximum is valid
            // (format.c:374-388, the fallthrough switch).
            Self::Focusrite {
                max_rate: Some(max_rate),
                val_alt: false,
                ..
            } => match max_rate {
                192_000 | 96_000 | 48_000 => [48_000, 96_000, 192_000]
                    .into_iter()
                    .take_while(|&pair| pair <= max_rate)
                    .any(|pair| focusrite_rate_pair(rate, pair)),
                _ => true,
            },
        }
    }
}

/// `focusrite_rate_pair` (format.c:311-320).
fn focusrite_rate_pair(rate: u32, max_rate: u32) -> bool {
    match max_rate {
        48_000 => rate == 44_100 || rate == 48_000,
        96_000 => rate == 88_200 || rate == 96_000,
        192_000 => rate == 176_400 || rate == 192_000,
        _ => true,
    }
}

/// The discrete rates of `ranges` that `allows` keeps, each as a single-rate
/// range. Linux announces a RES = 1 triplet as a continuous range and builds
/// no table, so no rule applies to it (format.c:436-446); a RES = 0 triplet
/// is its minimum only (format.c:477-479).
pub(super) fn filter_alternate_rates(
    ranges: &[SamplingFrequencySubrange],
    allows: impl Fn(u32) -> bool,
) -> Vec<SamplingFrequencySubrange> {
    if ranges.iter().any(|range| range.res == 1) {
        return ranges.to_vec();
    }
    let mut kept = Vec::new();
    for range in ranges.iter().filter(|range| range.max >= range.min) {
        let mut rate = u64::from(range.min);
        while rate <= u64::from(range.max) && kept.len() < MAX_RATES {
            let hz = rate as u32;
            if allows(hz) {
                kept.push(SamplingFrequencySubrange {
                    min: hz,
                    max: hz,
                    res: 0,
                });
            }
            if range.res == 0 {
                break;
            }
            rate += u64::from(range.res);
        }
    }
    kept
}

/// Devices that do not answer the UAC2 sampling-frequency RANGE request and
/// run only at 48 kHz: Line 6 Helix, Helix Rack, Helix LT, HX Stomp, HX Stomp
/// XL, Pod Go (both IDs) and the Helix models from firmware 2.82, and the
/// RODECaster Pro (`line6_parse_audio_format_rates_quirk`,
/// references/linux/sound/usb/format.c:485-508).
const RANGE_UNSUPPORTED_48K: [(u16, u16); 11] = [
    (0x0e41, 0x4241),
    (0x0e41, 0x4242),
    (0x0e41, 0x4244),
    (0x0e41, 0x4246),
    (0x0e41, 0x4253),
    (0x0e41, 0x4247),
    (0x0e41, 0x4248),
    (0x0e41, 0x4249),
    (0x0e41, 0x424a),
    (0x0e41, 0x424b),
    (0x19f7, 0x0011),
];

/// The rate table for a UAC2 clock whose sampling-frequency RANGE request
/// failed at the transfer. On the exact IDs above Linux substitutes a fixed
/// 48 kHz table (`set_fixed_rate(fp, 48000, ...)`), but only when the first
/// RANGE read fails (format.c:646-661, `parse_audio_format_rates_v2v3`); a
/// reply that arrives malformed keeps its error. Every other device keeps
/// the error, so no rate is published.
///
/// SourceBacked only. Unlike the alternate rules above, this adds a rate the
/// device never reported, it is unverified on hardware, and a one-rate table
/// lets the clock count as always valid as on Linux (clock.c:197-207,
/// `fmt->nr_rates == 1`). Under the default policy an exact 48 kHz request
/// still negotiates as before.
pub(super) fn range_request_failed(
    usb_id: Option<(u16, u16)>,
    source_backed: bool,
    error: String,
) -> Result<Vec<SamplingFrequencySubrange>, String> {
    // A vanished device is not one that lacks the request: keep the error, so
    // it is reported as a lost device rather than masked by the fixed table.
    if !source_backed
        || !usb_id.is_some_and(|id| RANGE_UNSUPPORTED_48K.contains(&id))
        || crate::error::is_device_gone(&error)
    {
        return Err(error);
    }
    log_info!("[USB] Sampling-frequency RANGE unavailable ({error}); using the fixed 48 kHz table");
    Ok(vec![SamplingFrequencySubrange {
        min: 48_000,
        max: 48_000,
        res: 0,
    }])
}

/// Linux's UAC1 rate-table device corrections (DESC2-5), applied where it
/// builds an alternate's table from the Type I descriptor
/// (`parse_audio_format_rates_v1`, references/linux/sound/usb/format.c:206-275).
///
/// SourceBacked only: each one replaces a rate the descriptor reports with
/// one it does not (or, for the Jabra, may not) report, and none is verified
/// on hardware, so like the fixed 48 kHz table (ruling 38) it is not a pure
/// removal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Uac1RateCorrection {
    /// "C-Media CM6501 mislabels its 96 kHz altsetting", likewise the
    /// Terratec Aureon 7.1 USB (C-Media 6206) and the Ozone Z90:
    /// `0d8c:0201`, `0d8c:0102`, `0d8c:0078`, `0ccd:00b1`, alt 5 with a
    /// 392-byte wMaxPacketSize and a one-rate table reporting 48 kHz plays
    /// 96 kHz (format.c:234-243).
    CmediaHighRate,
    /// "Creative VF0420/VF0470 Live Cams report 16 kHz instead of 8kHz":
    /// `041e:4064`, `041e:4068` (format.c:244-248).
    CreativeHalfRate,
    /// Jabra Evolve 65 `0b0e:030b`, `0b0e:030c`: "only 48kHz for playback
    /// while keeping 16kHz for capture", so a table that is not exactly one
    /// rate becomes the fixed 48 kHz table (format.c:266-272).
    JabraFixed48k,
}

impl Uac1RateCorrection {
    /// `extra` is the alternate's class-specific interface descriptors and
    /// `max_packet_bytes` its first endpoint's raw wMaxPacketSize, as Linux's
    /// `fp->maxpacksize` (`get_endpoint(alts, 0)`).
    pub(super) fn for_alternate(
        source_backed: bool,
        usb_id: Option<(u16, u16)>,
        alternate: u8,
        max_packet_bytes: Option<u16>,
        extra: &[u8],
    ) -> Option<Self> {
        let id = usb_id.filter(|_| source_backed)?;
        let format = DescriptorIter::new(extra).find(|descriptor| {
            descriptor.len() >= 8
                && descriptor[1] == CS_INTERFACE
                && descriptor[2] == FORMAT_TYPE
                && descriptor[3] == 1
        })?;
        let nr_rates = format[7];
        match id {
            (0x0d8c, 0x0201 | 0x0102 | 0x0078) | (0x0ccd, 0x00b1)
                if nr_rates == 1 && alternate == 5 && max_packet_bytes == Some(392) =>
            {
                Some(Self::CmediaHighRate)
            }
            (0x041e, 0x4064 | 0x4068) if nr_rates > 0 => Some(Self::CreativeHalfRate),
            (0x0b0e, 0x030b | 0x030c) if nr_rates != 1 => Some(Self::JabraFixed48k),
            _ => None,
        }
    }

    /// The corrected table, from the ranges the descriptor's own table gave.
    pub(super) fn correct(
        self,
        ranges: &[SamplingFrequencySubrange],
    ) -> Vec<SamplingFrequencySubrange> {
        let fixed = |rate| SamplingFrequencySubrange {
            min: rate,
            max: rate,
            res: 0,
        };
        let relabel = |from: u32, to: u32| {
            ranges
                .iter()
                .map(|range| {
                    if range.min == from && range.max == from {
                        fixed(to)
                    } else {
                        *range
                    }
                })
                .collect::<Vec<_>>()
        };
        let corrected = match self {
            Self::CmediaHighRate => relabel(48_000, 96_000),
            Self::CreativeHalfRate => relabel(16_000, 8_000),
            Self::JabraFixed48k => vec![fixed(48_000)],
        };
        if corrected != ranges {
            log_info!(
                "[USB] UAC1 rate table correction {self:?}: {} -> {}",
                format_sampling_frequency_ranges(ranges),
                format_sampling_frequency_ranges(&corrected),
            );
        }
        corrected
    }
}

/// Whether a UAC1 rate correction can apply to this device at all, for the
/// descriptor-only exclusion certificate, which reads the raw tables.
pub(super) fn uac1_rate_corrections_possible(source_backed: bool, usb_id: (u16, u16)) -> bool {
    source_backed
        && matches!(
            usb_id,
            (0x0d8c, 0x0201 | 0x0102 | 0x0078)
                | (0x0ccd, 0x00b1)
                | (0x041e, 0x4064 | 0x4068)
                | (0x0b0e, 0x030b | 0x030c)
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    const FOCUSRITE: Option<(u16, u16)> = Some((0x1235, 0x8211));

    fn table(rates: &[u32]) -> Vec<SamplingFrequencySubrange> {
        rates
            .iter()
            .map(|&rate| SamplingFrequencySubrange {
                min: rate,
                max: rate,
                res: 0,
            })
            .collect()
    }

    /// A UAC1 Type I format descriptor with `rates` (bSamFreqType 0 when empty:
    /// a continuous 8-48 kHz range).
    fn uac1_extra(rates: &[u32]) -> Vec<u8> {
        let mut format = vec![0, 0x24, 2, 1, 2, 2, 16, rates.len() as u8];
        if rates.is_empty() {
            format.extend([0x40, 0x1f, 0, 0x80, 0xbb, 0]);
        }
        for rate in rates {
            format.extend(&rate.to_le_bytes()[..3]);
        }
        format[0] = format.len() as u8;
        let mut extra = vec![7, 0x24, 1, 1, 1, 1, 0];
        extra.extend(format);
        extra
    }

    // DESC2-5: Linux's UAC1 rate-table corrections
    // (references/linux/sound/usb/format.c:234-248, 266-272), SourceBacked.
    #[test]
    fn uac1_rate_table_corrections_match_linux_exactly() {
        let correct = |id, alternate, packet, rates: &[u32]| {
            Uac1RateCorrection::for_alternate(true, Some(id), alternate, packet, &uac1_extra(rates))
                .map(|rule| rule.correct(&table(rates)))
        };
        // C-Media CM6501 / CM6206 / Ozone Z90 and 0ccd:00b1: alt 5, 392-byte
        // packets, one 48 kHz rate is 96 kHz.
        for id in [
            (0x0d8c, 0x0201),
            (0x0d8c, 0x0102),
            (0x0d8c, 0x0078),
            (0x0ccd, 0x00b1),
        ] {
            assert_eq!(
                correct(id, 5, Some(392), &[48_000]),
                Some(table(&[96_000])),
                "{id:04x?}"
            );
            assert_eq!(correct(id, 4, Some(392), &[48_000]), None);
            assert_eq!(correct(id, 5, Some(288), &[48_000]), None);
            assert_eq!(correct(id, 5, Some(392), &[44_100, 48_000]), None);
            assert_eq!(correct(id, 5, Some(392), &[44_100]), Some(table(&[44_100])));
        }
        assert_eq!(correct((0x0d8c, 0x0203), 5, Some(392), &[48_000]), None);
        // Creative VF0420 / VF0470: 16 kHz is 8 kHz.
        for id in [(0x041e, 0x4064), (0x041e, 0x4068)] {
            assert_eq!(
                correct(id, 1, None, &[16_000, 48_000]),
                Some(table(&[8_000, 48_000]))
            );
            assert_eq!(correct(id, 1, None, &[]), None);
        }
        // Jabra Evolve 65: any table that is not one rate is 48 kHz only.
        let continuous = vec![SamplingFrequencySubrange {
            min: 8_000,
            max: 48_000,
            res: 1,
        }];
        for id in [(0x0b0e, 0x030b), (0x0b0e, 0x030c)] {
            assert_eq!(
                correct(id, 1, None, &[16_000, 44_100, 48_000]),
                Some(table(&[48_000]))
            );
            assert_eq!(correct(id, 1, None, &[16_000]), None);
            assert_eq!(
                Uac1RateCorrection::for_alternate(true, Some(id), 1, None, &uac1_extra(&[]))
                    .map(|rule| rule.correct(&continuous)),
                Some(table(&[48_000]))
            );
        }
        // Default policy: nothing applies.
        assert_eq!(
            Uac1RateCorrection::for_alternate(
                false,
                Some((0x0b0e, 0x030b)),
                1,
                None,
                &uac1_extra(&[16_000, 48_000])
            ),
            None
        );
    }

    // DESC2-3: Line 6 Helix/HX/Pod Go and the RØDECaster Pro do not answer
    // the UAC2 sampling-frequency RANGE request; Linux then uses a fixed
    // 48 kHz table (line6_parse_audio_format_rates_quirk, format.c:485-508,
    // applied when the first RANGE read fails, format.c:646-661).
    #[test]
    fn a_failed_range_request_gets_the_fixed_48k_table_on_the_listed_ids_only() {
        let fixed = vec![SamplingFrequencySubrange {
            min: 48_000,
            max: 48_000,
            res: 0,
        }];
        let ids = [
            (0x0e41, 0x4241),
            (0x0e41, 0x4242),
            (0x0e41, 0x4244),
            (0x0e41, 0x4246),
            (0x0e41, 0x4253),
            (0x0e41, 0x4247),
            (0x0e41, 0x4248),
            (0x0e41, 0x4249),
            (0x0e41, 0x424a),
            (0x0e41, 0x424b),
            (0x19f7, 0x0011),
        ];
        for id in ids {
            assert_eq!(
                range_request_failed(Some(id), true, "stall".into()),
                Ok(fixed.clone()),
                "{id:04x?}"
            );
            // SourceBacked only.
            assert_eq!(
                range_request_failed(Some(id), false, "stall".into()),
                Err("stall".into())
            );
        }
        // The alternate publishes 48 kHz, which both planners enumerate.
        assert_eq!(
            super::super::clock::representative_sample_rates_from_ranges(&fixed),
            vec![48_000]
        );
        // Exact VID:PID, as Linux matches chip->usb_id.
        for other in [
            Some((0x0e41, 0x4240)),
            Some((0x0e41, 0x5241)),
            Some((0x19f7, 0x0012)),
            None,
        ] {
            assert_eq!(
                range_request_failed(other, true, "stall".into()),
                Err("stall".into())
            );
        }
    }

    // A device that vanished is not one that does not support RANGE: the
    // error stays an error (DeviceLost upstream), on the listed ids too.
    #[test]
    fn a_vanished_device_keeps_its_range_error() {
        for error in [
            "Failed to read sampling-frequency range: No such device (it may have been disconnected)",
            "Failed to read sampling-frequency range: Input/Output Error (os error 19)",
        ] {
            assert_eq!(
                range_request_failed(Some((0x0e41, 0x4241)), true, error.into()),
                Err(error.into())
            );
        }
    }

    /// UAC2 AS_GENERAL (Table 4-27) with the given bmControls.
    fn as_general(controls: u8) -> Vec<u8> {
        vec![16, 0x24, 0x01, 1, controls, 1, 1, 0, 0, 0, 2, 0, 0, 0, 0, 0]
    }

    /// UAC2 Format Type I, standard 6 bytes or Focusrite's 10 with max rate.
    fn format_type(max_rate: Option<u32>) -> Vec<u8> {
        let mut bytes = vec![6, 0x24, 0x02, 0x01, 4, 24];
        if let Some(rate) = max_rate {
            bytes[0] = 10;
            bytes.extend_from_slice(&rate.to_le_bytes());
        }
        bytes
    }

    fn extra(controls: u8, max_rate: Option<u32>) -> Vec<u8> {
        [as_general(controls), format_type(max_rate)].concat()
    }

    const ALL: [u32; 6] = [44_100, 48_000, 88_200, 96_000, 176_400, 192_000];

    fn allowed(rule: Option<AlternateRateRule>) -> Vec<u32> {
        let rule = rule.expect("rule applies");
        ALL.into_iter().filter(|&rate| rule.allows(rate)).collect()
    }

    #[test]
    fn focusrite_max_rate_without_val_alt_allows_every_pair_up_to_it() {
        let rule =
            AlternateRateRule::for_alternate(true, FOCUSRITE, 2, 4, &extra(0x00, Some(96_000)));
        assert_eq!(allowed(rule), vec![44_100, 48_000, 88_200, 96_000]);
        let rule =
            AlternateRateRule::for_alternate(true, FOCUSRITE, 3, 4, &extra(0x00, Some(192_000)));
        assert_eq!(allowed(rule), ALL.to_vec());
    }

    #[test]
    fn focusrite_max_rate_with_val_alt_allows_only_its_pair() {
        // bmControls D3..2 = 0b01: Valid Alternate Settings readable.
        let rule =
            AlternateRateRule::for_alternate(true, FOCUSRITE, 2, 4, &extra(0x04, Some(96_000)));
        assert_eq!(allowed(rule), vec![88_200, 96_000]);
        let rule =
            AlternateRateRule::for_alternate(true, FOCUSRITE, 1, 4, &extra(0x04, Some(48_000)));
        assert_eq!(allowed(rule), vec![44_100, 48_000]);
    }

    #[test]
    fn focusrite_convention_needs_val_alt_and_several_alternates() {
        // Scarlett 18i8 3rd Gen playback: no max rate, VAL_ALT, alt 1..3.
        for (alternate, pair) in [
            (1, [44_100, 48_000]),
            (2, [88_200, 96_000]),
            (3, [176_400, 192_000]),
        ] {
            let rule =
                AlternateRateRule::for_alternate(true, FOCUSRITE, alternate, 4, &extra(0x04, None));
            assert_eq!(allowed(rule), pair.to_vec());
        }
        // num_altsetting <= 2 (alt 0 and one more), no VAL_ALT, or alt 4: no rule.
        assert_eq!(
            AlternateRateRule::for_alternate(true, FOCUSRITE, 1, 2, &extra(0x04, None)),
            None
        );
        assert_eq!(
            AlternateRateRule::for_alternate(true, FOCUSRITE, 1, 4, &extra(0x00, None)),
            None
        );
        assert_eq!(
            AlternateRateRule::for_alternate(true, FOCUSRITE, 4, 5, &extra(0x04, None)),
            None
        );
        // Missing class-specific descriptors: no rule.
        assert_eq!(
            AlternateRateRule::for_alternate(true, FOCUSRITE, 1, 4, &as_general(0x04)),
            None
        );
        assert_eq!(
            AlternateRateRule::for_alternate(true, FOCUSRITE, 1, 4, &format_type(Some(48_000))),
            None
        );
    }

    #[test]
    fn focusrite_rule_is_vendor_scoped_and_source_backed() {
        let bytes = extra(0x04, Some(48_000));
        assert_eq!(
            AlternateRateRule::for_alternate(true, Some((0x1234, 0x8211)), 1, 4, &bytes),
            None
        );
        assert_eq!(
            AlternateRateRule::for_alternate(false, FOCUSRITE, 1, 4, &bytes),
            None
        );
        assert_eq!(
            AlternateRateRule::for_alternate(true, None, 1, 4, &bytes),
            None
        );
    }

    #[test]
    fn presonus_studio_rates_follow_the_alternate() {
        for product in [0x010c, 0x010d, 0x0107] {
            let id = Some((0x194f, product));
            let rule = |alternate| AlternateRateRule::for_alternate(true, id, alternate, 4, &[]);
            assert_eq!(allowed(rule(1)), vec![44_100, 48_000]);
            assert_eq!(allowed(rule(2)), vec![88_200, 96_000]);
            assert_eq!(allowed(rule(3)), vec![176_400, 192_000]);
            assert_eq!(allowed(rule(4)), Vec::<u32>::new());
            assert!(rule(1).unwrap().allows(32_000));
        }
        assert_eq!(
            AlternateRateRule::for_alternate(true, Some((0x194f, 0x010b)), 1, 4, &[]),
            None
        );
        assert_eq!(
            AlternateRateRule::for_alternate(false, Some((0x194f, 0x010c)), 1, 4, &[]),
            None
        );
    }

    #[test]
    fn filtering_expands_discrete_ranges_and_leaves_continuous_ones() {
        let range = |min, max, res| SamplingFrequencySubrange { min, max, res };
        let fixed = |rate| range(rate, rate, 0);
        let pair_48 = |rate: u32| rate == 44_100 || rate == 48_000;
        assert_eq!(
            filter_alternate_rates(&[fixed(44_100), range(48_000, 192_000, 48_000)], pair_48),
            vec![fixed(44_100), fixed(48_000)]
        );
        let continuous = [range(44_100, 192_000, 1)];
        assert_eq!(
            filter_alternate_rates(&continuous, pair_48),
            continuous.to_vec()
        );
        assert!(filter_alternate_rates(&[fixed(96_000)], pair_48).is_empty());
    }
}
