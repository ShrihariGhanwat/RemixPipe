//! PCM processing for a profile.
//!
//! The processor sits immediately before the driver. It reads and writes the same
//! interleaved, little-endian, left-justified layout the application already
//! writes, so wrapping an output does not change its position arithmetic or
//! buffer depth. Only sample values change.
//!
//! Internal arithmetic is `f64`; the output is requantised to the wire depth with
//! round-to-nearest and saturation. There is no dither in v1: a 24-bit wire is
//! already far below the DAC's noise floor, and adding dither would be a second,
//! separate decision. Clipped samples are counted and exposed, never wrapped.

use crate::biquad::{peak_with_centres, Coefficients, Filter, SectionState};
use crate::catalog::{Catalog, CorrectionProfile};
use crate::config::{PassageProfile, Stage, BASS_BOOST_FC_HZ, BOOST_Q, TREBLE_BOOST_FC_HZ};
use crate::{Error, Result};

/// The largest attenuation the library will add for headroom, in dB.
const MAX_EXTRA_HEADROOM_DB: f32 = 24.0;

/// A steady-state guard on top of AutoEq's preamp. AutoEq's own 0.2 dB headroom
/// is often consumed by rounding the printed preamp to 0.1 dB; the processor
/// recomputes the cascade's true peak at the active rate and keeps this margin.
const SAFETY_HEADROOM_DB: f64 = 0.2;

/// How samples are encoded in the bytes the application writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SampleEncoding {
    /// Signed little-endian integer, left-justified in the subslot.
    SignedInt,
    /// Type I unsigned 8-bit PCM, silence `0x80`.
    Unsigned8,
    /// IEEE-754 binary32, little-endian.
    Float32,
}

/// The PCM layout of the frames the processor will see.
///
/// This is deliberately a small, transport-independent description: the Kotlin
/// layer maps `StreamFormat` / `WriteFormat` onto it, and the Rust crate does not
/// depend on the USB driver.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PcmFormat {
    pub sample_rate_hz: u32,
    pub channels: u8,
    /// Significant bits per sample for integer PCM; 32 for float.
    pub valid_bits: u8,
    /// Bytes per sample on the wire (1, 2, 3 or 4).
    pub subslot_bytes: u8,
    pub encoding: SampleEncoding,
}

impl PcmFormat {
    pub fn new(
        sample_rate_hz: u32,
        channels: u8,
        valid_bits: u8,
        subslot_bytes: u8,
        encoding: SampleEncoding,
    ) -> Result<Self> {
        if !(8_000..=768_000).contains(&sample_rate_hz) {
            return Err(Error::UnsupportedFormat(format!(
                "sample rate {sample_rate_hz} Hz is outside 8..768 kHz"
            )));
        }
        if channels == 0 || channels > 2 {
            return Err(Error::UnsupportedChannelCount(channels));
        }
        match encoding {
            SampleEncoding::SignedInt => {
                if !matches!(valid_bits, 8 | 16 | 24 | 32) {
                    return Err(Error::UnsupportedFormat(format!(
                        "signed PCM needs 8, 16, 24 or 32 valid bits, found {valid_bits}"
                    )));
                }
                if !(1..=4).contains(&subslot_bytes) {
                    return Err(Error::UnsupportedFormat(format!(
                        "subslot must be 1..4 bytes, found {subslot_bytes}"
                    )));
                }
                if u16::from(subslot_bytes) * 8 < u16::from(valid_bits) {
                    return Err(Error::UnsupportedFormat(format!(
                        "{valid_bits} valid bits do not fit in a {subslot_bytes}-byte subslot"
                    )));
                }
            }
            SampleEncoding::Unsigned8 => {
                if valid_bits != 8 || subslot_bytes != 1 {
                    return Err(Error::UnsupportedFormat(
                        "unsigned 8-bit PCM needs 8 valid bits in a 1-byte subslot".to_string(),
                    ));
                }
            }
            SampleEncoding::Float32 => {
                if valid_bits != 32 || subslot_bytes != 4 {
                    return Err(Error::UnsupportedFormat(
                        "float PCM needs 32 valid bits in a 4-byte subslot".to_string(),
                    ));
                }
            }
        }
        Ok(Self {
            sample_rate_hz,
            channels,
            valid_bits,
            subslot_bytes,
            encoding,
        })
    }

