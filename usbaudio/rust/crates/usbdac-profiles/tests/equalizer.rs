//! Passage Profiles against its references, end to end: the shipped AutoEq
//! catalogue, imported Equalizer APO files, precision at high rates, and
//! profile changes during playback.

use std::f64::consts::TAU;

use usbdac_profiles::{
    Catalog, ParametricEq, PassageProfile, PcmFormat, ProfileProcessor, SampleEncoding, Stage,
};

fn eq_profile(text: &str) -> PassageProfile {
    PassageProfile {
        enabled: true,
        stages: vec![Stage::ParametricEq(
            ParametricEq::from_equalizer_apo(text, Some("test".to_string())).unwrap(),
        )],
        ..PassageProfile::default()
    }
}

fn float_format(rate: u32, channels: u8) -> PcmFormat {
    PcmFormat::new(rate, channels, 32, 4, SampleEncoding::Float32).unwrap()
}

fn processor(text: &str, format: PcmFormat) -> ProfileProcessor {
    ProfileProcessor::new(Catalog::embedded(), &eq_profile(text), format).unwrap()
}

fn sine(freq: f64, rate: u32, frames: usize, amplitude: f64, start: usize) -> Vec<f32> {
    (start..start + frames)
        .map(|n| (amplitude * (TAU * freq * n as f64 / f64::from(rate)).sin()) as f32)
        .collect()
}

fn bytes(samples: &[f32]) -> Vec<u8> {
    samples.iter().flat_map(|s| s.to_le_bytes()).collect()
}

fn samples(bytes: &[u8]) -> Vec<f64> {
    bytes
        .chunks_exact(4)
        .map(|b| f64::from(f32::from_le_bytes([b[0], b[1], b[2], b[3]])))
        .collect()
}

fn run(processor: &mut ProfileProcessor, input: &[f32]) -> Vec<f64> {
    let mut data = bytes(input);
    assert_eq!(processor.process(&mut data), data.len());
    samples(&data)
}

fn rms(values: &[f64]) -> f64 {
    (values.iter().map(|v| v * v).sum::<f64>() / values.len() as f64).sqrt()
}

/// AutoEq prints `Preamp: -max_gain` from the cascade it fitted, before it
/// rounds Fc, gain and Q for the file. The same peak recomputed from the
/// shipped, rounded parameters with this crate's biquads must agree for
/// every profile, within the rounding of the file.
#[test]
fn every_shipped_preamp_matches_the_cascade_autoeq_fitted() {
    let catalog = Catalog::embedded();
    let count = catalog.profile_count();
    let mut worst = 0.0f64;
    let mut checked = 0;
    let mut offset = 0;
    while offset < count {
        let page = catalog.browse(offset, 200);
        assert!(!page.is_empty());
        offset += page.len();
        for summary in page {
            let entry = catalog.correction(summary.id).unwrap();
            let peak = entry.max_gain_db_at(44_100);
            let difference = (-f64::from(entry.summary.preamp_db) - peak).abs();
            worst = worst.max(difference);
            checked += 1;
            assert!(
                difference <= 0.2,
                "{}: preamp {} dB, recomputed peak {peak:.3} dB",
                summary.id,
                entry.summary.preamp_db
            );
        }
    }
    assert_eq!(checked, count);
    assert!(worst > 0.0 && worst <= 0.2, "worst {worst}");
}

#[test]
fn an_imported_eq_applies_its_preamp_then_its_bands() {
    let format = float_format(48_000, 1);
    let mut eq = processor(
        "Preamp: -6 dB\n\
         Filter 1: ON PK Fc 1000 Hz Gain 4 dB Q 1.41\n\
         Filter 2: OFF PK Fc 1000 Hz Gain 12 dB Q 1\n\
         Filter 3: ON HSC Fc 8000 Hz Gain -3 dB Q 0.7\n",
        format,
    );
    assert_eq!(eq.bands().len(), 2, "the OFF band is not processed");
    assert_eq!(eq.effective_preamp_db(), -6.0);
    let output = run(&mut eq, &sine(1_000.0, 48_000, 48_000, 0.25, 0));
    let measured = 20.0 * (rms(&output[4_800..]) / (0.25 / 2f64.sqrt())).log10();
    let expected = eq.effective_preamp_db() + eq.response_db(1_000.0);
    assert!(
        (measured - expected).abs() < 0.02,
        "measured {measured} dB, expected {expected} dB"
    );
    assert_eq!(eq.stages()[0].kind, "parametric_eq");
}

#[test]
fn a_boosting_import_is_kept_below_full_scale() {
    // The file asks for no attenuation; the cascade peaks near +6 dB.
    let eq = processor(
        "Filter: ON LSC Fc 100 Hz Gain 6 dB Q 0.7\n",
        float_format(48_000, 2),
    );
    assert!(eq.max_gain_db() > 5.9);
    assert!(eq.effective_preamp_db() <= -(eq.max_gain_db() + 0.2) + 1e-9);
}

