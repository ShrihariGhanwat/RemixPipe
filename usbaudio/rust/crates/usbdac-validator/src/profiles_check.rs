//! Passage Profiles on the real device, right after the exact matrix.
//!
//! Every case runs on a PCM format the exact matrix already played and
//! verified. The processor sits where `ProfileOutput` puts it, in front of
//! `stream.write`, so the driver's transport verdict covers exactly the
//! processed bytes. Nothing here needs listening:
//!
//! * `eq_apply` (one per sample rate, deepest format): a catalogue headphone
//!   correction plus an imported Equalizer APO file. USB delivery must be
//!   clean with the DSP in the loop, the measured gain of the test tone must
//!   match the designed response on this host, and nothing may clip.
//! * `live_change` (highest rate): two 32-band EQs swapped every 250 ms
//!   while playing, built on another thread as `ProfileOutput.updateProfile`
//!   does. USB delivery must stay clean, and around each change the signal
//!   above 2 kHz must stay at the level of settled playback: the click
//!   measure of `usbdac-profiles/tests/clicks.rs`, on the bytes sent.
//! * `bypass` (lowest rate): an EQ handed over to a disabled profile during
//!   playback. After the crossfade the bytes sent must equal the input
//!   exactly, so switching a profile off restores bit-perfect delivery.
//!
//! The signal stays at the validator's -40 dBFS. The cases prove what the
//! host sent and what USB delivered, not what the DAC's analogue output did.

use serde_json::{json, Value};
use std::{
    f64::consts::TAU,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex,
    },
    time::{Duration, Instant},
};
use usbdac_core::{Dac, DacEvent, Encoding, StreamFormat, StreamRequest};
use usbdac_profiles::{
    Catalog, ParametricEq, PassageProfile, PcmFormat, ProfileProcessor, SampleEncoding, Stage,
};

use crate::{exact_format, format_json, is_device_lost, stop_reason};

/// The catalogue correction every `eq_apply` case includes.
const CORRECTION: &str = "oratory1990/over-ear/Sennheiser HD 650";

/// An imported file in Room EQ Wizard / Equalizer APO syntax, using the
/// forms AutoEq does not: a corner-frequency shelf with a slope, a bandwidth
/// in octaves, a pass filter and a disabled band.
const IMPORTED: &str = "Filter Settings file\n\
Dated: validator\n\
Preamp: -2.5 dB\n\
Filter  1: ON  LS 6dB Fc 80 Hz Gain 3.0 dB\n\
Filter  2: ON  PK Fc 997 Hz Gain -1.5 dB BW Oct 1.0\n\
Filter  3: ON  PK Fc 3000 Hz Gain 2.0 dB Q 2.00\n\
Filter  4: OFF PK Fc 500 Hz Gain 6.0 dB Q 1.00\n\
Filter  5: ON  HP Fc 20 Hz Q 0.707\n";

const TONE_HZ: f64 = 997.0;
const AMPLITUDE: f64 = 0.01;
const CHUNK_FRAMES: usize = 256;
/// The lowest rate the cases run at: headphone correction needs 32 kHz
/// (`ProfileProcessor::new`), and the 32-band EQ reaches 12 kHz.
const MIN_RATE_HZ: u32 = 32_000;

/// The formats the cases run on, from exact legs that passed at 32 kHz or
/// more (`MIN_RATE_HZ`): one per rate with the most valid bits, then the
/// subslot, lowest rate first. Each leg's
/// recorded format (`format_json`) is used as it was verified; nothing is
/// negotiated again, so a device that stopped responding shows up as failed
/// cases with its real error rather than as "no format".
pub(crate) fn candidates(passed: &[(StreamRequest, &Value)]) -> Vec<StreamRequest> {
    let mut best: Vec<(u32, (u8, u8), StreamRequest)> = Vec::new();
    for (request, format) in passed {
        let number = |key: &str| format[key].as_u64().unwrap_or(0);
        let encoding = match format["encoding"].as_str() {
            Some("Pcm") => SampleEncoding::SignedInt,
            Some("PcmU8") => SampleEncoding::Unsigned8,
            Some("PcmFloat32") => SampleEncoding::Float32,
            _ => continue,
        };
        let (Ok(rate), Ok(channels), Ok(bits), Ok(subslot)) = (
            u32::try_from(number("sample_rate")),
            u8::try_from(number("channels")),
            u8::try_from(number("valid_bits")),
            u8::try_from(number("subslot_bytes")),
        ) else {
            continue;
        };
        if rate < MIN_RATE_HZ || PcmFormat::new(rate, channels, bits, subslot, encoding).is_err() {
            continue;
        }
        let depth = (bits, subslot);
        match best.iter_mut().find(|(r, _, _)| *r == rate) {
            Some(entry) if depth > entry.1 => {
                entry.1 = depth;
                entry.2 = *request;
            }
            Some(_) => {}
            None => best.push((rate, depth, *request)),
        }
    }
    best.sort_by_key(|(rate, _, _)| *rate);
    best.into_iter().map(|(_, _, request)| request).collect()
}