    /// Bytes in one interleaved frame: the unit `process` consumes.
    pub const fn frame_bytes(self) -> usize {
        self.channels as usize * self.subslot_bytes as usize
    }
}

/// One stage that the processor actually applied, for the signal-path display.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StageInfo {
    /// Stable stage name, for example `headphone_correction`.
    pub kind: &'static str,
    /// Catalogue id the stage references.
    pub profile_id: String,
    /// Headphone model, for a human-readable line.
    pub name: String,
    /// One sentence for a UI: `Headphone correction · Sennheiser HD 650`.
    pub label: String,
    /// Whether the listener added bass, treble or a max-gain ceiling.
    pub customized: bool,
}

/// The correction curve a UI draws. AutoEq's plot is generated from the same
/// biquad maths; this version also includes the listener's bass/treble boosts,
/// max-gain clamp and the effective preamp, so the graph matches what is heard.
#[derive(Debug, Clone, PartialEq)]
pub struct ProfileCurve {
    /// Log-spaced 20 Hz to 20 kHz.
    pub frequencies_hz: Vec<f32>,
    /// The correction filters alone, preamp excluded.
    pub magnitude_db: Vec<f32>,
    /// `magnitude_db + effective_preamp_db`: what the signal actually gets.
    pub output_db: Vec<f32>,
    pub effective_preamp_db: f32,
    pub max_gain_db: f32,
}

#[derive(Debug)]
struct Section {
    coefficients: Coefficients,
    states: Vec<SectionState>,
}

/// The preamp and biquad chain for one profile at one rate.
#[derive(Debug)]
struct Cascade {
    sections: Vec<Section>,
    preamp_linear: f64,
}

impl Cascade {
    fn identity() -> Self {
        Self {
            sections: Vec::new(),
            preamp_linear: 1.0,
        }
    }

    /// No preamp and no sections: the samples pass unchanged.
    fn is_identity(&self) -> bool {
        self.sections.is_empty() && self.preamp_linear == 1.0
    }

    /// The preamp first, then each section in order: Equalizer APO's
    /// `Preamp:` stage followed by its filters, and AutoEq's `Preamp` line.
    fn run(&mut self, channel: usize, sample: f64) -> f64 {
        let mut value = sample * self.preamp_linear;
        for section in &mut self.sections {
            value = section
                .coefficients
                .process(&mut section.states[channel], value);
        }
        value
    }

    fn reset(&mut self) {
        for section in &mut self.sections {
            for state in &mut section.states {
                *state = SectionState::default();
            }
        }
    }
}

/// The previous cascade while it fades out after [`ProfileProcessor::crossfade_to`].
#[derive(Debug)]
struct Fade {
    from: Cascade,
    remaining: u32,
    total: u32,
}

/// The default crossfade when a profile changes during playback: 20 ms.
pub const DEFAULT_CROSSFADE_MS: u32 = 20;

/// How much recent input a processor keeps to settle the next profile's
/// filters before a crossfade, in milliseconds.
const WARM_UP_MS: u32 = 20;

/// The most recent decoded input, per channel, so a new cascade can start a
/// crossfade in its steady state instead of from silence. Allocated when the
/// processor is built; recording and replaying it allocate nothing.
#[derive(Debug)]
struct History {
    samples: Vec<f64>,
    channels: usize,
    capacity: usize,
    next: usize,
    filled: usize,
}

impl History {
    fn new(format: PcmFormat) -> Self {
        let capacity = (format.sample_rate_hz / 1000 * WARM_UP_MS).max(1) as usize;
        let channels = format.channels as usize;
        Self {
            samples: vec![0.0; capacity * channels],
            channels,
            capacity,
            next: 0,
            filled: 0,
        }
    }

    fn record(&mut self, channel: usize, value: f64) {
        self.samples[self.next * self.channels + channel] = value;
    }

