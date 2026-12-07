//! End-to-end checks against the embedded fixture catalogue.

use std::f64::consts::TAU;

use usbdac_profiles::{
    Catalog, Error, PassageProfile, PcmFormat, ProfileProcessor, SampleEncoding,
};

const HD650: &str = "oratory1990/over-ear/Sennheiser HD 650";
const SONY: &str = "oratory1990/over-ear/Sony WH-1000XM5";

fn fixture_catalog() -> Catalog<'static> {
    Catalog::from_bytes(include_bytes!("fixtures/catalog.bin")).expect("fixture catalogue")
}

fn enabled_profile(id: &str) -> PassageProfile {
    PassageProfile::from_json(&format!(
        r#"{{
            "schema": "usbdac.profiles/v1",
            "enabled": true,
            "stages": [{{"type": "headphoneCorrection", "profile": "{id}"}}]
        }}"#
    ))
    .unwrap()
}

fn signed_format(valid_bits: u8, subslot_bytes: u8) -> PcmFormat {
    PcmFormat::new(
        48_000,
        2,
        valid_bits,
        subslot_bytes,
        SampleEncoding::SignedInt,
    )
    .unwrap()
}

fn sine_i16(frames: usize, amplitude: f64) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(frames * 4);
    for frame in 0..frames {
        let value = (amplitude * (TAU * 1_000.0 * frame as f64 / 48_000.0).sin()).round() as i16;
        bytes.extend_from_slice(&value.to_le_bytes());
        bytes.extend_from_slice(&value.to_le_bytes());
    }
    bytes
}

fn rms_i16(bytes: &[u8], skip_frames: usize) -> f64 {
    let samples: Vec<f64> = bytes
        .chunks_exact(2)
        .skip(skip_frames * 2)
        .map(|sample| f64::from(i16::from_le_bytes([sample[0], sample[1]])) / 32768.0)
        .collect();
    (samples.iter().map(|sample| sample * sample).sum::<f64>() / samples.len() as f64).sqrt()
}

#[test]
fn the_embedded_release_catalogue_parses() {
    let catalog = Catalog::embedded();
    assert_eq!(catalog.profile_count(), 6_033);
    assert!(
        catalog.version().starts_with("autoeq-"),
        "{}",
        catalog.version()
    );
    assert!(catalog
        .search("hd650", 5)
        .iter()
        .any(|entry| entry.id == HD650));
}

#[test]
fn catalogue_lists_the_shipped_profiles() {
    let catalog = fixture_catalog();
    assert_eq!(catalog.profile_count(), 3);
    assert_eq!(catalog.version(), "fixture-1");
    assert_eq!(catalog.browse(0, 2).len(), 2);

    let results = catalog.search("hd650", 10);
    assert_eq!(results[0].id, HD650);
    assert_eq!(results[0].kind.code(), "over_ear");
    assert_eq!(results[0].filter_count, 10);

    let sony = catalog.search("sony xm5", 10);
    assert_eq!(sony[0].id, SONY);

    let aria = catalog.search("ARIA", 10);
    assert_eq!(aria[0].id, "oratory1990/in-ear/Moondrop Aria");
    assert_eq!(aria[0].kind.code(), "in_ear");

    assert!(catalog.correction("not/a/profile").is_none());
}

#[test]
fn stored_max_gain_matches_a_fresh_evaluation() {
    let catalog = fixture_catalog();
    let entry = catalog.correction(HD650).unwrap();
    let fresh = entry.max_gain_db_at(44_100) as f32;
    assert!(
        (fresh - entry.summary.max_gain_db).abs() < 0.05,
        "stored {} fresh {}",
        entry.summary.max_gain_db,
        fresh
    );
}

#[test]
fn correction_curve_matches_the_expected_shape() {
    let catalog = fixture_catalog();
    let entry = catalog.correction(HD650).unwrap();
    // HD 650: +6.4 dB low shelf at 105 Hz, -2.1 dB high shelf at 10 kHz.
    assert!((entry.response_db(20.0) - 6.4).abs() < 0.35);
    assert!((entry.response_db(20_000.0) + 2.1).abs() < 0.6);
    assert_eq!(entry.curve(64).len(), 64);
}