/// The profiles crate's view of a negotiated format.
fn pcm_format(format: &StreamFormat) -> Result<PcmFormat, String> {
    let channels =
        u8::try_from(format.channels).map_err(|_| "more than 255 channels".to_string())?;
    let encoding = match format.encoding {
        Encoding::Pcm => SampleEncoding::SignedInt,
        Encoding::PcmU8 => SampleEncoding::Unsigned8,
        Encoding::PcmFloat32 => SampleEncoding::Float32,
        _ => return Err("not PCM".to_string()),
    };
    PcmFormat::new(
        format.sample_rate,
        channels,
        format.valid_bits,
        format.subslot_bytes,
        encoding,
    )
    .map_err(|error| error.to_string())
}

fn encode(value: f64, format: PcmFormat, out: &mut Vec<u8>) {
    match format.encoding {
        SampleEncoding::Float32 => out.extend_from_slice(&(value as f32).to_le_bytes()),
        SampleEncoding::Unsigned8 => {
            out.push((value * 128.0 + 128.0).round().clamp(0.0, 255.0) as u8)
        }
        SampleEncoding::SignedInt => {
            let scale = 2f64.powi(i32::from(format.valid_bits) - 1);
            let significant = (value * scale).round().clamp(-scale, scale - 1.0) as i64;
            let shift = u32::from(format.subslot_bytes) * 8 - u32::from(format.valid_bits);
            let raw = ((significant << shift) as i32).to_le_bytes();
            out.extend_from_slice(&raw[..format.subslot_bytes as usize]);
        }
    }
}

fn decode(bytes: &[u8], format: PcmFormat) -> f64 {
    match format.encoding {
        SampleEncoding::Float32 => {
            f64::from(f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
        }
        SampleEncoding::Unsigned8 => (f64::from(bytes[0]) - 128.0) / 128.0,
        SampleEncoding::SignedInt => {
            let mut raw = [0u8; 4];
            let start = 4 - bytes.len();
            raw[start..].copy_from_slice(bytes);
            let value = i32::from_le_bytes(raw) >> (start * 8);
            let shift = u32::from(format.subslot_bytes) * 8 - u32::from(format.valid_bits);
            f64::from(value >> shift) / 2f64.powi(i32::from(format.valid_bits) - 1)
        }
    }
}

/// Interleaved wire bytes for frames `start..start + count` of `signal`,
/// the same value on every channel.
fn generate(signal: &dyn Fn(f64) -> f64, format: PcmFormat, start: u64, count: usize) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(count * format.frame_bytes());
    for frame in start..start + count as u64 {
        let value = signal(frame as f64 / f64::from(format.sample_rate_hz));
        for _ in 0..format.channels {
            encode(value, format, &mut bytes);
        }
    }
    bytes
}

/// The first channel of interleaved wire bytes.
fn first_channel(bytes: &[u8], format: PcmFormat) -> Vec<f64> {
    let sample = format.subslot_bytes as usize;
    bytes
        .chunks_exact(format.frame_bytes())
        .map(|frame| decode(&frame[..sample], format))
        .collect()
}

fn eq_profile(stages: &[Stage]) -> PassageProfile {
    PassageProfile {
        enabled: true,
        stages: stages.to_vec(),
        ..PassageProfile::default()
    }
}

fn correction_and_import() -> Result<PassageProfile, String> {
    let correction = PassageProfile::from_json(&format!(
        r#"{{"schema":"usbdac.profiles/v1","enabled":true,
            "stages":[{{"type":"headphoneCorrection","profile":"{CORRECTION}"}}]}}"#
    ))
    .map_err(|e| e.to_string())?;
    let imported = ParametricEq::from_equalizer_apo(IMPORTED, Some("validator import".into()))
        .map_err(|e| e.to_string())?;
    let mut stages = correction.stages;
    stages.push(Stage::ParametricEq(imported));
    Ok(eq_profile(&stages))
}

/// Two 32-band EQs with opposite curves, below 12 kHz so they fit any rate.
fn thirty_two_bands(sign: f64) -> Result<PassageProfile, String> {
    let mut text = String::from("Preamp: -6 dB\n");
    text.push_str(&format!(
        "Filter 1: ON LSC Fc 60 Hz Gain {:.1} dB Q 0.70\n",
        6.0 * sign
    ));
    for band in 2..=32 {
        let freq = 40.0 * (12_000f64 / 40.0).powf(f64::from(band - 2) / 30.0);
        let gain = if band % 2 == 0 { 3.0 } else { -3.0 } * sign;
        text.push_str(&format!(
            "Filter {band}: ON PK Fc {freq:.1} Hz Gain {gain:.1} dB Q 1.40\n"
        ));
    }
    let eq = ParametricEq::from_equalizer_apo(&text, Some(format!("32 bands {sign:+}")))
        .map_err(|e| e.to_string())?;
    Ok(eq_profile(&[Stage::ParametricEq(eq)]))
}

fn processor(profile: &PassageProfile, format: PcmFormat) -> Result<ProfileProcessor, String> {
    ProfileProcessor::new(Catalog::embedded(), profile, format).map_err(|e| e.to_string())
}

