//! Exact-ID Feature Unit rules from the Linux mixer (`references/linux/sound/usb/
//! mixer.c` and `mixer_maps.c`, pinned snapshot): units ALSA never sends a
//! request to, a unit it keeps out of the master volume, and the two master
//! and channel configuration quirks of `parse_audio_feature_unit`.
//!
//! These are safety rules: they stop the library touching a unit whose firmware
//! locks up or misbehaves, or reporting an attenuation through a control that
//! does not attenuate. So they apply under every [`QuirkPolicy`]
//! (crate::quirk::QuirkPolicy), the default `VerifiedOnly` included, and not
//! only under `SourceBacked`. None of them has been checked on hardware here.
//! Every row is keyed on the exact VID:PID (and unit ID) ALSA names.

/// What the volume discovery may do with one Feature Unit of one device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FeatureUnitRule {
    /// ALSA's `{ id, NULL }` map entry (`check_ignored_ctl`, mixer.c:133-139,
    /// applied before any request in `__build_feature_ctl`, mixer.c:1913-1915):
    /// no control request of any kind may reach the unit. The topology walk
    /// still passes through it.
    DoNotTouch,
    /// ALSA keeps the unit but renames it so that userspace does not adopt it
    /// as the stream's master volume. The library never uses it for the
    /// start-up attenuation or the volume control, and sends it no request.
    NotMasterVolume,
}

/// One `mixer_maps.c` row: the device, the unit, the rule, and the source line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FeatureUnitRuleEntry {
    pub(crate) vendor_id: u16,
    pub(crate) product_id: u16,
    pub(crate) unit_id: u8,
    pub(crate) rule: FeatureUnitRule,
    /// The `mixer_maps.c` line of the map entry.
    pub(crate) source_line: u32,
}

const fn entry(
    vendor_id: u16,
    product_id: u16,
    unit_id: u8,
    rule: FeatureUnitRule,
    source_line: u32,
) -> FeatureUnitRuleEntry {
    FeatureUnitRuleEntry {
        vendor_id,
        product_id,
        unit_id,
        rule,
        source_line,
    }
}

use FeatureUnitRule::{DoNotTouch, NotMasterVolume};

/// `mixer_maps.c` (pinned snapshot) rows that keep a playback volume route off a
/// unit. Rename-only rows that do not bear on volume adoption, dB-map rows
/// (VOL-6) and capture-only units are not here.
pub(crate) const FEATURE_UNIT_RULES: &[FeatureUnitRuleEntry] = &[
    // mixer_maps.c:319-322 (gamecom780_map, used at 578-581): "Plantronics
    // Gamecom 780 has a broken volume control, better to disable it",
    // { 9, NULL } /* FU, speaker out */. quirks.c:801-811
    // (snd_usb_gamecon780_boot_quirk) says why: "set the initial volume and
    // don't change; other values are either too loud or silent due to
    // firmware bug (bko#65251)". A start-up cut or slider write to FU 9 could
    // be one of the loud values while the read-back still matches (VOL2-2 of
    // the second grounding pass). The boot write itself is not ported: the
    // Linux kernel already sends it at probe (card.c:952,
    // snd_usb_apply_boot_quirk) before an Android app can claim the device;
    // see docs/sdk/source-backed-quirks.md.
    entry(0x047f, 0xc010, 9, DoNotTouch, 321),
    // mixer_maps.c:325-331 (scms_usb3318_map): "some (all?) SCMS USB3318
    // devices are affected by a firmware lock up when anything attempts to
    // access FU 10 (control)". KEF X300A (658-662) and Arcam rPAC (663-667).
    entry(0x27ac, 0x1000, 10, DoNotTouch, 329),
    entry(0x25c4, 0x0003, 10, DoNotTouch, 329),
    // mixer_maps.c:364-375 (dell_alc4020_map, used at 617-620): the Dell dock's
    // ALC4020 "got screwed up when zero volume is passed; just skip it". Unit 4
    // is its extension unit, which the volume discovery never addresses; it is
    // listed so that the table matches the map.
    entry(0x0bda, 0x4014, 4, DoNotTouch, 371),
    entry(0x0bda, 0x4014, 16, DoNotTouch, 372),
    entry(0x0bda, 0x4014, 19, DoNotTouch, 373),
    // mixer_maps.c:516-540: Audient iD14 MkI (638-642), iD14 MkII (648-652) and
    // iD24 (653-657). FU 12 "sits in the monitor-mixer branch and does not apply
    // volume to all of its channels; when userspace adopts it as the master
    // playback volume, the left main output stays at 0 dB". ALSA names it
    // "Monitor Mix Playback" so that it is not the stream master.
    entry(0x2708, 0x0002, 12, NotMasterVolume, 525),
    entry(0x2708, 0x0008, 12, NotMasterVolume, 525),
    entry(0x2708, 0x000d, 12, NotMasterVolume, 538),
];