#[test]
fn processing_applies_the_declared_response_and_guard() {
    let catalog = fixture_catalog();
    let profile = enabled_profile(HD650);
    let format = signed_format(16, 2);
    let mut processor = ProfileProcessor::new(&catalog, &profile, format).unwrap();
    assert_eq!(processor.stages().len(), 1);
    assert_eq!(processor.stages()[0].kind, "headphone_correction");
    assert_eq!(processor.added_latency_frames(), 0);

    let entry = catalog.correction(HD650).unwrap();
    let expected = entry.response_db(1_000.0) + processor.effective_preamp_db();
    assert!(
        processor.effective_preamp_db() + processor.max_gain_db() <= -0.19,
        "headroom guard did not hold: preamp {} max {}",
        processor.effective_preamp_db(),
        processor.max_gain_db()
    );

    let amplitude = 0.25 * 32767.0;
    let mut bytes = sine_i16(48_000, amplitude);
    let input_rms = rms_i16(&bytes, 0);
    let processed = processor.process(&mut bytes);
    assert_eq!(processed, bytes.len());
    let output_rms = rms_i16(&bytes, 4_800);
    let measured = 20.0 * (output_rms / input_rms).log10();
    assert!(
        (measured - expected).abs() < 0.2,
        "measured {measured} dB, expected {expected} dB"
    );
    assert_eq!(processor.clipped_samples(), 0);
    assert_eq!(processor.invalid_samples(), 0);

    // Both channels receive the same input and state, so they stay identical.
    for frame in bytes.chunks_exact(4) {
        assert_eq!(&frame[..2], &frame[2..]);
    }
}

#[test]
fn guard_prevents_clipping_on_a_full_scale_sine() {
    let catalog = fixture_catalog();
    let profile = enabled_profile(HD650);
    let format = signed_format(16, 2);
    let mut processor = ProfileProcessor::new(&catalog, &profile, format).unwrap();
    let entry = catalog.correction(HD650).unwrap();
    // Put the tone at the cascade's loudest frequency and use nearly full scale.
    let mut loudest = 20.0;
    let mut loudest_gain = f64::NEG_INFINITY;
    for index in 0..=400 {
        let freq = 20.0 * 1000f64.powf(index as f64 / 400.0);
        let gain = entry.response_db(freq);
        if gain > loudest_gain {
            loudest_gain = gain;
            loudest = freq;
        }
    }
    let frames = 48_000;
    let mut bytes = Vec::with_capacity(frames * 4);
    for frame in 0..frames {
        let value =
            (0.95 * 32767.0 * (TAU * loudest * frame as f64 / 48_000.0).sin()).round() as i16;
        bytes.extend_from_slice(&value.to_le_bytes());
        bytes.extend_from_slice(&value.to_le_bytes());
    }
    processor.process(&mut bytes);
    assert_eq!(
        processor.clipped_samples(),
        0,
        "guard must leave headroom at {loudest:.0} Hz ({loudest_gain:.2} dB)"
    );
}

#[test]
fn a_disabled_profile_is_identity() {
    let catalog = fixture_catalog();
    let profile = PassageProfile::from_json(&format!(
        r#"{{
            "schema": "usbdac.profiles/v1",
            "enabled": false,
            "stages": [{{"type": "headphoneCorrection", "profile": "{HD650}"}}]
        }}"#
    ))
    .unwrap();
    let format = signed_format(16, 2);
    let mut processor = ProfileProcessor::new(&catalog, &profile, format).unwrap();
    assert!(processor.stages().is_empty());
    let mut bytes = sine_i16(1_000, 10_000.0);
    let original = bytes.clone();
    processor.process(&mut bytes);
    assert_eq!(bytes, original);
}

#[test]
fn reset_restarts_from_the_same_state() {
    let catalog = fixture_catalog();
    let profile = enabled_profile(SONY);
    let format = signed_format(16, 2);
    let mut processor = ProfileProcessor::new(&catalog, &profile, format).unwrap();
    let original = sine_i16(4_800, 20_000.0);

    let mut first = original.clone();
    processor.process(&mut first);
    processor.reset();
    let mut second = original;
    processor.process(&mut second);
    assert_eq!(first, second);
}

#[test]
fn twenty_four_bit_in_a_four_byte_slot_is_left_justified() {
    let catalog = fixture_catalog();
    let profile = enabled_profile(SONY);
    let format = signed_format(24, 4);
    let mut processor = ProfileProcessor::new(&catalog, &profile, format).unwrap();
    let frames = 4_800;
    let mut bytes = Vec::with_capacity(frames * 8);
    for frame in 0..frames {
        let value =
            ((1 << 23) as f64 * 0.2 * (TAU * 440.0 * frame as f64 / 48_000.0).sin()).round() as i32;
        let raw = (value << 8).to_le_bytes();
        bytes.extend_from_slice(&raw);
        bytes.extend_from_slice(&raw);
    }
    processor.process(&mut bytes);
    // The low byte of every 24-in-4 sample is the unused part of the slot.
    for frame in bytes.chunks_exact(8) {
        assert_eq!(frame[0], 0);
        assert_eq!(frame[4], 0);
    }
}

#[test]
fn missing_catalogue_entry_is_a_typed_error() {
    let catalog = fixture_catalog();
    let profile = enabled_profile("not/a/profile");
    let format = signed_format(16, 2);
    let error = ProfileProcessor::new(&catalog, &profile, format).unwrap_err();
    assert_eq!(error, Error::ProfileNotFound("not/a/profile".to_string()));
}