    fn advance(&mut self) {
        self.next = (self.next + 1) % self.capacity;
        self.filled = (self.filled + 1).min(self.capacity);
    }

    /// Runs `cascade` over the recorded input, oldest first, discarding the
    /// output: its filter state is then what it would be had it been playing.
    fn warm_up(&self, cascade: &mut Cascade) {
        let start = (self.next + self.capacity - self.filled) % self.capacity;
        for offset in 0..self.filled {
            let frame = (start + offset) % self.capacity;
            for channel in 0..self.channels {
                cascade.run(channel, self.samples[frame * self.channels + channel]);
            }
        }
    }

    fn clear(&mut self) {
        self.next = 0;
        self.filled = 0;
    }
}

/// What a processor reports about the profile it applies.
#[derive(Debug)]
struct Meta {
    filters: Vec<Filter>,
    effective_preamp_db: f64,
    max_gain_db: f64,
    stages: Vec<StageInfo>,
    customized: bool,
    clamped_bands: u8,
    bass_boost_db: f32,
    treble_boost_db: f32,
    requested_max_gain_db: Option<f32>,
}

/// A profile handed over while a crossfade was still running. It starts
/// when that crossfade ends; a newer hand-over replaces it.
#[derive(Debug)]
struct Queued {
    cascade: Cascade,
    meta: Meta,
    fade_frames: u32,
}

/// Applies a [`PassageProfile`] to interleaved PCM bytes.
///
/// Build it off the audio thread. `process` allocates nothing, and one processor
/// belongs to one writer thread. A disabled profile produces an identity
/// processor, so callers can wrap unconditionally and still keep the transport's
/// bit-perfect verdict when the profile is off.
#[derive(Debug)]
pub struct ProfileProcessor {
    format: PcmFormat,
    cascade: Cascade,
    meta: Meta,
    fade: Option<Fade>,
    queued: Option<Queued>,
    history: History,
    /// False only for a processor built from a disabled profile that has
    /// never been handed another one: it passes bytes through untouched.
    live: bool,
    clipped_samples: u64,
    invalid_samples: u64,
}