/// The rule for `unit_id` of the device `vendor_id:product_id`, if any.
pub(crate) fn feature_unit_rule(
    vendor_id: u16,
    product_id: u16,
    unit_id: u8,
) -> Option<FeatureUnitRule> {
    FEATURE_UNIT_RULES
        .iter()
        .find(|row| {
            row.vendor_id == vendor_id && row.product_id == product_id && row.unit_id == unit_id
        })
        .map(|row| row.rule)
}

/// The master and channel configuration quirks of `parse_audio_feature_unit`
/// (mixer.c:2265-2280), which apply to every Feature Unit of the device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FeatureUnitChannelRule {
    /// TI PCM2702, USB_ID(0x08bb, 0x2702): "disable non-functional volume
    /// control", `master_bits &= ~UAC_CONTROL_BIT(UAC_FU_VOLUME)`. The per-channel
    /// volumes are the ones that work (linex_map, mixer_maps.c:212-216:
    /// "FU: master volume - left / right / mute").
    ClearMasterVolumeBit,
    /// Tenx TP6911 Audio Headset, USB_ID(0x1130, 0xf211): "disable non-functional
    /// volume control", `channels = 0`. Only the master controls are built.
    NoChannelControls,
}

/// The channel rule of `vendor_id:product_id`, if any.
pub(crate) fn feature_unit_channel_rule(
    vendor_id: u16,
    product_id: u16,
) -> Option<FeatureUnitChannelRule> {
    match (vendor_id, product_id) {
        (0x08bb, 0x2702) => Some(FeatureUnitChannelRule::ClearMasterVolumeBit),
        (0x1130, 0xf211) => Some(FeatureUnitChannelRule::NoChannelControls),
        _ => None,
    }
}

impl FeatureUnitChannelRule {
    /// The unit's bmaControls as ALSA sees them after the rule. The bit ALSA
    /// clears is `UAC_CONTROL_BIT(UAC_FU_VOLUME)`, `1 << (2 - 1)`, of the master
    /// word: the volume bit of a UAC 1.0 unit (`audio_feature_info` index 1), as
    /// the PCM2702 is. On a UAC 2.0 or 3.0 unit the same bit is the write half of
    /// the master mute pair, and clearing it there, as ALSA does, leaves the
    /// master mute read-only.
    pub(crate) fn apply(self, controls: &[u32]) -> Vec<u32> {
        match self {
            Self::ClearMasterVolumeBit => {
                let mut controls = controls.to_vec();
                if let Some(master) = controls.first_mut() {
                    *master &= !(1 << 1);
                }
                controls
            }
            // Only the master word is left.
            Self::NoChannelControls => controls.iter().take(1).copied().collect(),
        }
    }
}

/// When an ALSA volume correction (VOL-6 of the 2026-11-28 grounding review)
/// applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CorrectionTier {
    /// Under every quirk policy: the correction only makes the reported dB
    /// truthful, and on this unit's range it can only lower the raw value the
    /// library writes for any level, fraction or start-up ceiling.
    Default,
    /// Only under `QuirkPolicy::SourceBacked`: the correction changes the
    /// range or steps the library writes, or makes some write louder than the
    /// uncorrected range would (the start-up step included). Not checked on
    /// hardware here.
    SourceBacked,
}

/// A playback Feature Unit's range and dB scale after one of ALSA's
/// per-device corrections.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct VolumeCorrection {
    /// The range the library sets and maps (ALSA's cval->min/max/res).
    pub(crate) ranges: Vec<RawRange>,
    /// The dB scale, where it is not raw / 256.
    pub(crate) curve: Option<VolumeCurve>,
    pub(crate) tier: CorrectionTier,
    /// The ALSA source of the row.
    pub(crate) source: &'static str,
}

