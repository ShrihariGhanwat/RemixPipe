//! Equalizer APO parametric-EQ import.
//!
//! AutoEq, Squiglink and most headphone databases export Equalizer APO's
//! configuration syntax (`ParametricEQ.txt`):
//!
//! ```text
//! Preamp: -6.2 dB
//! Filter 1: ON LSC Fc 105 Hz Gain 5.3 dB Q 0.70
//! Filter 2: ON PK Fc 240 Hz Gain -2.1 dB Q 1.41
//! ```
//!
//! The parser follows Equalizer APO's own rules, cited by file in
//! `references/dsp/equalizer-apo/`:
//!
//! * A line is split at its first `:`; the trimmed text before it is the
//!   command (`FilterEngine.cpp`). A line without `:` is ignored, as are
//!   `#` comments and blank lines.
//! * `Preamp: <gain> dB` adds a gain stage; several add up
//!   (`PreampFilterFactory.cpp`, one `PreampFilter` each).
//! * `Filter…: ON <type> …` builds one biquad, with the type table, the
//!   `Fc`/`Gain`/`Q`/`BW Oct`/slope fields, the defaults (Q 1/sqrt 2 for
//!   LP/HP/BP, Q 30 for NO, slope 0.9 for an unqualified shelf), the
//!   `LS`/`HS` corner-frequency rule, comma decimals and Room EQ Wizard's
//!   thousands separator taken from `BiQuadFilterFactory.cpp`.
//!
//! * A command no factory claims is ignored (`FilterEngine.cpp`), for example
//!   Room EQ Wizard's `Dated:`, `Notes:` and `Equaliser:` header lines.
//!
//! Where Equalizer APO is silent or lenient, the import is explicit:
//!
//! * Keywords and filter types are matched without regard to case.
//! * `OFF` bands are kept as disabled bands so a stored EQ can show and
//!   re-enable them; Equalizer APO skips them. An `OFF` line that would not
//!   build a filter is skipped, as Equalizer APO skips every `OFF` line.
//! * A band Equalizer APO would drop (no frequency, no gain, no Q for a
//!   peaking filter), an unknown type, or a field whose number does not parse
//!   (where Equalizer APO's `wcstod` would read 0) is an error naming the
//!   line, instead of an EQ that silently plays something other than the file.
//! * Equalizer APO commands that change the sound in ways a stereo parametric
//!   EQ cannot represent (`GraphicEQ`, `Convolution`, `Delay`, `Copy`,
//!   `Include`, conditionals and expressions, plug-ins, per-channel
//!   `Channel:` sections) are refused by name.

use crate::biquad::{Filter, FilterKind, Width};

/// The most enabled bands an imported EQ may have. PipeWire's `param_eq`
/// allows 64 (`PARAM_EQ_MAX`); 32 bands at 768 kHz stay well inside a phone's
/// budget.
pub const MAX_EQ_BANDS: usize = 32;

/// The most bands, enabled or not, a stored EQ may keep.
pub const MAX_STORED_BANDS: usize = 64;

/// Equalizer APO commands that change the sound and that a stereo parametric
/// EQ cannot represent. Any other unknown command is ignored, as Equalizer APO
/// ignores it.
const REFUSED_COMMANDS: [&str; 13] = [
    "graphiceq",
    "convolution",
    "delay",
    "copy",
    "include",
    "eval",
    "if",
    "elseif",
    "else",
    "endif",
    "stage",
    "loudnesscorrection",
    "vstplugin",
];

/// One band of an imported EQ.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EqBand {
    /// `ON` in the file. A disabled band is stored but not processed.
    pub enabled: bool,
    pub filter: Filter,
}

/// A parsed Equalizer APO parametric EQ.
#[derive(Debug, Clone, PartialEq)]
pub struct EqualizerApo {
    /// Sum of every `Preamp:` line, in dB.
    pub preamp_db: f64,
    pub bands: Vec<EqBand>,
}