impl ProfileProcessor {
    /// Builds the processor for `profile` and `format`.
    ///
    /// * A disabled profile yields no stages and an identity process.
    /// * An enabled profile with no stage is refused by
    ///   [`PassageProfile::validate`].
    /// * A catalogue id that this build does not contain is
    ///   [`Error::ProfileNotFound`]; the app should offer to choose again rather
    ///   than silently apply a different headphone.
    /// * Stages run in profile order, after one preamp: the sum of the stages'
    ///   preamps, lowered if needed to keep the whole cascade below full scale.
    pub fn new(catalog: &Catalog<'_>, profile: &PassageProfile, format: PcmFormat) -> Result<Self> {
        profile.validate()?;
        let mut filters = Vec::new();
        let mut stages = Vec::new();
        let mut effective_preamp_db = 0.0;
        let mut max_gain_db = 0.0;
        let mut customized = false;
        let mut clamped_bands = 0u8;
        let mut bass_boost_db = 0.0;
        let mut treble_boost_db = 0.0;
        let mut requested_max_gain_db = None;
        let mut cascade = Cascade::identity();

        if profile.enabled {
            let mut requested = 0.0f64;
            for stage in &profile.stages {
                match stage {
                    Stage::HeadphoneCorrection(correction) => {
                        if format.sample_rate_hz < 32_000 {
                            return Err(Error::UnsupportedFormat(format!(
                                "headphone correction needs at least 32 kHz, found {} Hz",
                                format.sample_rate_hz
                            )));
                        }
                        let entry: CorrectionProfile<'_> = catalog
                            .correction(&correction.profile)
                            .ok_or_else(|| Error::ProfileNotFound(correction.profile.clone()))?;
                        let mut stage_filters = entry.filters().to_vec();
                        bass_boost_db = correction.bass_boost_db;
                        treble_boost_db = correction.treble_boost_db;
                        requested_max_gain_db = correction.max_gain_db;
                        if bass_boost_db != 0.0 {
                            stage_filters.push(Filter::low_shelf(
                                f64::from(BASS_BOOST_FC_HZ),
                                f64::from(bass_boost_db),
                                f64::from(BOOST_Q),
                            ));
                        }
                        if treble_boost_db != 0.0 {
                            stage_filters.push(Filter::high_shelf(
                                f64::from(TREBLE_BOOST_FC_HZ),
                                f64::from(treble_boost_db),
                                f64::from(BOOST_Q),
                            ));
                        }
                        if let Some(max_gain) = requested_max_gain_db {
                            for filter in &mut stage_filters {
                                if filter.gain_db > f64::from(max_gain) {
                                    filter.gain_db = f64::from(max_gain);
                                    clamped_bands = clamped_bands.saturating_add(1);
                                }
                            }
                        }
                        if stage_filters.is_empty() {
                            return Err(Error::InvalidConfig(
                                "the correction profile has no bands".to_string(),
                            ));
                        }
                        customized = bass_boost_db != 0.0
                            || treble_boost_db != 0.0
                            || requested_max_gain_db.is_some();
                        requested += f64::from(entry.summary.preamp_db)
                            + f64::from(
                                correction
                                    .extra_headroom_db
                                    .clamp(-MAX_EXTRA_HEADROOM_DB, 0.0),
                            );
                        filters.extend(stage_filters);
                        let suffix = if customized { " · customized" } else { "" };
                        stages.push(StageInfo {
                            kind: "headphone_correction",
                            profile_id: entry.summary.id.to_string(),
                            name: entry.summary.name.to_string(),
                            label: format!(
                                "Headphone correction · {}{}",
                                entry.summary.name, suffix
                            ),
                            customized,
                        });
                    }
                    Stage::ParametricEq(eq) => {
                        let bands = eq.eq_bands()?;
                        filters.extend(
                            bands
                                .iter()
                                .filter(|band| band.enabled)
                                .map(|band| band.filter),
                        );
                        requested += eq.preamp_db;
                        let name = eq.name.clone().unwrap_or_else(|| "Imported EQ".to_string());
                        let active = bands.iter().filter(|band| band.enabled).count();
                        stages.push(StageInfo {
                            kind: "parametric_eq",
                            profile_id: eq.source.clone().unwrap_or_default(),
                            label: format!("Parametric EQ · {name} · {active} bands"),
                            name,
                            customized: false,
                        });
                    }
                }
            }

            let rate = f64::from(format.sample_rate_hz);
            let designed: Vec<Coefficients> = filters
                .iter()
                .map(|filter| Coefficients::new(filter, rate))
                .collect();
            if let Some(index) = designed.iter().position(|c| !c.is_finite()) {
                let filter = filters[index];
                return Err(Error::InvalidConfig(format!(
                    "band {} ({} at {} Hz) has no finite design at {} Hz; widen it or lower it",
                    index + 1,
                    filter.kind.code(),
                    filter.freq_hz,
                    format.sample_rate_hz
                )));
            }
            // The guard covers DC to Nyquist and finds narrow peaks; see
            // `cascade_peak_db`.
            max_gain_db = peak_with_centres(&filters, &designed, rate);
            if max_gain_db.is_nan() {
                return Err(Error::InvalidConfig(
                    "the cascade's peak gain is not a number".to_string(),
                ));
            }
            if !max_gain_db.is_finite() {
                // Only a cascade that cuts everything to silence.
                max_gain_db = 0.0;
            }
            // Never raise the requested preamp, and always keep the
            // steady-state guard. A lower (quieter) requested value is kept.
            effective_preamp_db = requested.min(-(max_gain_db + SAFETY_HEADROOM_DB));

            cascade = Cascade {
                sections: designed
                    .into_iter()
                    .map(|coefficients| Section {
                        coefficients,
                        states: vec![SectionState::default(); format.channels as usize],
                    })
                    .collect(),
                preamp_linear: 10f64.powf(effective_preamp_db / 20.0),
            };
        }

        Ok(Self {
            format,
            cascade,
            meta: Meta {
                filters,
                effective_preamp_db,
                max_gain_db,
                stages,
                customized,
                clamped_bands,
                bass_boost_db,
                treble_boost_db,
                requested_max_gain_db,
            },
            fade: None,
            queued: None,
            history: History::new(format),
            live: profile.enabled,
            clipped_samples: 0,
            invalid_samples: 0,
        })
    }

