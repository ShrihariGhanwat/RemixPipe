//! A profile change during playback must not click.
//!
//! A click is a broadband transient: a step or kink in the waveform. The
//! input here is two low tones (55 and 180 Hz, -12 dBFS together), so the
//! settled output of any EQ has almost nothing above 2 kHz and a smooth
//! waveform. Each case changes the profile mid-stream and measures, within
//! 20 ms before and 50 ms after the change:
//!
//! * the peak level above 2 kHz (4th-order Butterworth high-pass), against
//!   the settled audio before and after;
//! * the largest second difference of the waveform (its sharpest kink),
//!   against the same settled audio.
//!
//! The raised-cosine fade alone keeps these cases below the floor; the 20 ms
//! warm-up that lets the new filters start settled is checked separately, in
//! `equalizer.rs` (`a_profile_change_crossfades_between_steady_states`).
//!
//! The control is what PipeWire's `biquad_set` and Equalizer APO's rebuild
//! do on a change: switch at once to filters with cleared history. It must
//! click by the same measures, or the measures prove nothing.

use std::f64::consts::TAU;

use usbdac_profiles::{
    Catalog, ParametricEq, PassageProfile, PcmFormat, ProfileProcessor, SampleEncoding, Stage,
};

const RATE: u32 = 48_000;
const SWITCH: usize = RATE as usize / 2;
const BEFORE: usize = RATE as usize / 50;
const AFTER: usize = RATE as usize / 20;

fn format() -> PcmFormat {
    PcmFormat::new(RATE, 2, 32, 4, SampleEncoding::Float32).unwrap()
}

fn build(text: Option<&str>) -> ProfileProcessor {
    let profile = match text {
        None => PassageProfile::default(),
        Some(text) => PassageProfile {
            enabled: true,
            stages: vec![Stage::ParametricEq(
                ParametricEq::from_equalizer_apo(text, None).unwrap(),
            )],
            ..PassageProfile::default()
        },
    };
    ProfileProcessor::new(Catalog::embedded(), &profile, format()).unwrap()
}

fn input(frames: usize) -> Vec<u8> {
    (0..frames)
        .flat_map(|n| {
            let t = n as f64 / f64::from(RATE);
            let v = (0.15 * (TAU * 55.0 * t).sin() + 0.1 * (TAU * 180.0 * t + 0.3).sin()) as f32;
            [v, v]
        })
        .flat_map(f32::to_le_bytes)
        .collect()
}

fn left(bytes: &[u8]) -> Vec<f64> {
    bytes
        .chunks_exact(8)
        .map(|frame| f64::from(f32::from_le_bytes([frame[0], frame[1], frame[2], frame[3]])))
        .collect()
}

/// The signal above 2 kHz, filtered over the whole recording so the
/// measuring filter has no start-up step inside the windows.
fn high_passed(samples: &[f64]) -> Vec<f64> {
    let mut high_pass = build(Some(
        "Filter: ON HP Fc 2000 Hz Q 0.5412\nFilter: ON HP Fc 2000 Hz Q 1.3066\n",
    ));
    let mut bytes: Vec<u8> = samples
        .iter()
        .flat_map(|&v| [v as f32, v as f32])
        .flat_map(f32::to_le_bytes)
        .collect();
    high_pass.process(&mut bytes);
    // Undo the clipping guard's 0.2 dB: the level of the high-pass itself.
    let undo = 10f64.powf(-high_pass.effective_preamp_db() / 20.0);
    left(&bytes).iter().map(|v| v * undo).collect()
}

fn peak_db(samples: &[f64]) -> f64 {
    let peak = samples.iter().fold(0.0f64, |m, v| m.max(v.abs()));
    20.0 * peak.max(1e-12).log10()
}

fn sharpest_kink(samples: &[f64]) -> f64 {
    samples
        .windows(3)
        .map(|w| (w[2] - 2.0 * w[1] + w[0]).abs())
        .fold(0.0, f64::max)
}

struct Measured {
    high_db_around: f64,
    high_db_settled: f64,
    kink_ratio: f64,
}