#[test]
fn layouts_that_cannot_carry_a_profile_are_refused() {
    let catalog = fixture_catalog();
    let profile = enabled_profile(HD650);
    assert!(matches!(
        PcmFormat::new(48_000, 3, 16, 2, SampleEncoding::SignedInt),
        Err(Error::UnsupportedChannelCount(3))
    ));
    let narrow = PcmFormat::new(16_000, 2, 16, 2, SampleEncoding::SignedInt).unwrap();
    assert!(matches!(
        ProfileProcessor::new(&catalog, &profile, narrow),
        Err(Error::UnsupportedFormat(_))
    ));
}

fn customized_profile(id: &str, bass: f32, treble: f32, max_gain: Option<f32>) -> PassageProfile {
    let max_gain = match max_gain {
        Some(value) => format!(r#", "maxGainDb": {value}"#),
        None => String::new(),
    };
    PassageProfile::from_json(&format!(
        r#"{{
            "schema": "usbdac.profiles/v1",
            "enabled": true,
            "stages": [{{
                "type": "headphoneCorrection",
                "profile": "{id}",
                "bassBoostDb": {bass},
                "trebleBoostDb": {treble}{max_gain}
            }}]
        }}"#
    ))
    .unwrap()
}

#[test]
fn bass_and_treble_add_the_expected_shelves() {
    let catalog = fixture_catalog();
    let format = signed_format(16, 2);
    let base = ProfileProcessor::new(&catalog, &enabled_profile(HD650), format).unwrap();
    let custom =
        ProfileProcessor::new(&catalog, &customized_profile(HD650, 6.0, 4.0, None), format)
            .unwrap();

    assert!(!base.customized());
    assert!(custom.customized());
    assert_eq!(custom.bands().len(), base.bands().len() + 2);
    assert_eq!(custom.bass_boost_db(), 6.0);
    assert_eq!(custom.treble_boost_db(), 4.0);
    assert_eq!(custom.clamped_bands(), 0);

    let bass_delta = custom.response_db(20.0) - base.response_db(20.0);
    assert!(
        (bass_delta - 6.0).abs() < 0.15,
        "bass shelf added {bass_delta} dB at 20 Hz"
    );
    let treble_delta = custom.response_db(20_000.0) - base.response_db(20_000.0);
    assert!(
        (treble_delta - 4.0).abs() < 0.4,
        "treble shelf added {treble_delta} dB at 20 kHz"
    );
    // A boost increases the required headroom, so the guard lowers the preamp.
    assert!(custom.max_gain_db() > base.max_gain_db());
    assert!(custom.effective_preamp_db() < base.effective_preamp_db());
}

#[test]
fn max_gain_clamps_positive_bands_and_keeps_the_guard() {
    let catalog = fixture_catalog();
    let format = signed_format(16, 2);
    let processor = ProfileProcessor::new(
        &catalog,
        &customized_profile(HD650, 0.0, 0.0, Some(3.0)),
        format,
    )
    .unwrap();
    assert_eq!(processor.requested_max_gain_db(), Some(3.0));
    assert!(processor.clamped_bands() > 0);
    for band in processor.bands() {
        if band.gain_db > 0.0 {
            assert!(
                band.gain_db <= 3.0 + 1e-6,
                "band {} dB exceeds the 3 dB ceiling",
                band.gain_db
            );
        }
    }
    assert!(processor.effective_preamp_db() + processor.max_gain_db() <= -0.19);
}

#[test]
fn a_zero_max_gain_leaves_only_cuts() {
    let catalog = fixture_catalog();
    let format = signed_format(16, 2);
    let processor = ProfileProcessor::new(
        &catalog,
        &customized_profile(HD650, 0.0, 0.0, Some(0.0)),
        format,
    )
    .unwrap();
    assert!(processor.bands().iter().all(|band| band.gain_db <= 0.0));
    assert!(processor.max_gain_db() <= 0.0 + 1e-6);
}

#[test]
fn the_graph_is_the_processor_response() {
    let catalog = fixture_catalog();
    let format = signed_format(16, 2);
    let processor = ProfileProcessor::new(
        &catalog,
        &customized_profile(SONY, 3.0, -2.0, Some(6.0)),
        format,
    )
    .unwrap();
    let curve = processor.curve(64);
    assert_eq!(curve.frequencies_hz.len(), 64);
    assert_eq!(curve.magnitude_db.len(), 64);
    assert_eq!(curve.output_db.len(), 64);
    assert!((curve.frequencies_hz[0] - 20.0).abs() < 0.01);
    assert!((curve.frequencies_hz[63] - 20_000.0).abs() < 1.0);
    for index in 0..64 {
        let expected = processor.response_db(f64::from(curve.frequencies_hz[index]));
        assert!(
            (f64::from(curve.magnitude_db[index]) - expected).abs() < 0.01,
            "curve point {index} disagrees with the processor"
        );
        assert!(
            (f64::from(curve.output_db[index]) - (expected + processor.effective_preamp_db()))
                .abs()
                < 0.01
        );
    }
    assert_eq!(
        curve.effective_preamp_db,
        processor.effective_preamp_db() as f32
    );
}