    /// Switches to `next` without a click: for `fade_frames` frames the
    /// output moves from this processor's cascade to `next`'s along a
    /// raised-cosine curve, and after that only `next` runs. Both see the same
    /// input, so the two outputs are correlated, and weights that add up to 1
    /// keep the level. The curve has no corners: a linear ramp's start and
    /// end put a faint broadband transient about 65 dB below the music, which
    /// the cosine removes (`tests/clicks.rs`).
    ///
    /// `next` must have the same [`PcmFormat`]; build it off the writer
    /// thread, then hand it over between two `process` calls. Its stages,
    /// curve and statistics take effect when its crossfade starts; the
    /// counters carry on. If a crossfade is already running, `next` waits for
    /// it to finish, and a later hand-over replaces a waiting one, so every
    /// transition is a clean fade between two profiles. `fade_frames == 0`
    /// switches at the next frame once nothing is fading.
    pub fn crossfade_to(&mut self, next: ProfileProcessor, fade_frames: u32) -> Result<()> {
        if next.format != self.format {
            return Err(Error::UnsupportedFormat(
                "a crossfade needs both profiles at the same PCM format".to_string(),
            ));
        }
        let queued = Queued {
            cascade: next.cascade,
            meta: next.meta,
            fade_frames,
        };
        self.live = true;
        if self.fade.is_some() {
            self.queued = Some(queued);
        } else {
            self.start(queued);
        }
        Ok(())
    }

    fn start(&mut self, mut next: Queued) {
        // Settle the new filters on the input they would have seen.
        self.history.warm_up(&mut next.cascade);
        let from = std::mem::replace(&mut self.cascade, next.cascade);
        self.meta = next.meta;
        self.fade = (next.fade_frames > 0).then_some(Fade {
            from,
            remaining: next.fade_frames,
            total: next.fade_frames,
        });
    }

    /// Whether a crossfade is running or a hand-over is waiting for one.
    ///
    /// A processor built from a disabled profile keeps no input history, so
    /// the first profile handed to it starts its filters from silence (still
    /// faded in). Its hand-over work (the warm-up over the last 20 ms of input,
    /// and dropping the faded-out cascade) runs in the `process` call that
    /// starts it.
    pub fn is_crossfading(&self) -> bool {
        self.fade.is_some() || self.queued.is_some()
    }

    /// The crossfade length for [`DEFAULT_CROSSFADE_MS`] at this rate.
    pub fn default_crossfade_frames(&self) -> u32 {
        self.format.sample_rate_hz / 1000 * DEFAULT_CROSSFADE_MS
    }

    /// The layout this processor expects and produces.
    pub const fn format(&self) -> PcmFormat {
        self.format
    }

    /// The attenuation actually applied before the filters, in dB. This is the
    /// profile's preamp or lower, never higher, and includes the safety margin.
    pub fn effective_preamp_db(&self) -> f64 {
        self.meta.effective_preamp_db
    }

    /// The largest gain of the cascade anywhere from DC to Nyquist at the
    /// active rate, in dB: what the clipping guard keeps below full scale.
    pub fn max_gain_db(&self) -> f64 {
        self.meta.max_gain_db
    }

    /// Samples saturated since construction or [`Self::reset`].
    pub fn clipped_samples(&self) -> u64 {
        self.clipped_samples
    }

    /// Non-finite float samples replaced by silence since construction or reset.
    pub fn invalid_samples(&self) -> u64 {
        self.invalid_samples
    }

    /// The stages applied, in order. Empty when the profile is disabled.
    pub fn stages(&self) -> &[StageInfo] {
        &self.meta.stages
    }