/// What one playback recorded.
pub(crate) struct Played {
    format: Option<StreamFormat>,
    pcm: Option<PcmFormat>,
    /// The bytes accepted by `stream.write`, after processing.
    sent: Vec<u8>,
    /// The bytes before processing, for the same frames.
    input: Vec<u8>,
    stats: Value,
    clean: bool,
    error: Option<String>,
    termination: Option<&'static str>,
    close: Value,
    /// Microseconds spent in `ProfileProcessor::process`, per chunk.
    process_us: Vec<u64>,
    /// Milliseconds since the previous stream closed, when this one started.
    since_previous_close_ms: Option<u64>,
}

/// How one case drives the processor.
pub(crate) struct Run<'a, S> {
    frames: u64,
    signal: &'a dyn Fn(f64) -> f64,
    /// Builds the case's state for the negotiated format.
    setup: &'a mut dyn FnMut(PcmFormat) -> Result<S, String>,
    /// Processes one chunk in place; gets the chunk's first frame index.
    process: &'a mut dyn FnMut(&mut S, &mut [u8], u64),
    timeout: Duration,
}

/// Where a case's processed bytes go: the DAC, or (in tests) an ideal
/// stream that accepts everything.
pub(crate) trait Transport {
    fn play<S>(&mut self, request: &StreamRequest, run: Run<'_, S>) -> (Played, Option<S>);
    /// Whether audio runs in real time. A simulation runs far faster than a
    /// profile can be built, so the writer waits for the builder thread
    /// there instead of counting a missed hand-over.
    fn realtime(&self) -> bool;
}

pub(crate) struct DacTransport<'a> {
    pub dac: &'a Dac,
    pub cancel: &'a AtomicBool,
    pub device_lost: &'a AtomicBool,
}

impl Transport for DacTransport<'_> {
    fn play<S>(&mut self, request: &StreamRequest, run: Run<'_, S>) -> (Played, Option<S>) {
        play(self.dac, request, run, self.cancel, self.device_lost)
    }

    fn realtime(&self) -> bool {
        true
    }
}