/// A 20 Hz shelf at 192 kHz: w0 is 6.5e-4 rad. A 32-bit float cascade (as
/// PipeWire runs) measures about 0.012 dB below the design at 10 Hz; the f64
/// cascade must match it to 0.002 dB.
#[test]
fn a_twenty_hertz_shelf_at_192_khz_keeps_its_designed_gain() {
    let rate = 192_000;
    let mut eq = processor(
        "Filter: ON LSC Fc 20 Hz Gain 6 dB Q 0.7\n",
        float_format(rate, 1),
    );
    let input = sine(10.0, rate, rate as usize * 4, 0.1, 0);
    let output = run(&mut eq, &input);
    assert!(output.iter().all(|v| v.is_finite()));
    let steady = &output[rate as usize * 2..];
    let measured = 20.0 * (rms(steady) / (0.1 / 2f64.sqrt())).log10();
    let expected = eq.effective_preamp_db() + eq.response_db(10.0);
    assert!(
        (measured - expected).abs() < 0.002,
        "measured {measured} dB, expected {expected} dB"
    );
}

/// Coefficients follow the active rate: the same file gives the same
/// response at 44.1 and 96 kHz far below Nyquist.
#[test]
fn coefficients_follow_the_sample_rate() {
    let text = "Filter: ON PK Fc 1000 Hz Gain 5 dB Q 2\n";
    let at_44 = processor(text, float_format(44_100, 2));
    let at_96 = processor(text, float_format(96_000, 2));
    assert!((at_44.response_db(1_000.0) - 5.0).abs() < 1e-9);
    assert!((at_96.response_db(1_000.0) - 5.0).abs() < 1e-9);
}

/// A profile change during playback: the output moves from the old
/// profile's steady output to the new one's without a step, and after the
/// fade it is exactly the new profile's output.
#[test]
fn a_profile_change_crossfades_between_steady_states() {
    let rate = 48_000;
    let format = float_format(rate, 1);
    let old = "Preamp: -3 dB\nFilter: ON PK Fc 1000 Hz Gain -6 dB Q 1\n";
    let new = "Preamp: -3 dB\nFilter: ON PK Fc 1000 Hz Gain 2 dB Q 1\n";
    let input = sine(1_000.0, rate, rate as usize, 0.3, 0);
    let switch = rate as usize / 2;

    let reference_old = run(&mut processor(old, format), &input);
    let reference_new = run(&mut processor(new, format), &input);

    let mut live = processor(old, format);
    let mut output = run(&mut live, &input[..switch]);
    let fade = live.default_crossfade_frames();
    assert_eq!(fade, 960);
    live.crossfade_to(processor(new, format), fade).unwrap();
    assert!(live.is_crossfading());
    output.extend(run(&mut live, &input[switch..]));
    assert!(!live.is_crossfading());

    for n in switch..switch + fade as usize {
        // Raised cosine from 1 to 0 (`processor.rs` `fade_weight`).
        let remaining = (f64::from(fade) - (n - switch) as f64 - 0.5) / f64::from(fade);
        let weight = 0.5 - 0.5 * (std::f64::consts::PI * remaining).cos();
        let expected = reference_old[n] * weight + reference_new[n] * (1.0 - weight);
        assert!(
            (output[n] - expected).abs() < 1e-5,
            "frame {n}: {} vs {expected}",
            output[n]
        );
    }
    for n in switch + fade as usize..input.len() {
        assert!((output[n] - reference_new[n]).abs() < 1e-6, "frame {n}");
    }
    // No step at the hand-over: the first faded sample is next to the last
    // old one, as in the old profile's own output.
    let step = (output[switch] - output[switch - 1]).abs();
    let normal = (reference_old[switch] - reference_old[switch - 1]).abs();
    assert!(step <= normal * 1.05 + 1e-6, "step {step}, normal {normal}");
}

#[test]
fn a_change_during_a_crossfade_waits_for_it() {
    let format = float_format(48_000, 2);
    let mut live = processor("Filter: ON PK Fc 1000 Hz Gain -6 dB Q 1\n", format);
    let input = sine(440.0, 48_000, 2_000, 0.2, 0);
    let stereo: Vec<f32> = input.iter().flat_map(|&s| [s, s]).collect();
    run(&mut live, &stereo[..400]);
    live.crossfade_to(
        processor("Filter: ON PK Fc 1000 Hz Gain 1 dB Q 1\n", format),
        960,
    )
    .unwrap();
    run(&mut live, &stereo[400..800]);
    live.crossfade_to(
        processor("Filter: ON PK Fc 2000 Hz Gain 3 dB Q 1\n", format),
        960,
    )
    .unwrap();
    // The second profile still owns the stages until the first fade ends.
    assert!((live.response_db(1_000.0) - 1.0).abs() < 1e-9);
    assert!(live.is_crossfading());
    run(
        &mut live,
        &sine(440.0, 48_000, 48_000, 0.2, 0)
            .iter()
            .flat_map(|&s| [s, s])
            .collect::<Vec<_>>(),
    );
    assert!(!live.is_crossfading());
    assert!((live.response_db(2_000.0) - 3.0).abs() < 1e-9);
}