use crate::volume_control::{volume_bounds, DbSegment, RawRange, VolumeCurve};

const fn segment(from: i16, to: i16, from_cdb: i32, to_cdb: i32) -> DbSegment {
    DbSegment {
        from,
        to,
        from_cdb,
        to_cdb,
    }
}

/// AudioQuest DragonFly, 0..50 variant: mixer_quirks.c:4657-4671
/// (snd_dragonfly_quirk_db_scale), "Approximation using 10 ranges based on
/// output measurement on hw v1.2".
pub(crate) const DRAGONFLY_DB_TABLE: &[DbSegment] = &[
    segment(0, 1, -5300, -4970),
    segment(2, 5, -4710, -4160),
    segment(6, 7, -3884, -3710),
    segment(8, 14, -3443, -2560),
    segment(15, 16, -2475, -2324),
    segment(17, 19, -2228, -2031),
    segment(20, 26, -1910, -1393),
    segment(27, 31, -1322, -1032),
    segment(32, 40, -968, -490),
    segment(41, 50, -441, 0),
];

/// One `usbmix_dB_map` row of mixer_maps.c: VID, PID, unit, min and max in
/// 1/100 dB, min_mute, and the source line of the map.
const DB_MAPS: &[(u16, u16, u8, i32, i32, bool, &str)] = &[
    // "Bose companion 5, the dB conversion factor is 16 instead of 256".
    (
        0x05a7,
        0x1020,
        3,
        -5006,
        -6,
        false,
        "mixer_maps.c:333-338, 669-672",
    ),
    // "Bose Revolve+ SoundLink, correction of dB maps".
    (
        0x05a7,
        0x40fa,
        2,
        -8283,
        0,
        true,
        "mixer_maps.c:340-345, 674-677",
    ),
    // Razer Barracuda X 2.4: "Firmware reports cval->min = -16800 in 1/256
    // dB units (-65.62 dB)".
    (
        0x1532,
        0x0552,
        2,
        -6562,
        0,
        false,
        "mixer_maps.c:347-355, 784-787",
    ),
    // Sennheiser PC 8: "the dB value is reported as -6 negative maximum".
    (
        0x1395,
        0x0025,
        9,
        -9500,
        0,
        false,
        "mixer_maps.c:357-362, 789-792",
    ),
    // Microsoft USB Link: "a guess work: raw playback volume values are from
    // 2 to 129".
    (
        0x045e,
        0x083c,
        9,
        -3225,
        0,
        true,
        "mixer_maps.c:387-394, 794-797",
    ),
];

/// The one range ALSA works with (cval->min/max/res) with some bounds
/// replaced: the bounds of the reported subranges and their finest step.
fn one_range(
    ranges: &[RawRange],
    min: Option<i16>,
    max: Option<i16>,
    resolution: Option<i16>,
) -> Vec<RawRange> {
    let (low, high) = volume_bounds(ranges);
    let step = ranges
        .iter()
        .map(|range| range.resolution)
        .min()
        .unwrap_or(1);
    vec![RawRange {
        min: min.unwrap_or(low),
        max: max.unwrap_or(high),
        resolution: resolution.unwrap_or(step),
    }]
}