/// Exactly the request again, then the case's frames through its processor.
fn play<S>(
    dac: &Dac,
    request: &StreamRequest,
    run: Run<'_, S>,
    cancel: &AtomicBool,
    device_lost: &AtomicBool,
) -> (Played, Option<S>) {
    let Run {
        frames,
        signal,
        setup,
        process,
        timeout,
    } = run;
    let mut played = Played {
        format: None,
        pcm: None,
        sent: Vec::new(),
        input: Vec::new(),
        stats: Value::Null,
        clean: false,
        error: None,
        termination: None,
        close: json!({"status": "not_opened"}),
        process_us: Vec::new(),
        since_previous_close_ms: crate::since_previous_close_ms(),
    };
    let format = match dac.negotiate(request) {
        Ok(format) if exact_format(request, &format) => format,
        Ok(_) => {
            played.error = Some("the exact request negotiated a different format".into());
            return (played, None);
        }
        Err(error) => {
            if is_device_lost(&error) {
                played.termination = Some("device_lost");
            }
            played.error = Some(format!("negotiate [{}]: {error}", error.code()));
            return (played, None);
        }
    };
    played.format = Some(format.clone());
    let pcm = match pcm_format(&format) {
        Ok(pcm) => pcm,
        Err(error) => {
            played.error = Some(error);
            return (played, None);
        }
    };
    played.pcm = Some(pcm);
    let mut state = match setup(pcm) {
        Ok(state) => state,
        Err(error) => {
            played.error = Some(error);
            return (played, None);
        }
    };
    let lost = Arc::new(AtomicBool::new(false));
    let lost_sink = lost.clone();
    let events = Arc::new(Mutex::new(Vec::<String>::new()));
    let event_sink = events.clone();
    let stream = match dac.open_stream(
        &format,
        Arc::new(move |event: DacEvent| {
            if matches!(&event, DacEvent::DeviceLost)
                || matches!(&event, DacEvent::Error(error) if is_device_lost(error))
            {
                lost_sink.store(true, Ordering::Release);
            }
            if let Ok(mut events) = event_sink.try_lock() {
                if events.len() < 256 {
                    events.push(format!("{event:?}"));
                }
            }
        }),
    ) {
        Ok(stream) => stream,
        Err(error) => {
            if is_device_lost(&error) {
                played.termination = Some("device_lost");
            }
            played.error = Some(format!("open [{}]: {error}", error.code()));
            return (played, Some(state));
        }
    };
    let deadline = Instant::now() + timeout;
    let frame_bytes = pcm.frame_bytes();
    let mut next = 0u64;
    let mut pending: Vec<u8> = Vec::new();
    let mut offset = 0;
    while next < frames || offset < pending.len() {
        if lost.load(Ordering::Acquire) {
            played.termination = Some("device_lost");
            break;
        }
        if let Some(reason) = stop_reason(cancel, device_lost) {
            played.termination = Some(reason);
            break;
        }
        if Instant::now() >= deadline {
            played.error = Some("write deadline exceeded".into());
            break;
        }
        if offset == pending.len() {
            let count = (frames - next).min(CHUNK_FRAMES as u64) as usize;
            pending = generate(signal, pcm, next, count);
            played.input.extend_from_slice(&pending);
            let started = Instant::now();
            process(&mut state, &mut pending, next);
            played.process_us.push(started.elapsed().as_micros() as u64);
            next += count as u64;
            offset = 0;
        }
        match stream.write(&pending[offset..]) {
            Ok(0) => std::thread::sleep(Duration::from_millis(2)),
            Ok(written) => {
                played
                    .sent
                    .extend_from_slice(&pending[offset..offset + written]);
                offset += written;
            }
            Err(error) => {
                if is_device_lost(&error) {
                    played.termination = Some("device_lost");
                }
                played.error = Some(format!("write [{}]: {error}", error.code()));
                break;
            }
        }
    }
    // Keep the input aligned with what was sent.
    played
        .input
        .truncate(played.sent.len() / frame_bytes * frame_bytes);
    if played.error.is_none() && played.termination.is_none() {
        if let Err(error) = stream.drain() {
            played.error = Some(format!("drain [{}]: {error}", error.code()));
        }
        while played.error.is_none() && !stream.is_drained() {
            if Instant::now() >= deadline {
                played.error = Some("drain deadline exceeded".into());
                break;
            }
            if let Some(reason) = stop_reason(cancel, device_lost) {
                played.termination = Some(reason);
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    let stats = stream.stats();
    played.clean = played.error.is_none()
        && played.termination.is_none()
        && stats.bit_perfect
        && stats.payload_verified
        && stats.clock_verified
        && stats.lost_frames == 0
        && stats.underruns == 0
        && stats.short_packets == 0
        && stats.zero_packets == 0
        && stats.urb_timeouts == 0
        && stats.played_frames == stats.frames_written;
    played.stats = json!({
        "transport_bit_perfect": stats.bit_perfect, "payload_verified": stats.payload_verified,
        "clock_verified": stats.clock_verified, "underruns": stats.underruns,
        "lost_frames": stats.lost_frames, "short_packets": stats.short_packets,
        "zero_packets": stats.zero_packets, "urb_timeouts": stats.urb_timeouts,
        "frames_written": stats.frames_written, "played_frames": stats.played_frames,
        "events": events.lock().map(|v| v.clone()).unwrap_or_default(),
    });
    let close = stream.close();
    crate::mark_stream_closed();
    played.close = match close {
        Ok(()) => json!({"status": "closed"}),
        Err(error) => {
            if is_device_lost(&error) {
                played.termination = Some("device_lost");
            }
            played.clean = false;
            json!({"status": "failed", "code": error.code(), "message": error.to_string()})
        }
    };
    (played, Some(state))
}

fn dsp_load(played: &Played, frames: usize, rate: u32) -> Value {
    let total_us: u64 = played.process_us.iter().sum();
    let audio_us = frames as f64 * 1e6 / f64::from(rate);
    json!({
        "processing_ms": total_us as f64 / 1000.0,
        "audio_ms": audio_us / 1000.0,
        "load": if audio_us > 0.0 { total_us as f64 / audio_us } else { 0.0 },
        "max_chunk_us": played.process_us.iter().copied().max().unwrap_or(0),
        "chunk_frames": CHUNK_FRAMES,
    })
}

fn rms_db(samples: &[f64], amplitude: f64) -> f64 {
    let rms = (samples.iter().map(|v| v * v).sum::<f64>() / samples.len().max(1) as f64).sqrt();
    20.0 * (rms / (amplitude / 2f64.sqrt())).max(1e-12).log10()
}

fn case(name: &str, request: &StreamRequest, played: &Played) -> Value {
    json!({
        "case": name,
        "request": format!("{request:?}"),
        "format": played.format.as_ref().map(format_json),
        "stats": played.stats,
        "close": played.close,
        "error": played.error,
        "termination_reason": played.termination,
        "since_previous_close_ms": played.since_previous_close_ms,
    })
}

fn finish(mut value: Value, checks: Vec<(&str, bool)>, played: &Played) -> Value {
    let all = played.clean && checks.iter().all(|(_, ok)| *ok);
    let mut map = serde_json::Map::new();
    map.insert("usb_delivery_clean".into(), json!(played.clean));
    for (name, ok) in checks {
        map.insert(name.into(), json!(ok));
    }
    value["checks"] = Value::Object(map);
    value["status"] = json!(if played.termination.is_some() {
        "stopped"
    } else if all {
        "passed_usb"
    } else {
        "failed"
    });
    value
}

/// A catalogue correction plus an imported file at one rate.
pub(crate) fn eq_apply(
    transport: &mut impl Transport,
    request: &StreamRequest,
    duration_ms: u64,
) -> Value {
    let profile = match correction_and_import() {
        Ok(profile) => profile,
        Err(error) => return json!({"case": "eq_apply", "status": "failed", "error": error}),
    };
    let rate = crate::request_rate(request);
    let frames = u64::from(rate) * duration_ms.clamp(300, 10_000) / 1000;
    let (played, eq) = transport.play(
        request,
        Run {
            frames,
            signal: &|t| AMPLITUDE * (TAU * TONE_HZ * t).sin(),
            setup: &mut |pcm| processor(&profile, pcm),
            process: &mut |eq: &mut ProfileProcessor, bytes, _| {
                eq.process(bytes);
            },
            timeout: Duration::from_millis(duration_ms.clamp(300, 10_000) + 8_000),
        },
    );
    let mut value = case("eq_apply", request, &played);
    let (Some(pcm), Some(eq)) = (played.pcm, eq.as_ref()) else {
        return finish(value, vec![("processor_built", false)], &played);
    };
    let output = first_channel(&played.sent, pcm);
    // Skip 100 ms of filter start-up.
    let settled = &output[output.len().min(pcm.sample_rate_hz as usize / 10)..];
    let measured = rms_db(settled, AMPLITUDE);
    let designed = eq.effective_preamp_db() + eq.response_db(TONE_HZ);
    // 16-bit quantisation of a -40 dBFS tone limits the measurement. At 8
    // bits the tone spans about one quantisation step, so rounding, not the
    // EQ, decides the level: the gain check does not apply there.
    let tolerance = if pcm.valid_bits <= 8 && pcm.encoding != SampleEncoding::Float32 {
        None
    } else if pcm.valid_bits <= 16 && pcm.encoding != SampleEncoding::Float32 {
        Some(0.1)
    } else {
        Some(0.02)
    };
    value["gain_at_tone_db"] = json!({
        "tone_hz": TONE_HZ, "measured": measured, "designed": designed,
        "tolerance": tolerance,
        "check": if tolerance.is_some() { "applied" } else { "not_applicable_at_8_bits" },
    });
    value["stages"] = json!(eq
        .stages()
        .iter()
        .map(|stage| stage.label.clone())
        .collect::<Vec<_>>());
    value["peak_gain_db"] = json!(eq.max_gain_db());
    value["effective_preamp_db"] = json!(eq.effective_preamp_db());
    value["clipped_samples"] = json!(eq.clipped_samples());
    value["dsp"] = dsp_load(&played, output.len(), pcm.sample_rate_hz);
    let clip_ok = eq.clipped_samples() == 0 && eq.invalid_samples() == 0;
    let mut checks = vec![("no_clipping", clip_ok)];
    if let Some(tolerance) = tolerance {
        let gain_ok = !settled.is_empty() && (measured - designed).abs() <= tolerance;
        checks.insert(0, ("gain_matches_design", gain_ok));
    }
    finish(value, checks, &played)
}

/// The signal above 2 kHz (4th-order Butterworth high-pass), run over the
/// whole recording so the measuring filter has no start-up step inside a
/// window.
fn above_two_khz(samples: &[f64], rate: u32) -> Result<Vec<f64>, String> {
    let format =
        PcmFormat::new(rate, 1, 32, 4, SampleEncoding::Float32).map_err(|e| e.to_string())?;
    let eq = ParametricEq::from_equalizer_apo(
        "Filter: ON HP Fc 2000 Hz Q 0.5412\nFilter: ON HP Fc 2000 Hz Q 1.3066\n",
        None,
    )
    .map_err(|e| e.to_string())?;
    let mut high_pass = processor(&eq_profile(&[Stage::ParametricEq(eq)]), format)?;
    let mut bytes: Vec<u8> = samples
        .iter()
        .flat_map(|&v| (v as f32).to_le_bytes())
        .collect();
    high_pass.process(&mut bytes);
    let undo = 10f64.powf(-high_pass.effective_preamp_db() / 20.0);
    Ok(bytes
        .chunks_exact(4)
        .map(|b| f64::from(f32::from_le_bytes([b[0], b[1], b[2], b[3]])) * undo)
        .collect())
}

/// For each hand-over: the peak above 2 kHz from 20 ms before to 50 ms after
/// it, and in the settled audio from 100 ms after it to 20 ms before the next.
/// Returns the worst excess of the first over the second, in dB.
fn click_windows(high: &[f64], handovers: &[u64], interval: u64, rate: u32) -> (f64, Vec<Value>) {
    let ms = |m: u64| u64::from(rate) * m / 1000;
    let mut worst_excess = f64::NEG_INFINITY;
    let mut windows = Vec::new();
    for &at in handovers {
        let clamp = |frame: u64| (frame as usize).min(high.len());
        let around = clamp(at.saturating_sub(ms(20)))..clamp(at + ms(50));
        let settled = clamp(at + ms(100))..clamp((at + interval).saturating_sub(ms(20)));
        if around.is_empty() || settled.is_empty() {
            continue;
        }
        let (around_db, settled_db) = (peak_db(&high[around]), peak_db(&high[settled]));
        worst_excess = worst_excess.max(around_db - settled_db);
        windows.push(json!({"frame": at, "above_2khz_around_db": around_db,
                            "above_2khz_settled_db": settled_db}));
    }
    (worst_excess, windows)
}

fn peak_db(samples: &[f64]) -> f64 {
    let peak = samples.iter().fold(0.0f64, |m, v| m.max(v.abs()));
    20.0 * peak.max(1e-12).log10()
}

struct LiveState {
    playing: ProfileProcessor,
    incoming: mpsc::Receiver<ProfileProcessor>,
    fade_frames: u32,
    handovers: Vec<u64>,
    handover_chunks: Vec<usize>,
    missed: usize,
    chunks: usize,
}

/// Two 32-band EQs swapped every 250 ms during playback.
pub(crate) fn live_change(transport: &mut impl Transport, request: &StreamRequest) -> Value {
    let (profile_a, profile_b) = match (thirty_two_bands(1.0), thirty_two_bands(-1.0)) {
        (Ok(a), Ok(b)) => (a, b),
        (Err(error), _) | (_, Err(error)) => {
            return json!({"case": "live_change", "status": "failed", "error": error})
        }
    };
    let rate = crate::request_rate(request);
    let frames = u64::from(rate) * 3;
    let interval = u64::from(rate) / 4;
    let changes = (frames / interval).saturating_sub(1) as usize;
    let mut builder: Option<std::thread::JoinHandle<()>> = None;
    // Low tones: settled EQ output has almost nothing above 2 kHz.
    let signal = |t: f64| 0.006 * (TAU * 55.0 * t).sin() + 0.004 * (TAU * 180.0 * t + 0.3).sin();
    let realtime = transport.realtime();
    let (played, state) = transport.play(
        request,
        Run {
            frames,
            signal: &signal,
            setup: &mut |pcm| {
                let playing = processor(&profile_a, pcm)?;
                let fade_frames = playing.default_crossfade_frames();
                // Build the next profiles on another thread while audio
                // plays, as ProfileOutput.updateProfile does; the writer only
                // hands them over.
                let (send, receive) = mpsc::sync_channel(1);
                let (a, b) = (profile_a.clone(), profile_b.clone());
                builder = Some(std::thread::spawn(move || {
                    for index in 0..changes {
                        let profile = if index % 2 == 0 { &b } else { &a };
                        let Ok(next) = processor(profile, pcm) else {
                            return;
                        };
                        if send.send(next).is_err() {
                            return;
                        }
                    }
                }));
                Ok(LiveState {
                    playing,
                    incoming: receive,
                    fade_frames,
                    handovers: Vec::new(),
                    handover_chunks: Vec::new(),
                    missed: 0,
                    chunks: 0,
                })
            },
            process: &mut |state: &mut LiveState, bytes, first_frame| {
                state.chunks += 1;
                let due = state.handovers.len() + state.missed + 1;
                if due <= changes && first_frame >= due as u64 * interval {
                    let next = if realtime {
                        state.incoming.try_recv().ok()
                    } else {
                        state.incoming.recv_timeout(Duration::from_secs(10)).ok()
                    };
                    let handed = match next {
                        Some(next) => state.playing.crossfade_to(next, state.fade_frames).is_ok(),
                        None => false,
                    };
                    if handed {
                        state.handovers.push(first_frame);
                        state.handover_chunks.push(state.chunks - 1);
                    } else {
                        state.missed += 1;
                    }
                }
                state.playing.process(bytes);
            },
            timeout: Duration::from_secs(14),
        },
    );
    // Dropping the state closes the channel, which ends the builder.
    let state = state.map(|state| {
        let LiveState {
            playing,
            fade_frames,
            handovers,
            handover_chunks,
            missed,
            ..
        } = state;
        (playing, fade_frames, handovers, handover_chunks, missed)
    });
    if let Some(builder) = builder {
        let _ = builder.join();
    }
    let mut value = case("live_change", request, &played);
    let (Some(pcm), Some((eq, fade_frames, handovers, handover_chunks, missed))) =
        (played.pcm, state)
    else {
        return finish(value, vec![("processor_built", false)], &played);
    };
    let output = first_channel(&played.sent, pcm);
    let high = match above_two_khz(&output, pcm.sample_rate_hz) {
        Ok(high) => high,
        Err(error) => {
            value["error"] = json!(error);
            return finish(value, vec![("measured", false)], &played);
        }
    };
    let (worst_excess, windows) = click_windows(&high, &handovers, interval, pcm.sample_rate_hz);
    let handover_us: Vec<u64> = handover_chunks
        .iter()
        .filter_map(|&index| played.process_us.get(index).copied())
        .collect();
    value["handovers"] = json!(handovers.len());
    value["missed_handovers"] = json!(missed);
    value["fade_frames"] = json!(fade_frames);
    value["bands"] = json!(eq.bands().len());
    value["click_windows"] = json!(windows);
    value["worst_excess_db"] = json!(if worst_excess.is_finite() {
        Some(worst_excess)
    } else {
        None
    });
    value["handover_chunk_us"] = json!(handover_us);
    value["dsp"] = dsp_load(&played, output.len(), pcm.sample_rate_hz);
    value["clipped_samples"] = json!(eq.clipped_samples());
    let clicks_ok = !windows.is_empty() && worst_excess <= 6.0;
    finish(
        value,
        vec![
            (
                "all_handovers_made",
                missed == 0 && handovers.len() == changes,
            ),
            ("no_click_above_settled", clicks_ok),
            ("no_clipping", eq.clipped_samples() == 0),
        ],
        &played,
    )
}

/// An EQ handed over to a disabled profile: afterwards the bytes are the
/// input, bit for bit.
pub(crate) fn bypass(transport: &mut impl Transport, request: &StreamRequest) -> Value {
    let profile = match ParametricEq::from_equalizer_apo(IMPORTED, None) {
        Ok(eq) => eq_profile(&[Stage::ParametricEq(eq)]),
        Err(error) => {
            return json!({"case": "bypass", "status": "failed", "error": error.to_string()})
        }
    };
    let rate = crate::request_rate(request);
    let frames = u64::from(rate);
    let switch = u64::from(rate) * 3 / 10;
    let (played, state) = transport.play(
        request,
        Run {
            frames,
            signal: &|t| AMPLITUDE * (TAU * TONE_HZ * t).sin(),
            setup: &mut |pcm| {
                let eq = processor(&profile, pcm)?;
                let off = processor(&PassageProfile::default(), pcm)?;
                Ok((eq, Some(off), None::<u64>))
            },
            process: &mut |state: &mut (
                ProfileProcessor,
                Option<ProfileProcessor>,
                Option<u64>,
            ),
                           bytes,
                           first_frame| {
                let (active, off, switched_at) = state;
                if switched_at.is_none() && first_frame >= switch {
                    if let Some(off) = off.take() {
                        let fade = active.default_crossfade_frames();
                        if active.crossfade_to(off, fade).is_ok() {
                            *switched_at = Some(first_frame);
                        }
                    }
                }
                active.process(bytes);
            },
            timeout: Duration::from_secs(10),
        },
    );
    let fade_frames = state.as_ref().map_or(0, |s| s.0.default_crossfade_frames());
    let switched_at = state.and_then(|s| s.2);
    let mut value = case("bypass", request, &played);
    let (Some(pcm), Some(at)) = (played.pcm, switched_at) else {
        return finish(value, vec![("handed_over", false)], &played);
    };
    let frame_bytes = pcm.frame_bytes();
    let processed_end = (at as usize * frame_bytes).min(played.sent.len());
    let exact_from = ((at as usize + fade_frames as usize) * frame_bytes).min(played.sent.len());
    let changed_before = played.sent[..processed_end] != played.input[..processed_end];
    let exact_after =
        exact_from < played.sent.len() && played.sent[exact_from..] == played.input[exact_from..];
    value["handover_frame"] = json!(at);
    value["fade_frames"] = json!(fade_frames);
    value["bit_exact_frames_after_fade"] =
        json!((played.sent.len().saturating_sub(exact_from)) / frame_bytes);
    finish(
        value,
        vec![
            ("eq_changed_samples_before", changed_before),
            ("bit_exact_after_fade", exact_after),
        ],
        &played,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An ideal stream: accepts every byte at once and reports clean
    /// delivery, so a case's outcome depends only on its own processing.
    struct Simulated {
        pcm: PcmFormat,
    }

    impl Transport for Simulated {
        fn play<S>(&mut self, _: &StreamRequest, run: Run<'_, S>) -> (Played, Option<S>) {
            let mut played = Played {
                format: None,
                pcm: Some(self.pcm),
                sent: Vec::new(),
                input: Vec::new(),
                stats: Value::Null,
                clean: true,
                error: None,
                termination: None,
                close: json!({"status": "closed"}),
                process_us: Vec::new(),
                since_previous_close_ms: None,
            };
            let mut state = match (run.setup)(self.pcm) {
                Ok(state) => state,
                Err(error) => {
                    played.error = Some(error);
                    played.clean = false;
                    return (played, None);
                }
            };
            let mut next = 0;
            while next < run.frames {
                let count = (run.frames - next).min(CHUNK_FRAMES as u64) as usize;
                let mut chunk = generate(run.signal, self.pcm, next, count);
                played.input.extend_from_slice(&chunk);
                (run.process)(&mut state, &mut chunk, next);
                played.process_us.push(0);
                played.sent.extend_from_slice(&chunk);
                next += count as u64;
            }
            (played, Some(state))
        }

        fn realtime(&self) -> bool {
            false
        }
    }

    fn simulated(rate: u32, bits: u8, sub: u8, encoding: SampleEncoding) -> Simulated {
        Simulated {
            pcm: PcmFormat::new(rate, 2, bits, sub, encoding).unwrap(),
        }
    }

    fn request(rate: u32) -> StreamRequest {
        StreamRequest::pcm(rate, 2, 24)
    }

    #[test]
    fn eq_apply_passes_and_measures_the_designed_gain() {
        for (bits, sub, encoding) in [
            (16, 2, SampleEncoding::SignedInt),
            (24, 3, SampleEncoding::SignedInt),
            (32, 4, SampleEncoding::Float32),
        ] {
            let mut transport = simulated(48_000, bits, sub, encoding);
            let result = eq_apply(&mut transport, &request(48_000), 1_000);
            assert_eq!(result["status"], "passed_usb", "{bits}/{sub}: {result:#}");
            assert_eq!(result["stages"].as_array().unwrap().len(), 2);
        }
    }

    /// Codex review: at 8 bits the -40 dBFS tone spans about one step, so
    /// the gain check cannot pass on correct DSP. It is recorded as not
    /// applicable; delivery and clipping are still checked.
    #[test]
    fn eq_apply_at_8_bits_skips_only_the_gain_check() {
        let mut transport = simulated(48_000, 8, 1, SampleEncoding::Unsigned8);
        let result = eq_apply(&mut transport, &request(48_000), 1_000);
        assert_eq!(result["status"], "passed_usb", "{result:#}");
        assert_eq!(
            result["gain_at_tone_db"]["check"],
            "not_applicable_at_8_bits"
        );
        assert!(result["checks"].get("gain_matches_design").is_none());
        assert_eq!(result["checks"]["no_clipping"], true);
        assert_eq!(result["checks"]["usb_delivery_clean"], true);
    }

    #[test]
    fn live_change_hands_over_without_a_click() {
        for rate in [48_000, 192_000] {
            let mut transport = simulated(rate, 24, 3, SampleEncoding::SignedInt);
            let result = live_change(&mut transport, &request(rate));
            assert_eq!(
                result["status"], "passed_usb",
                "{rate}: {:#}",
                result["checks"]
            );
            assert_eq!(result["handovers"], 11);
            assert_eq!(result["bands"], 32);
            assert!(result["worst_excess_db"].as_f64().unwrap() <= 6.0);
        }
    }

    #[test]
    fn the_click_measure_catches_a_step() {
        let rate = 48_000;
        let interval = u64::from(rate) / 4;
        // A quiet low tone with a step at the hand-over, then filtered as
        // the case filters it.
        let samples: Vec<f64> = (0..rate as usize)
            .map(|n| {
                let tone = 0.006 * (TAU * 55.0 * n as f64 / f64::from(rate)).sin();
                if n >= interval as usize {
                    tone + 0.003
                } else {
                    tone
                }
            })
            .collect();
        let high = above_two_khz(&samples, rate).unwrap();
        let (excess, _) = click_windows(&high, &[interval], interval, rate);
        assert!(excess > 20.0, "excess {excess} dB");
    }

    #[test]
    fn bypass_restores_the_input_bit_for_bit() {
        for (bits, sub, encoding) in [
            (16, 2, SampleEncoding::SignedInt),
            (32, 4, SampleEncoding::Float32),
        ] {
            let mut transport = simulated(44_100, bits, sub, encoding);
            let result = bypass(&mut transport, &request(44_100));
            assert_eq!(result["status"], "passed_usb", "{:#}", result["checks"]);
            assert!(result["bit_exact_frames_after_fade"].as_u64().unwrap() > 20_000);
        }
    }

    #[test]
    fn candidates_take_one_deepest_pcm_format_per_rate_from_the_record() {
        let format = |encoding: &str, rate: u32, channels: u16, bits: u8, sub: u8| {
            json!({"encoding": encoding, "sample_rate": rate, "channels": channels,
                   "valid_bits": bits, "subslot_bytes": sub})
        };
        let rows = [
            (request(48_000), format("Pcm", 48_000, 2, 16, 2)),
            (
                StreamRequest::pcm(48_000, 2, 24),
                format("Pcm", 48_000, 2, 24, 3),
            ),
            (request(44_100), format("Pcm", 44_100, 2, 24, 3)),
            (request(96_000), format("DoP", 96_000, 2, 24, 3)),
            (request(192_000), format("Pcm", 192_000, 8, 24, 3)),
            // Below 32 kHz: headphone correction refuses it (Codex review).
            (request(24_000), format("Pcm", 24_000, 2, 24, 3)),
        ];
        let passed: Vec<(StreamRequest, &Value)> = rows.iter().map(|(r, f)| (*r, f)).collect();
        let chosen = candidates(&passed);
        assert_eq!(
            chosen,
            vec![request(44_100), StreamRequest::pcm(48_000, 2, 24)]
        );
    }

    #[test]
    fn wire_samples_round_trip_for_every_pcm_layout() {
        for (bits, sub, encoding) in [
            (16, 2, SampleEncoding::SignedInt),
            (24, 3, SampleEncoding::SignedInt),
            (24, 4, SampleEncoding::SignedInt),
            (32, 4, SampleEncoding::SignedInt),
            (8, 1, SampleEncoding::Unsigned8),
            (32, 4, SampleEncoding::Float32),
        ] {
            let format = PcmFormat::new(48_000, 2, bits, sub, encoding).unwrap();
            for value in [0.0, 0.25, -0.5, 0.0123] {
                let mut bytes = Vec::new();
                encode(value, format, &mut bytes);
                assert_eq!(bytes.len(), sub as usize);
                let back = decode(&bytes, format);
                let lsb = 1.0 / 2f64.powi(i32::from(bits) - 1);
                assert!(
                    (back - value).abs() <= lsb,
                    "{bits}/{sub} {value} -> {back}"
                );
            }
        }
    }

    #[test]
    fn the_bundled_profiles_build_at_every_standard_rate() {
        for rate in [32_000, 44_100, 48_000, 96_000, 192_000, 384_000, 768_000] {
            let format = PcmFormat::new(rate, 2, 24, 3, SampleEncoding::SignedInt).unwrap();
            processor(&correction_and_import().unwrap(), format).unwrap();
            for sign in [1.0, -1.0] {
                let eq = processor(&thirty_two_bands(sign).unwrap(), format).unwrap();
                assert_eq!(eq.bands().len(), 32);
            }
        }
    }

    #[test]
    fn the_imported_file_uses_the_forms_autoeq_does_not() {
        let eq = ParametricEq::from_equalizer_apo(IMPORTED, None).unwrap();
        assert_eq!(eq.bands.len(), 5);
        assert!(eq.bands[0].corner_frequency && eq.bands[0].slope.is_some());
        assert!(eq.bands[1].bandwidth_octaves.is_some());
        assert!(!eq.bands[3].enabled);
    }
}