/// Parses Equalizer APO configuration text. Errors name the 1-based line.
pub fn parse(text: &str) -> std::result::Result<EqualizerApo, String> {
    let mut preamp_db = 0.0;
    let mut bands = Vec::new();
    for (index, raw) in text.lines().enumerate() {
        let number = index + 1;
        let line = raw.trim_start_matches('\u{feff}').trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some(colon) = line.find(':') else {
            continue;
        };
        let command = line[..colon].trim();
        let parameters = &line[colon + 1..];
        let lowered = command.to_ascii_lowercase();
        if lowered == "preamp" {
            preamp_db += parse_preamp(parameters).map_err(|e| format!("line {number}: {e}"))?;
        } else if lowered.starts_with("filter") {
            if let Some(band) =
                parse_filter(parameters).map_err(|e| format!("line {number}: {e}"))?
            {
                bands.push(band);
                if bands.iter().filter(|band| band.enabled).count() > MAX_EQ_BANDS {
                    return Err(format!(
                        "line {number}: more than {MAX_EQ_BANDS} enabled filter bands"
                    ));
                }
                if bands.len() > MAX_STORED_BANDS {
                    return Err(format!(
                        "line {number}: more than {MAX_STORED_BANDS} filter bands"
                    ));
                }
            }
        } else if lowered == "channel" {
            let value = parameters.trim().to_ascii_lowercase();
            let names: Vec<&str> = value.split_whitespace().collect();
            let all = names == ["all"]
                || (names.contains(&"l") && names.contains(&"r") && names.len() == 2);
            if !all {
                return Err(format!(
                    "line {number}: per-channel filters (Channel: {}) are not supported; \
                     the EQ applies to both channels",
                    parameters.trim()
                ));
            }
        } else if REFUSED_COMMANDS.contains(&lowered.as_str()) {
            return Err(format!(
                "line {number}: the Equalizer APO command `{command}` is not supported; \
                 only Preamp and Filter lines can be imported"
            ));
        }
        // Anything else (Device:, REW's Dated: and Equaliser:) is not an
        // Equalizer APO filter and is ignored, as FilterEngine.cpp ignores it.
    }
    if !preamp_db.is_finite() {
        return Err("the preamp is not a finite number".to_string());
    }
    Ok(EqualizerApo { preamp_db, bands })
}

/// `PreampFilterFactory.cpp`: commas become periods, then `" %lf dB"`.
fn parse_preamp(parameters: &str) -> std::result::Result<f64, String> {
    let value = parameters.replace(',', ".");
    let (number, _) = leading_number(value.trim_start())
        .ok_or_else(|| format!("Preamp needs a gain in dB, found `{}`", parameters.trim()))?;
    if !number.is_finite() {
        return Err(format!("Preamp gain `{}` is not finite", parameters.trim()));
    }
    Ok(number)
}

/// The type table of `BiQuadFilterFactory::BiQuadFilterFactory`.
fn filter_kind(name: &str) -> Option<FilterKind> {
    Some(match name.to_ascii_uppercase().as_str() {
        "PK" | "PEQ" | "MODAL" => FilterKind::Peaking,
        "LP" | "LPQ" => FilterKind::LowPass,
        "HP" | "HPQ" => FilterKind::HighPass,
        "BP" => FilterKind::BandPass,
        "LS" | "LSC" => FilterKind::LowShelf,
        "HS" | "HSC" => FilterKind::HighShelf,
        "NO" => FilterKind::Notch,
        "AP" => FilterKind::AllPass,
        _ => return None,
    })
}

/// `BiQuadFilterFactory::createFilter`, field for field. Returns `None` for a
/// `None` filter, which Equalizer APO accepts as an empty band.
fn parse_filter(parameters: &str) -> std::result::Result<Option<EqBand>, String> {
    let enabled = parameters
        .trim_start()
        .get(..2)
        .is_some_and(|state| state.eq_ignore_ascii_case("ON"));
    match parse_band(parameters) {
        // Equalizer APO never reads an OFF line, so one that would not build
        // a filter is skipped rather than failing the import.
        Err(_) if !enabled => Ok(None),
        result => result,
    }
}