#[test]
fn a_crossfade_needs_the_same_format_and_a_reset_ends_it() {
    let mut live = processor(
        "Filter: ON PK Fc 1000 Hz Gain -6 dB Q 1\n",
        float_format(48_000, 2),
    );
    let other_rate = processor(
        "Filter: ON PK Fc 1000 Hz Gain 1 dB Q 1\n",
        float_format(44_100, 2),
    );
    assert!(live.crossfade_to(other_rate, 960).is_err());
    live.crossfade_to(
        processor(
            "Filter: ON PK Fc 1000 Hz Gain 1 dB Q 1\n",
            float_format(48_000, 2),
        ),
        960,
    )
    .unwrap();
    live.reset();
    assert!(!live.is_crossfading());
}

#[test]
fn a_disabled_profile_passes_bytes_through_untouched() {
    let format = float_format(48_000, 2);
    let mut off =
        ProfileProcessor::new(Catalog::embedded(), &PassageProfile::default(), format).unwrap();
    let input = bytes(&sine(1_000.0, 48_000, 960, 1.5, 0));
    let mut data = input.clone();
    off.process(&mut data);
    assert_eq!(data, input, "out-of-range floats are left as they were");
}

fn peak_after(processor: &mut ProfileProcessor, freq: f64, rate: u32) -> (f64, u64) {
    let input = sine(freq, rate, rate as usize, 0.999, 0);
    let output = run(processor, &input);
    let peak = output.iter().fold(0.0f64, |m, v| m.max(v.abs()));
    (peak, processor.clipped_samples())
}

/// Narrow room-EQ peaks between the points of a coarse grid, boosts below
/// 20 Hz and above 20 kHz, and a resonant low-pass above 20 kHz: a full-scale
/// sine at the peak frequency must not clip.
#[test]
fn the_clipping_guard_finds_narrow_and_out_of_band_peaks() {
    for (text, freq, rate) in [
        // The first two sit between two points of a 481-point grid. (Written
        // `995.188`, the frequency would read as 995,188 Hz: Room EQ Wizard's
        // thousands separator.)
        (
            "Filter: ON PK Fc 995.19 Hz Gain 12 dB Q 10\n",
            995.19,
            48_000,
        ),
        (
            "Filter: ON PK Fc 995.19 Hz Gain 12 dB Q 60\n",
            995.19,
            48_000,
        ),
        ("Filter: ON PK Fc 10 Hz Gain 20 dB Q 4\n", 10.0, 48_000),
        (
            "Filter: ON PK Fc 30000 Hz Gain 20 dB Q 4\n",
            30_000.0,
            96_000,
        ),
        (
            "Preamp: 20 dB\nFilter: ON HP Fc 20000 Hz\n",
            40_000.0,
            96_000,
        ),
    ] {
        let mut eq = processor(text, float_format(rate, 1));
        assert!(
            eq.effective_preamp_db() <= -(eq.max_gain_db() + 0.2) + 1e-9,
            "{text}: preamp {} dB, peak {} dB",
            eq.effective_preamp_db(),
            eq.max_gain_db()
        );
        let (peak, clipped) = peak_after(&mut eq, freq, rate);
        assert_eq!(clipped, 0, "{text}: peak {peak}");
        assert!(peak < 1.0, "{text}: peak {peak}");
    }
    // The resonance of a high-Q low-pass sits just below its cutoff.
    let mut lp = processor("Filter: ON LP Fc 21500 Hz Q 8\n", float_format(48_000, 1));
    let peak_freq = (1..2_400)
        .map(|step| 20_000.0 + f64::from(step))
        .max_by(|a, b| lp.response_db(*a).total_cmp(&lp.response_db(*b)))
        .unwrap();
    let (peak, clipped) = peak_after(&mut lp, peak_freq, 48_000);
    assert_eq!(clipped, 0, "low-pass peak {peak} at {peak_freq} Hz");
}

#[test]
fn a_band_without_a_finite_design_is_refused_at_the_rate() {
    let profile = eq_profile("Filter: ON PK Fc 23990 Hz Gain 3 dB BW Oct 2\n");
    let error =
        ProfileProcessor::new(Catalog::embedded(), &profile, float_format(48_000, 2)).unwrap_err();
    assert!(error.to_string().contains("no finite design"), "{error}");
    // The same band is fine where it is far from Nyquist.
    assert!(ProfileProcessor::new(Catalog::embedded(), &profile, float_format(192_000, 2)).is_ok());
}

#[test]
fn a_hand_over_to_a_disabled_profile_still_silences_invalid_floats() {
    let format = float_format(48_000, 1);
    let mut live = processor("Filter: ON PK Fc 1000 Hz Gain -6 dB Q 1\n", format);
    let off =
        ProfileProcessor::new(Catalog::embedded(), &PassageProfile::default(), format).unwrap();
    live.crossfade_to(off, 0).unwrap();
    let mut data = bytes(&[0.25, f32::NAN, f32::INFINITY, -0.5]);
    live.process(&mut data);
    assert_eq!(samples(&data), [0.25, 0.0, 0.0, -0.5]);
    assert_eq!(live.invalid_samples(), 2);
}
