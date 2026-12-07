//! Checks the filter design and the Equalizer APO import against vectors
//! produced by running the reference implementations
//! (`scripts/reference/generate_reference_vectors.py`):
//!
//! * Equalizer APO's own filter factory and `BiQuad` (parser and
//!   coefficients, below Nyquist),
//! * PipeWire's `biquad_set` (every type, and the limits at and above
//!   Nyquist),
//! * AutoEq's `Peaking`, `LowShelf` and `HighShelf` (the catalogue's
//!   equations).

use serde_json::Value;

use crate::biquad::{Coefficients, Filter, FilterKind, Width};
use crate::eqapo;

const VECTORS: &str = include_str!("../tests/fixtures/reference_vectors.json");

fn vectors() -> Value {
    serde_json::from_str(VECTORS).expect("reference vectors")
}

fn numbers(value: &Value) -> Vec<f64> {
    value
        .as_array()
        .expect("array")
        .iter()
        .map(|v| v.as_f64().expect("number"))
        .collect()
}

fn ours(c: &Coefficients) -> [f64; 5] {
    [c.b0, c.b1, c.b2, c.a1, c.a2]
}

fn reference(case: &Value) -> [f64; 5] {
    let b = numbers(&case["b"]);
    let a = numbers(&case["a"]);
    [b[0], b[1], b[2], a[0], a[1]]
}

fn assert_close(context: &str, ours: [f64; 5], reference: [f64; 5], tolerance: f64) {
    for (index, (x, y)) in ours.iter().zip(reference).enumerate() {
        assert!(
            (x - y).abs() <= tolerance,
            "{context}: coefficient {index} is {x}, reference {y}"
        );
    }
}

/// BiQuad::Type in Equalizer APO's enum order.
fn eqapo_kind(index: u64) -> FilterKind {
    [
        FilterKind::LowPass,
        FilterKind::HighPass,
        FilterKind::BandPass,
        FilterKind::Notch,
        FilterKind::AllPass,
        FilterKind::Peaking,
        FilterKind::LowShelf,
        FilterKind::HighShelf,
    ][index as usize]
}

/// enum biquad_type in PipeWire's order (BQ_NONE is 0).
fn pipewire_kind(index: u64) -> FilterKind {
    [
        FilterKind::LowPass,
        FilterKind::HighPass,
        FilterKind::BandPass,
        FilterKind::LowShelf,
        FilterKind::HighShelf,
        FilterKind::Peaking,
        FilterKind::Notch,
        FilterKind::AllPass,
    ][index as usize - 1]
}

#[test]
fn import_and_coefficients_match_equalizer_apo() {
    let vectors = vectors();
    let mut compared = 0;
    for case in vectors["eqapo"].as_array().unwrap() {
        let line = case["line"].as_str().unwrap();
        let rate = case["rate"].as_f64().unwrap();
        let context = format!("{line} at {rate} Hz");
        let parsed = eqapo::parse(line).unwrap_or_else(|e| panic!("{context}: {e}"));
        match case["kind"].as_str().unwrap() {
            "preamp" => {
                // PreampFilter stores 10^(dB/20) as a float.
                let gain = case["gain"].as_f64().unwrap();
                let linear = 10f64.powf(parsed.preamp_db / 20.0);
                assert!(
                    (linear - gain).abs() <= 1e-6 * gain,
                    "{context}: {linear} vs {gain}"
                );
            }
            "none" => {
                assert!(
                    parsed.bands.iter().all(|band| !band.enabled),
                    "{context}: Equalizer APO builds no filter, the import built {:?}",
                    parsed.bands
                );
            }
            "biquad" => {
                assert_eq!(parsed.bands.len(), 1, "{context}");
                let band = parsed.bands[0];
                assert!(band.enabled, "{context}");
                let filter = band.filter;
                assert_eq!(
                    filter.kind,
                    eqapo_kind(case["type"].as_u64().unwrap()),
                    "{context}"
                );
                assert_eq!(filter.freq_hz, case["freq"].as_f64().unwrap(), "{context}");
                if filter.kind.uses_gain() {
                    assert_eq!(filter.gain_db, case["gain"].as_f64().unwrap(), "{context}");
                }
                assert_eq!(
                    filter.width.value(),
                    case["width"].as_f64().unwrap(),
                    "{context}"
                );
                assert_eq!(
                    matches!(filter.width, Width::Slope(_) | Width::Octaves(_)),
                    case["isBandwidthOrS"].as_bool().unwrap(),
                    "{context}"
                );
                assert_eq!(
                    filter.corner_frequency,
                    case["isCornerFreq"].as_bool().unwrap(),
                    "{context}"
                );
                // Equalizer APO does not define a filter at or above Nyquist;
                // those follow PipeWire, checked below.
                if filter.design_freq_hz() * 2.0 < rate {
                    let coefficients = Coefficients::new(&filter, rate);
                    assert_close(&context, ours(&coefficients), reference(case), 1e-12);
                    compared += 1;
                }
            }
            other => panic!("unknown vector kind {other}"),
        }
    }
    assert!(compared > 150, "only {compared} coefficient sets compared");
}

#[test]
fn coefficients_and_nyquist_limits_match_pipewire() {
    let vectors = vectors();
    for case in vectors["pipewire"].as_array().unwrap() {
        let kind = pipewire_kind(case["type"].as_u64().unwrap());
        let freq = case["freq"].as_f64().unwrap();
        let rate = case["rate"].as_f64().unwrap();
        let filter = Filter {
            kind,
            freq_hz: freq,
            gain_db: case["gain"].as_f64().unwrap(),
            width: Width::Q(case["q"].as_f64().unwrap()),
            corner_frequency: false,
        };
        let context = format!("{kind:?} {freq} Hz at {rate} Hz");
        // PipeWire stores coefficients as float.
        assert_close(
            &context,
            ours(&Coefficients::new(&filter, rate)),
            reference(case),
            2e-6,
        );
    }
}

#[test]
fn shelves_and_peaks_match_autoeq() {
    let vectors = vectors();
    for case in vectors["autoeq"].as_array().unwrap() {
        let fc = case["fc"].as_f64().unwrap();
        let gain = case["gain"].as_f64().unwrap();
        let q = case["q"].as_f64().unwrap();
        let fs = case["fs"].as_f64().unwrap();
        let filter = match case["kind"].as_str().unwrap() {
            "Peaking" => Filter::peaking(fc, gain, q),
            "LowShelf" => Filter::low_shelf(fc, gain, q),
            "HighShelf" => Filter::high_shelf(fc, gain, q),
            other => panic!("unknown AutoEq filter {other}"),
        };
        let context = format!("AutoEq {} {fc} Hz at {fs} Hz", case["kind"]);
        assert_close(
            &context,
            ours(&Coefficients::new(&filter, fs)),
            reference(case),
            1e-12,
        );
    }
}