fn parse_band(parameters: &str) -> std::result::Result<Option<EqBand>, String> {
    // "Conversion to period as decimal mark, if needed"
    let parameters = parameters.replace(',', ".");
    // regexType: ^\s*ON\s+([A-Za-z]+). OFF is read the same way and kept.
    let rest = parameters.trim_start();
    let (state, rest) = split_word(rest);
    let enabled = match state.to_ascii_uppercase().as_str() {
        "ON" => true,
        "OFF" => false,
        _ => return Err(format!("expected ON or OFF, found `{state}`")),
    };
    if !rest.starts_with(char::is_whitespace) {
        return Err("expected a filter type after ON/OFF".to_string());
    }
    let rest = rest.trim_start();
    let type_end = rest
        .find(|c: char| !c.is_ascii_alphabetic())
        .unwrap_or(rest.len());
    let type_name = &rest[..type_end];
    if type_name.eq_ignore_ascii_case("none") {
        return Ok(None);
    }
    let kind =
        filter_kind(type_name).ok_or_else(|| format!("unknown filter type `{type_name}`"))?;
    // The fields are searched in the text after the type (match.suffix()).
    let suffix = &rest[type_end..];

    let freq_hz = field(suffix, &["FC"], &["HZ"], true)
        .transpose()?
        .ok_or_else(|| "no frequency (Fc … Hz)".to_string())?;
    let gain = field(suffix, &["GAIN"], &["DB"], false).transpose()?;
    let gain_db = if kind.uses_gain() {
        gain.ok_or_else(|| format!("a {} filter needs a gain (Gain … dB)", kind.code()))?
    } else {
        // "Ignoring gain for filter of type …" (band-pass keeps none either:
        // its equations do not use it).
        0.0
    };
    let q = field(suffix, &["Q"], &[], false).transpose()?;
    let octaves = if kind.is_shelf() {
        // "Ignoring bandwidth for filter of type" a shelf.
        None
    } else {
        field(suffix, &["BW", "OCT"], &[], false).transpose()?
    };
    // regexSlope: ^\s*([-+0-9.eE]+)\s*dB, right after the type.
    let slope_db = if kind.is_shelf() {
        slope(suffix).transpose()?
    } else {
        None
    };

    // Later fields win, as each regex_search overwrites bandwidthOrQOrS.
    let mut width = q.map(Width::Q);
    if let Some(bw) = octaves {
        width = Some(Width::Octaves(bw));
    }
    if let Some(db) = slope_db {
        // "Maximum S is 1 for 12 dB"
        width = Some(Width::Slope(db / 12.0));
    }
    let mut corner_frequency = false;
    let width = match width {
        Some(width) if width.value() != 0.0 => {
            if kind.is_shelf() {
                // An LS/HS (no trailing C) with a Q or slope is a corner
                // frequency.
                corner_frequency = !type_name.to_ascii_uppercase().ends_with('C');
            }
            width
        }
        _ => match kind {
            FilterKind::Peaking | FilterKind::AllPass => {
                return Err(format!("a {} filter needs a Q or BW Oct", kind.code()));
            }
            FilterKind::LowPass | FilterKind::HighPass | FilterKind::BandPass => {
                Width::Q(std::f64::consts::FRAC_1_SQRT_2)
            }
            // "found out by experimentation with RoomEQWizard"
            FilterKind::LowShelf | FilterKind::HighShelf => Width::Slope(0.9),
            FilterKind::Notch => Width::Q(30.0),
        },
    };

    let filter = Filter {
        kind,
        freq_hz,
        gain_db,
        width,
        corner_frequency,
    };
    filter.validate()?;
    Ok(Some(EqBand { enabled, filter }))
}

fn split_word(text: &str) -> (&str, &str) {
    let end = text.find(char::is_whitespace).unwrap_or(text.len());
    (&text[..end], &text[end..])
}