    /// The effective bands, after bass/treble shelves and the max-gain clamp,
    /// followed by the enabled bands of a parametric EQ. Read-only: apps draw
    /// these or the curve; they do not edit them.
    pub fn bands(&self) -> &[Filter] {
        &self.meta.filters
    }

    /// Whether the listener added bass/treble or a max-gain ceiling.
    pub fn customized(&self) -> bool {
        self.meta.customized
    }

    /// Number of positive bands reduced by `maxGainDb`.
    pub fn clamped_bands(&self) -> u8 {
        self.meta.clamped_bands
    }

    pub fn bass_boost_db(&self) -> f32 {
        self.meta.bass_boost_db
    }

    pub fn treble_boost_db(&self) -> f32 {
        self.meta.treble_boost_db
    }

    /// The user's requested ceiling, if any. The actual peak is
    /// [`Self::max_gain_db`].
    pub fn requested_max_gain_db(&self) -> Option<f32> {
        self.meta.requested_max_gain_db
    }

    /// The correction curve for a UI, including the listener's boosts and the
    /// effective preamp. `points` is clamped to 2..=512.
    pub fn curve(&self, points: usize) -> ProfileCurve {
        let points = points.clamp(2, 512);
        let mut frequencies_hz = Vec::with_capacity(points);
        let mut magnitude_db = Vec::with_capacity(points);
        let mut output_db = Vec::with_capacity(points);
        for index in 0..points {
            let fraction = index as f64 / (points - 1) as f64;
            let freq = 20.0 * 1000f64.powf(fraction);
            let magnitude = self.response_db(freq);
            frequencies_hz.push(freq as f32);
            magnitude_db.push(magnitude as f32);
            output_db.push((magnitude + self.meta.effective_preamp_db) as f32);
        }
        ProfileCurve {
            frequencies_hz,
            magnitude_db,
            output_db,
            effective_preamp_db: self.meta.effective_preamp_db as f32,
            max_gain_db: self.meta.max_gain_db as f32,
        }
    }

    /// The customized cascade magnitude at one frequency, preamp excluded.
    pub fn response_db(&self, freq_hz: f64) -> f64 {
        self.cascade
            .sections
            .iter()
            .map(|section| {
                section
                    .coefficients
                    .magnitude_db(f64::from(self.format.sample_rate_hz), freq_hz)
            })
            .sum()
    }

    /// The correction stage adds no buffered latency. It is causal, so the
    /// driver's frame counters remain the source position.
    pub const fn added_latency_frames(&self) -> u32 {
        0
    }

    /// Clears all filter state and counters, and ends a running crossfade.
    /// Call it on a seek or a flush: the filter history belongs to the old
    /// position.
    pub fn reset(&mut self) {
        self.fade = None;
        if let Some(queued) = self.queued.take() {
            // After a seek there is nothing to fade from.
            self.start(Queued {
                fade_frames: 0,
                ..queued
            });
        }
        self.cascade.reset();
        self.history.clear();
        self.clipped_samples = 0;
        self.invalid_samples = 0;
    }