/// Plays one second and measures around the change at 0.5 s. `change`
/// processes the second half.
fn measure(from: Option<&str>, change: impl FnOnce(&mut ProfileProcessor, &mut [u8])) -> Measured {
    let mut playing = build(from);
    let mut audio = input(RATE as usize);
    let (first, second) = audio.split_at_mut(SWITCH * 8);
    playing.process(first);
    change(&mut playing, second);
    let output = left(&audio);
    let high = high_passed(&output);
    let around = SWITCH - BEFORE..SWITCH + AFTER;
    // Settled: after the start-up transient and before the change, and once
    // the change has long settled.
    let settled_before = AFTER..SWITCH - BEFORE;
    let settled_after = SWITCH + 4 * AFTER..output.len();
    Measured {
        high_db_around: peak_db(&high[around.clone()]),
        high_db_settled: peak_db(&high[settled_before.clone()])
            .max(peak_db(&high[settled_after.clone()])),
        kink_ratio: sharpest_kink(&output[around])
            / sharpest_kink(&output[settled_before]).max(sharpest_kink(&output[settled_after])),
    }
}

const CASES: [(Option<&str>, Option<&str>); 4] = [
    // A deep bass shelf flipped from +12 dB to -12 dB.
    (
        Some("Filter: ON LSC Fc 60 Hz Gain 12 dB Q 0.7\n"),
        Some("Filter: ON LSC Fc 60 Hz Gain -12 dB Q 0.7\n"),
    ),
    // A narrow +12 dB room-EQ boost switched in on the 55 Hz tone.
    (
        Some("Filter: ON PK Fc 1000 Hz Gain 0.1 dB Q 1\n"),
        Some("Filter: ON PK Fc 55 Hz Gain 12 dB Q 8\n"),
    ),
    // A whole AutoEq-style correction replaced by another.
    (
        Some(
            "Preamp: -6 dB\nFilter 1: ON LSC Fc 105 Hz Gain 6 dB Q 0.70\n\
             Filter 2: ON PK Fc 150 Hz Gain -4 dB Q 1.4\nFilter 3: ON HSC Fc 8000 Hz Gain -3 dB Q 0.70\n",
        ),
        Some(
            "Preamp: -3 dB\nFilter 1: ON LSC Fc 105 Hz Gain -3 dB Q 0.70\n\
             Filter 2: ON PK Fc 60 Hz Gain 5 dB Q 2\nFilter 3: ON HP Fc 25 Hz Q 0.7\n",
        ),
    ),
    // An EQ switched off during playback.
    (Some("Filter: ON LSC Fc 80 Hz Gain 9 dB Q 0.7\n"), None),
];

#[test]
fn profile_changes_during_playback_do_not_click() {
    for (from, to) in CASES {
        let measured = measure(from, |playing, rest| {
            let fade = playing.default_crossfade_frames();
            playing.crossfade_to(build(to), fade).unwrap();
            playing.process(rest);
        });
        let context = format!("{from:?} -> {to:?}");
        // Nothing above 2 kHz beyond what steady playback has (at most twice
        // its settled level, 6 dB), and nothing near audible: at least 83 dB
        // below the -12 dBFS programme.
        assert!(
            measured.high_db_around <= measured.high_db_settled + 6.0,
            "{context}: {:.1} dBFS above 2 kHz around the change, {:.1} settled",
            measured.high_db_around,
            measured.high_db_settled
        );
        assert!(
            measured.high_db_around < -95.0,
            "{context}: {:.1} dBFS",
            measured.high_db_around
        );
        // No kink sharper than the music's own.
        assert!(
            measured.kink_ratio < 1.2,
            "{context}: kink ratio {:.2}",
            measured.kink_ratio
        );
    }
}

#[test]
fn an_abrupt_switch_with_cleared_history_clicks_by_the_same_measures() {
    for (from, to) in CASES {
        let measured = measure(from, |_, rest| {
            // PipeWire's biquad_set / Equalizer APO's rebuild: new filters
            // with no history, from the next sample.
            build(to).process(rest);
        });
        let context = format!("{from:?} -> {to:?}");
        assert!(
            measured.high_db_around > -45.0,
            "{context}: only {:.1} dBFS above 2 kHz",
            measured.high_db_around
        );
        assert!(
            measured.kink_ratio > 100.0,
            "{context}: kink ratio {:.2}",
            measured.kink_ratio
        );
    }
}