/// Finds `\s+K1\s+K2…\s*<number>\s*U1\s*U2…` anywhere in `text`, without
/// regard to case, and returns the number, as `regex_search` with
/// regexFreq, regexGain, regexQ or regexBW does. For `Fc`, the number may
/// contain no-break spaces and follows `getFreq`'s thousands rule. A match
/// whose number does not parse is an error (Equalizer APO's `wcstod` would
/// read 0).
fn field(
    text: &str,
    keywords: &[&str],
    units: &[&str],
    frequency: bool,
) -> Option<std::result::Result<f64, String>> {
    let upper = text.to_ascii_uppercase();
    let bytes = upper.as_bytes();
    let mut search = 0;
    while let Some(found) = upper[search..].find(keywords[0]) {
        let start = search + found;
        search = start + 1;
        // \s+ before the keyword.
        if start == 0 || !bytes[start - 1].is_ascii_whitespace() {
            continue;
        }
        let mut position = start + keywords[0].len();
        let mut matched = true;
        for keyword in &keywords[1..] {
            // \s+ between keywords.
            let after = skip_space(&upper, position);
            if after == position || !upper[after..].starts_with(keyword) {
                matched = false;
                break;
            }
            position = after + keyword.len();
        }
        if !matched {
            continue;
        }
        position = skip_space(&upper, position);
        let number_end = number_span(&text[position..], frequency) + position;
        if number_end == position {
            continue;
        }
        let mut after = number_end;
        for unit in units {
            after = skip_space(&upper, after);
            // H\s*z: allow space inside the unit.
            let mut unit_ok = true;
            for unit_char in unit.chars() {
                after = skip_space(&upper, after);
                if upper[after..].starts_with(unit_char) {
                    after += 1;
                } else {
                    unit_ok = false;
                    break;
                }
            }
            if !unit_ok {
                matched = false;
                break;
            }
        }
        if !matched {
            continue;
        }
        let captured = &text[position..number_end];
        let value = if frequency {
            frequency_value(captured)
        } else {
            leading_number(captured).map(|(value, _)| value)
        };
        return Some(
            value.ok_or_else(|| format!("`{} {captured}` is not a number", keywords.join(" "))),
        );
    }
    None
}

/// The slope form: a number and `dB` at the very start of the text after
/// the type, for example `LS 6dB Fc …`.
fn slope(text: &str) -> Option<std::result::Result<f64, String>> {
    let trimmed = text.trim_start();
    let offset = text.len() - trimmed.len();
    let end = number_span(trimmed, false);
    if end == 0 {
        return None;
    }
    let after = skip_space(text, offset + end);
    if !text[after..].to_ascii_uppercase().starts_with("DB") {
        return None;
    }
    let captured = &trimmed[..end];
    Some(
        leading_number(captured)
            .map(|(value, _)| value)
            .ok_or_else(|| format!("slope `{captured} dB` is not a number")),
    )
}

fn skip_space(text: &str, from: usize) -> usize {
    text[from..]
        .find(|c: char| !c.is_whitespace())
        .map_or(text.len(), |offset| from + offset)
}

/// Length of the `[-+0-9.eE]+` run (plus U+00A0 for a frequency) at the
/// start of `text`.
fn number_span(text: &str, frequency: bool) -> usize {
    text.char_indices()
        .find(|&(_, c)| {
            !(c.is_ascii_digit()
                || matches!(c, '-' | '+' | '.' | 'e' | 'E')
                || (frequency && c == '\u{a0}'))
        })
        .map_or(text.len(), |(index, _)| index)
}

/// `wcstod`/`%lf`: the longest prefix of `text` that is a decimal number.
fn leading_number(text: &str) -> Option<(f64, usize)> {
    (1..=text.len())
        .rev()
        .filter(|&end| text.is_char_boundary(end))
        .find_map(|end| text[..end].parse::<f64>().ok().map(|value| (value, end)))
}