    /// Processes whole frames in place and returns the bytes processed. A
    /// trailing partial frame is left untouched, matching `PcmOutput.write`.
    pub fn process(&mut self, bytes: &mut [u8]) -> usize {
        let frame_bytes = self.format.frame_bytes();
        if frame_bytes == 0 {
            return 0;
        }
        let processed = bytes.len() / frame_bytes * frame_bytes;
        if !self.live {
            // A disabled profile: the bytes leave exactly as they came.
            return processed;
        }
        let channels = self.format.channels as usize;
        let subslot = self.format.subslot_bytes as usize;
        for frame in bytes[..processed].chunks_exact_mut(frame_bytes) {
            // Weight of the outgoing cascade for this frame, from just under
            // 1 down to just over 0 along a raised cosine.
            let fade_weight = self
                .fade
                .as_ref()
                .map(|fade| fade_weight((f64::from(fade.remaining) - 0.5) / f64::from(fade.total)));
            for channel in 0..channels {
                let start = channel * subslot;
                let end = start + subslot;
                let sample = decode(&frame[start..end], self.format);
                if sample.invalid {
                    self.invalid_samples = self.invalid_samples.saturating_add(1);
                }
                self.history.record(channel, sample.value);
                if self.cascade.is_identity() && fade_weight.is_none() {
                    // Identity cascade after a hand-over: keep the sample as
                    // it was (only the history needed it), except a non-finite
                    // float, which becomes silence as everywhere else.
                    if sample.invalid {
                        encode(
                            &mut frame[start..end],
                            0.0,
                            self.format,
                            &mut self.clipped_samples,
                            &mut self.invalid_samples,
                        );
                    }
                    continue;
                }
                let mut value = self.cascade.run(channel, sample.value);
                if let (Some(weight), Some(fade)) = (fade_weight, self.fade.as_mut()) {
                    let old = fade.from.run(channel, sample.value);
                    value = old * weight + value * (1.0 - weight);
                }
                encode(
                    &mut frame[start..end],
                    value,
                    self.format,
                    &mut self.clipped_samples,
                    &mut self.invalid_samples,
                );
            }
            self.history.advance();
            if let Some(fade) = self.fade.as_mut() {
                fade.remaining -= 1;
                if fade.remaining == 0 {
                    self.fade = None;
                    if let Some(queued) = self.queued.take() {
                        self.start(queued);
                    }
                }
            }
        }
        processed
    }
}

/// The outgoing cascade's weight for a fade `remaining` of the way left:
/// 1 at the start, 0 at the end, with zero slope at both ends.
pub(crate) fn fade_weight(remaining: f64) -> f64 {
    0.5 - 0.5 * (std::f64::consts::PI * remaining).cos()
}

struct Decoded {
    value: f64,
    invalid: bool,
}

fn decode(bytes: &[u8], format: PcmFormat) -> Decoded {
    match format.encoding {
        SampleEncoding::Unsigned8 => {
            let value = (f64::from(bytes[0]) - 128.0) / 128.0;
            Decoded {
                value,
                invalid: false,
            }
        }
        SampleEncoding::Float32 => {
            let value = f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
            if value.is_finite() {
                Decoded {
                    value: f64::from(value),
                    invalid: false,
                }
            } else {
                Decoded {
                    value: 0.0,
                    invalid: true,
                }
            }
        }
        SampleEncoding::SignedInt => {
            let raw = match bytes.len() {
                1 => i32::from(bytes[0] as i8),
                2 => i32::from(i16::from_le_bytes([bytes[0], bytes[1]])),
                3 => {
                    let extended = (i32::from(bytes[0]))
                        | (i32::from(bytes[1]) << 8)
                        | (i32::from(bytes[2]) << 16);
                    (extended << 8) >> 8
                }
                4 => i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
                _ => 0,
            };
            let shift = u32::from(format.subslot_bytes) * 8 - u32::from(format.valid_bits);
            let significant = raw >> shift;
            let scale = 2f64.powi(i32::from(format.valid_bits) - 1);
            Decoded {
                value: f64::from(significant) / scale,
                invalid: false,
            }
        }
    }
}