/// The correction ALSA applies to the playback volume of Feature Unit
/// `unit_id` on `vendor_id:product_id` (manufacturer string `manufacturer`),
/// whose RANGE reads `ranges`, if any. `min_mute` is whether the device has the
/// MIXER_PLAYBACK_MIN_MUTE quirk, which the MV-SILICON rule respects.
///
/// ALSA keys the volume_control_quirks rows (mixer.c:1145-1295) on the
/// control's name too ("PCM Playback Volume", "Speaker Playback Volume",
/// "Playback Volume"); the library's route only ever holds playback Feature
/// Units on a path from the USB streaming input, which is what those names
/// denote on these single-output devices, so the rows are keyed on the exact
/// VID:PID alone. The mixer-map and DragonFly rows are keyed on the unit ID as
/// ALSA keys them.
pub(crate) fn volume_correction(
    vendor_id: u16,
    product_id: u16,
    unit_id: u8,
    manufacturer: Option<&str>,
    ranges: &[RawRange],
    min_mute: bool,
) -> Option<VolumeCorrection> {
    use CorrectionTier::SourceBacked;
    let (min, max) = volume_bounds(ranges);
    let range_row = |ranges: Vec<RawRange>, source| {
        Some(VolumeCorrection {
            ranges,
            curve: None,
            tier: SourceBacked,
            source,
        })
    };
    match (vendor_id, product_id) {
        // mixer.c:1256-1263: ESS Technology Asus USB DAC, "cval->min >>= 8;
        // cval->max = 0; cval->res = 1;".
        (0x0495, 0x3042) => {
            return range_row(
                one_range(ranges, Some(min >> 8), Some(0), Some(1)),
                "mixer.c:1256-1263",
            )
        }
        // mixer.c:1274-1280: MOONDROP Quark2, "cval->min = -14208; /* Mute under it */".
        (0x3302, 0x12db) => {
            return range_row(
                one_range(ranges, Some(-14208), None, None),
                "mixer.c:1274-1280",
            )
        }
        // mixer.c:1281-1287: Huawei CM-Q3, -11264.
        (0x12d1, 0x3a07) => {
            return range_row(
                one_range(ranges, Some(-11264), None, None),
                "mixer.c:1281-1287",
            )
        }
        // mixer.c:1288-1294: MOONDROP JU Jiu, -10880.
        (0x31b2, 0x0111) => {
            return range_row(
                one_range(ranges, Some(-10880), None, None),
                "mixer.c:1288-1294",
            )
        }
        // mixer.c:1164-1191: M-Audio Fast Track C400 (0763:2030) and C600
        // (0763:2031), every control named "Playback Volume": "cval->min =
        // 0xb5fb; /* -73 dB = 0xb6ff */ cval->max = 0xfcfe; cval->res =
        // 0x0073;" (-74.0 dB to -3.0 dB, steps of 115/256 dB). The route's
        // units are the playback Feature Units on the USB input's paths, which
        // ALSA names "... Playback Volume" (the effect rows of the same case,
        // Effect Duration/Volume/Feedback/Return/Send, are controls of other
        // units the volume never drives). VOL2-5 of the second grounding pass.
        (0x0763, 0x2030 | 0x2031) => {
            return range_row(
                one_range(
                    ranges,
                    Some(0xb5fb_u16 as i16),
                    Some(0xfcfe_u16 as i16),
                    Some(0x0073),
                ),
                "mixer.c:1164-1191",
            )
        }
        // mixer.c:1213-1219: CM102-A+/102S+, "cval->min = -256;".
        (0x0d8c, 0x0103) => {
            return range_row(
                one_range(ranges, Some(-256), None, None),
                "mixer.c:1213-1219",
            )
        }
        // mixer.c:1221-1227: MS LifeChat LX-3000 Headset, "cval->res = 192;".
        (0x045e, 0x070f) => {
            return range_row(
                one_range(ranges, None, None, Some(192)),
                "mixer.c:1221-1227",
            )
        }
        // mixer.c:1229-1244: UDA1321/N101, "if ... cval->min == -15616",
        // "cval->max = -256;".
        (0x0471, 0x0101 | 0x0104 | 0x0105) | (0x0672, 0x1041) if min == -15616 => {
            return range_row(
                one_range(ranges, None, Some(-256), None),
                "mixer.c:1229-1244",
            )
        }
        // mixer_quirks.c:4777-4780, 4674-4679: AudioQuest DragonFly FU 7,
        // "if (cval->min == 0 && cval->max == 50)": the measured table. The
        // other narrow variants ("ignoring too narrow dB range") only lose
        // ALSA's dB report, which the library cannot drop; they are left as is.
        (0x21b4, 0x0081) if unit_id == 7 && (min, max) == (0, 50) => {
            return Some(VolumeCorrection {
                ranges: ranges.to_vec(),
                curve: Some(VolumeCurve::Table(DRAGONFLY_DB_TABLE)),
                tier: SourceBacked,
                source: "mixer_quirks.c:4654-4686, 4777-4780",
            })
        }
        _ => {}
    }
    // mixer_quirks.c:4783-4785, 4689-4705: card longname "MV-SILICON" (the
    // manufacturer string, card.c:665-671) and a 0/4096/1 range: linear
    // volume, unless MIXER_PLAYBACK_MIN_MUTE is set.
    if manufacturer.is_some_and(|name| name.starts_with("MV-SILICON"))
        && ranges
            == [RawRange {
                min: 0,
                max: 4096,
                resolution: 1,
            }]
        && !min_mute
    {
        return Some(VolumeCorrection {
            ranges: ranges.to_vec(),
            curve: Some(VolumeCurve::LinearAmplitude),
            tier: SourceBacked,
            source: "mixer_quirks.c:4689-4705, 4783-4785",
        });
    }
    let &(_, _, _, min_cdb, max_cdb, map_mute, source) = DB_MAPS
        .iter()
        .find(|row| row.0 == vendor_id && row.1 == product_id && row.2 == unit_id)?;
    // mixer.c:142-151 (check_mapped_dB): dBmin and dBmax over MIN..MAX.
    let curve = VolumeCurve::MappedDb {
        min_cdb,
        max_cdb,
        min_mute: map_mute,
    };
    Some(VolumeCorrection {
        ranges: ranges.to_vec(),
        curve: Some(curve),
        tier: if !map_mute && never_quieter_than_raw(curve, ranges) {
            CorrectionTier::Default
        } else {
            SourceBacked
        },
        source,
    })
}

