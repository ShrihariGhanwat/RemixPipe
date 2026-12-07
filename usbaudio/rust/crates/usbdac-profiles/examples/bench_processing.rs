//! Rough CPU cost of one correction profile.
//!
//! `cargo run --release -p usbdac-profiles --example bench_processing`
//!
//! It is deliberately simple: one stereo 48 kHz buffer, processed repeatedly, so
//! the number is an upper bound for a phone with no other work.

use std::time::Instant;

use usbdac_profiles::{Catalog, PassageProfile, PcmFormat, ProfileProcessor, SampleEncoding};

fn main() {
    let catalog = Catalog::embedded();
    let profile = PassageProfile::from_json(
        r#"{
            "schema": "usbdac.profiles/v1",
            "enabled": true,
            "stages": [{"type": "headphoneCorrection",
                        "profile": "oratory1990/over-ear/Sennheiser HD 650"}]
        }"#,
    )
    .unwrap();
    let format = PcmFormat::new(48_000, 2, 16, 2, SampleEncoding::SignedInt).unwrap();
    let mut processor = ProfileProcessor::new(catalog, &profile, format).unwrap();
    let seconds = 10;
    let frames = 48_000 * seconds;
    let mut buffer = vec![0u8; frames * 4];
    for (index, value) in buffer.chunks_exact_mut(2).enumerate() {
        let sample = (12_000.0
            * (std::f64::consts::TAU * 1_000.0 * (index / 2) as f64 / 48_000.0).sin())
        .round() as i16;
        value.copy_from_slice(&sample.to_le_bytes());
    }

    let started = Instant::now();
    let iterations = 6;
    for _ in 0..iterations {
        processor.process(&mut buffer);
    }
    let elapsed = started.elapsed();
    let audio_seconds = seconds as f64 * iterations as f64;
    println!(
        "{} s of 48 kHz stereo in {:?} ({:.1}x realtime, {:.1} ns per frame)",
        audio_seconds,
        elapsed,
        audio_seconds / elapsed.as_secs_f64(),
        elapsed.as_nanos() as f64 / (frames * iterations) as f64
    );
    println!(
        "preamp {:.2} dB, max gain {:.2} dB, clipped {}",
        processor.effective_preamp_db(),
        processor.max_gain_db(),
        processor.clipped_samples()
    );
}