fn encode(bytes: &mut [u8], value: f64, format: PcmFormat, clipped: &mut u64, invalid: &mut u64) {
    match format.encoding {
        SampleEncoding::Unsigned8 => {
            let scaled = value * 128.0 + 128.0;
            if !(-1.0..=1.0).contains(&value) {
                *clipped = clipped.saturating_add(1);
            }
            let output = scaled.round().clamp(0.0, 255.0) as u8;
            bytes[0] = output;
        }
        SampleEncoding::Float32 => {
            let output = if value.is_finite() {
                if !(-1.0..=1.0).contains(&value) {
                    *clipped = clipped.saturating_add(1);
                }
                value.clamp(-1.0, 1.0) as f32
            } else {
                *invalid = invalid.saturating_add(1);
                0.0
            };
            bytes.copy_from_slice(&output.to_le_bytes());
        }
        SampleEncoding::SignedInt => {
            let scale = 2f64.powi(i32::from(format.valid_bits) - 1);
            if !value.is_finite() {
                *invalid = invalid.saturating_add(1);
                let zero = 0i32.to_le_bytes();
                let length = bytes.len();
                bytes.copy_from_slice(&zero[..length]);
                return;
            }
            if !(-1.0..=1.0).contains(&value) {
                *clipped = clipped.saturating_add(1);
            }
            let rounded = (value * scale).round().clamp(-scale, scale - 1.0);
            let significant = rounded as i64;
            let shift = u32::from(format.subslot_bytes) * 8 - u32::from(format.valid_bits);
            let raw = (significant << shift) as i32;
            let encoded = raw.to_le_bytes();
            let length = bytes.len();
            bytes.copy_from_slice(&encoded[..length]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

    fn round_trip(format: PcmFormat, value: i64) {
        let mut state = 0u64;
        let mut invalid = 0u64;
        let mut bytes = vec![0u8; format.frame_bytes()];
        // Use the significant range, expressed in the normalised domain.
        let scale = 2f64.powi(i32::from(format.valid_bits) - 1);
        encode(
            &mut bytes[..format.subslot_bytes as usize],
            value as f64 / scale,
            format,
            &mut state,
            &mut invalid,
        );
        let decoded = decode(&bytes[..format.subslot_bytes as usize], format);
        assert!((decoded.value - value as f64 / scale).abs() <= 0.5 / scale);
        assert!(!decoded.invalid);
    }

    #[test]
    fn signed_depths_round_trip() {
        round_trip(signed_format(16, 2), 12_345);
        round_trip(signed_format(24, 3), -4_000_000);
        round_trip(signed_format(24, 4), 7_000_000);
        round_trip(signed_format(16, 4), -30_000);
    }

    #[test]
    fn saturation_is_counted_and_never_wraps() {
        let format = signed_format(16, 2);
        let mut clipped = 0u64;
        let mut invalid = 0u64;
        let mut bytes = [0u8; 2];
        encode(&mut bytes, 2.0, format, &mut clipped, &mut invalid);
        assert_eq!(clipped, 1);
        assert_eq!(i16::from_le_bytes(bytes), i16::MAX);
        encode(&mut bytes, -2.0, format, &mut clipped, &mut invalid);
        assert_eq!(clipped, 2);
        assert_eq!(i16::from_le_bytes(bytes), i16::MIN);
    }

    #[test]
    fn float_nan_becomes_silence_and_is_counted() {
        let format = PcmFormat::new(48_000, 1, 32, 4, SampleEncoding::Float32).unwrap();
        let mut clipped = 0u64;
        let mut invalid = 0u64;
        let mut bytes = f32::NAN.to_le_bytes();
        encode(&mut bytes, f64::NAN, format, &mut clipped, &mut invalid);
        assert_eq!(invalid, 1);
        assert_eq!(f32::from_le_bytes(bytes), 0.0);
    }

    #[test]
    fn full_scale_values_are_not_counted_as_clipping() {
        let format = signed_format(16, 2);
        let mut clipped = 0u64;
        let mut invalid = 0u64;
        let mut bytes = [0u8; 2];
        encode(&mut bytes, 1.0, format, &mut clipped, &mut invalid);
        assert_eq!(clipped, 0);
        assert_eq!(i16::from_le_bytes(bytes), i16::MAX);
        encode(&mut bytes, -1.0, format, &mut clipped, &mut invalid);
        assert_eq!(clipped, 0);
        assert_eq!(i16::from_le_bytes(bytes), i16::MIN);
    }

    #[test]
    fn unsupported_layouts_are_refused() {
        assert!(PcmFormat::new(48_000, 3, 16, 2, SampleEncoding::SignedInt).is_err());
        assert!(PcmFormat::new(0, 2, 16, 2, SampleEncoding::SignedInt).is_err());
        assert!(PcmFormat::new(48_000, 2, 24, 2, SampleEncoding::SignedInt).is_err());
        assert!(PcmFormat::new(48_000, 2, 16, 4, SampleEncoding::Unsigned8).is_err());
    }
}