/// Whether `curve` gives every value of `ranges` at least the level raw / 256
/// does. The library's writes come from levels (`floor_db`), the slider's
/// span from levels, and the start-up ceiling from a level, so a curve that
/// never reads a value quieter than raw / 256 never makes a write louder than
/// the uncorrected scale would. The mapped scale is affine in the raw value,
/// so its two ends decide.
fn never_quieter_than_raw(curve: VolumeCurve, ranges: &[RawRange]) -> bool {
    let (min, max) = volume_bounds(ranges);
    [min, max]
        .iter()
        .all(|&raw| curve.db(raw, ranges) >= crate::volume::raw_to_db(raw))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rules_are_exact_to_the_device_and_the_unit() {
        assert_eq!(feature_unit_rule(0x27ac, 0x1000, 10), Some(DoNotTouch));
        assert_eq!(feature_unit_rule(0x25c4, 0x0003, 10), Some(DoNotTouch));
        assert_eq!(feature_unit_rule(0x27ac, 0x1000, 11), None);
        assert_eq!(feature_unit_rule(0x27ac, 0x1001, 10), None);
        assert_eq!(feature_unit_rule(0x0bda, 0x4014, 16), Some(DoNotTouch));
        assert_eq!(feature_unit_rule(0x0bda, 0x4014, 19), Some(DoNotTouch));
        assert_eq!(feature_unit_rule(0x0bda, 0x4015, 16), None);
        // VOL2-2: Plantronics GameCom 780, mixer_maps.c:319-322, 578-581.
        assert_eq!(feature_unit_rule(0x047f, 0xc010, 9), Some(DoNotTouch));
        assert_eq!(feature_unit_rule(0x047f, 0xc010, 10), None);
        assert_eq!(feature_unit_rule(0x047f, 0xc011, 9), None);
        for product in [0x0002, 0x0008, 0x000d] {
            assert_eq!(
                feature_unit_rule(0x2708, product, 12),
                Some(NotMasterVolume)
            );
        }
        // EVO4 only renames FU 10 to "Master Playback" (mixer_maps.c:508-514).
        assert_eq!(feature_unit_rule(0x2708, 0x0006, 12), None);
        assert_eq!(feature_unit_rule(0x2708, 0x0006, 10), None);
    }

    #[test]
    fn the_channel_rules_follow_parse_audio_feature_unit() {
        let rule = feature_unit_channel_rule(0x08bb, 0x2702).unwrap();
        assert_eq!(rule.apply(&[0b11, 0b10, 0b10]), vec![0b01, 0b10, 0b10]);
        let rule = feature_unit_channel_rule(0x1130, 0xf211).unwrap();
        assert_eq!(rule.apply(&[0b11, 0b10, 0b10]), vec![0b11]);
        assert_eq!(feature_unit_channel_rule(0x08bb, 0x2703), None);
        assert_eq!(feature_unit_channel_rule(0x1130, 0xf212), None);
    }
}