/// `BiQuadFilterFactory::getFreq`: drop no-break spaces, then read the
/// number; five or more characters without an exponent whose fourth-last is
/// a period are Room EQ Wizard's thousands separator (`1.500` is 1500 Hz).
fn frequency_value(captured: &str) -> Option<f64> {
    let cleaned: String = captured.chars().filter(|&c| c != '\u{a0}').collect();
    let (mut value, _) = leading_number(&cleaned)?;
    let chars: Vec<char> = cleaned.chars().collect();
    if chars.len() >= 5 && !cleaned.contains(['e', 'E']) && chars[chars.len() - 4] == '.' {
        value *= 1000.0;
    }
    Some(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one(line: &str) -> EqBand {
        let parsed = parse(line).unwrap();
        assert_eq!(parsed.bands.len(), 1, "{line}");
        parsed.bands[0]
    }

    #[test]
    fn autoeq_file_parses() {
        let parsed = parse(
            "Preamp: -6.2 dB\n\
             Filter 1: ON LSC Fc 105 Hz Gain 5.3 dB Q 0.70\n\
             Filter 2: ON PK Fc 240 Hz Gain -2.1 dB Q 1.41\n\
             Filter 3: ON HSC Fc 8000 Hz Gain -1.5 dB Q 0.70\n",
        )
        .unwrap();
        assert_eq!(parsed.preamp_db, -6.2);
        assert_eq!(parsed.bands.len(), 3);
        assert_eq!(parsed.bands[0].filter, Filter::low_shelf(105.0, 5.3, 0.70));
        assert_eq!(parsed.bands[1].filter, Filter::peaking(240.0, -2.1, 1.41));
        assert_eq!(
            parsed.bands[2].filter,
            Filter::high_shelf(8000.0, -1.5, 0.70)
        );
    }

    #[test]
    fn comments_blank_lines_case_and_spacing_are_tolerated() {
        let parsed = parse(
            "# AutoEq\r\n\r\n  preamp:   -3,5 dB  \r\n\
             filter 1:   on   pk   fc 1000 hz   gain 2 db   q 1\r\n",
        )
        .unwrap();
        assert_eq!(parsed.preamp_db, -3.5);
        assert_eq!(parsed.bands[0].filter, Filter::peaking(1000.0, 2.0, 1.0));
    }

    #[test]
    fn preamps_add_up_like_separate_preamp_filters() {
        let parsed = parse("Preamp: -3 dB\nPreamp: -2.5 dB\n").unwrap();
        assert_eq!(parsed.preamp_db, -5.5);
    }

    #[test]
    fn off_bands_are_kept_disabled() {
        let band = one("Filter 3: OFF PK Fc 1000 Hz Gain 3 dB Q 1");
        assert!(!band.enabled);
    }

    #[test]
    fn ls_and_hs_with_a_width_are_corner_frequencies() {
        let band = one("Filter: ON LS Fc 100 Hz Gain 6 dB Q 0.7");
        assert!(band.filter.corner_frequency);
        assert!(
            !one("Filter: ON LSC Fc 100 Hz Gain 6 dB Q 0.7")
                .filter
                .corner_frequency
        );
        let slope = one("Filter: ON LS 6dB Fc 100 Hz Gain 5 dB");
        assert_eq!(slope.filter.width, Width::Slope(0.5));
        assert!(slope.filter.corner_frequency);
    }

    #[test]
    fn unqualified_shelves_use_slope_point_nine_at_the_midpoint() {
        let band = one("Filter: ON LS Fc 100 Hz Gain 6 dB");
        assert_eq!(band.filter.width, Width::Slope(0.9));
        assert!(!band.filter.corner_frequency);
    }

    #[test]
    fn pass_filter_defaults_follow_equalizer_apo() {
        let lp = one("Filter: ON LP Fc 18000 Hz");
        assert_eq!(lp.filter.width, Width::Q(std::f64::consts::FRAC_1_SQRT_2));
        assert_eq!(lp.filter.gain_db, 0.0);
        assert_eq!(one("Filter: ON NO Fc 60 Hz").filter.width, Width::Q(30.0));
        let bw = one("Filter: ON PK Fc 1000 Hz Gain 4 dB BW Oct 1.5");
        assert_eq!(bw.filter.width, Width::Octaves(1.5));
    }

    #[test]
    fn rew_thousands_separator_is_read_as_equalizer_apo_does() {
        assert_eq!(
            one("Filter: ON PK Fc 1.500 Hz Gain 2 dB Q 2")
                .filter
                .freq_hz,
            1500.0
        );
        assert_eq!(
            one("Filter: ON PK Fc 1500.5 Hz Gain 2 dB Q 2")
                .filter
                .freq_hz,
            1500.5
        );
    }

    #[test]
    fn none_filters_and_device_lines_are_ignored() {
        let parsed = parse("Device: Speakers\nFilter 1: ON None\n").unwrap();
        assert!(parsed.bands.is_empty());
    }

    #[test]
    fn unsupported_content_is_refused_with_the_line() {
        for (text, needle) in [
            ("GraphicEQ: 20 0; 20000 0", "GraphicEQ"),
            (
                "Channel: L\nFilter: ON PK Fc 1000 Hz Gain 2 dB Q 1",
                "Channel",
            ),
            ("Filter: ON XYZ Fc 1000 Hz", "XYZ"),
            ("Filter: ON PK Fc 1000 Hz Gain 2 dB", "needs a Q"),
            ("Filter: ON PK Gain 2 dB Q 1", "no frequency"),
            ("Filter: ON LSC Fc 100 Hz Q 0.7", "needs a gain"),
            ("Preamp: loud", "Preamp"),
        ] {
            let error = parse(text).unwrap_err();
            assert!(error.contains(needle), "{text}: {error}");
            assert!(error.starts_with("line "), "{error}");
        }
        assert!(parse("Channel: all\nChannel: L R\n").is_ok());
    }

    #[test]
    fn room_eq_wizard_exports_import() {
        let parsed = parse(
            "Filter Settings file\n\nRoom EQ V5.20\nDated: Jan 1, 2026 10:00:00 AM\n\n\
             Notes:\n\nEqualiser: Generic\nAverage 1\n\
             Filter  1: ON  PK       Fc   63.0 Hz  Gain  -5.0 dB  Q  4.00\n\
             Filter  2: ON  PK       Fc   1.500 Hz  Gain  2.0 dB  Q 12.0\n\
             Filter  3: OFF None\n",
        )
        .unwrap();
        assert_eq!(parsed.bands.len(), 2);
        assert_eq!(parsed.bands[0].filter, Filter::peaking(63.0, -5.0, 4.0));
        assert_eq!(parsed.bands[1].filter.freq_hz, 1500.0);
    }

    #[test]
    fn malformed_off_lines_are_skipped_and_bad_numbers_refused() {
        assert!(parse("Filter: OFF PK Fc 0 Hz Gain 0 dB Q 0")
            .unwrap()
            .bands
            .is_empty());
        assert!(parse("Filter: ON PK Fc 1000 Hz Gain --3 dB Q 1")
            .unwrap_err()
            .contains("not a number"));
        assert!(parse("Filter: ON PK Fc 1000 Hz Gain 3 dB Q 2 BW Oct -")
            .unwrap_err()
            .contains("not a number"));
    }

    #[test]
    fn band_limit_is_enforced() {
        let text: String = (1..=MAX_EQ_BANDS + 1)
            .map(|index| format!("Filter {index}: ON PK Fc 1000 Hz Gain 1 dB Q 1\n"))
            .collect();
        assert!(parse(&text).unwrap_err().contains("more than"));
        // Disabled bands do not count toward the processing limit.
        let mixed: String = (1..=MAX_EQ_BANDS + 1)
            .map(|index| {
                let state = if index % 2 == 0 { "OFF" } else { "ON" };
                format!("Filter {index}: {state} PK Fc 1000 Hz Gain 1 dB Q 1\n")
            })
            .collect();
        assert!(parse(&mixed).is_ok());
    }
}
