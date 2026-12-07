//! Passage Profiles on the JNI surface of `dev.usbdac.internal.Native`.
//!
//! The public Kotlin package is `dev.passage.profiles`; the native entry points
//! stay on the existing class so there is one `.so` and one R8 keep rule. The
//! contract is section 15 of `docs/API.md`.
//!
//! Handles are opaque ids, as everywhere in this library. Errors are
//! `IllegalStateException("usbdac:<code>: <message>")`; the Kotlin wrapper maps
//! them to `ProfileException`.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use jni::errors::ThrowRuntimeExAndDefault;
use jni::objects::{JByteBuffer, JObject, JString};
use jni::{jni_mangle, jni_sig, jni_str, Env, EnvUnowned};
use once_cell::sync::Lazy;
use parking_lot::Mutex;
use serde_json::{json, Value};
use usbdac_profiles::{
    Catalog, Error as ProfileError, ParametricEq, PassageProfile, PcmFormat, ProfileCurve,
    ProfileProcessor, SampleEncoding, Stage,
};

enum Failure {
    Profile(ProfileError),
    Json(serde_json::Error),
    Bad(String),
    Jni(jni::errors::Error),
}

impl From<ProfileError> for Failure {
    fn from(error: ProfileError) -> Self {
        Self::Profile(error)
    }
}

impl From<serde_json::Error> for Failure {
    fn from(error: serde_json::Error) -> Self {
        Self::Json(error)
    }
}

impl From<jni::errors::Error> for Failure {
    fn from(error: jni::errors::Error) -> Self {
        Self::Jni(error)
    }
}

type Outcome<T> = Result<T, Failure>;

fn bad(message: impl Into<String>) -> Failure {
    Failure::Bad(message.into())
}

fn profile_code(error: &ProfileError) -> &'static str {
    match error {
        ProfileError::InvalidConfig(_) => "invalid_profile",
        ProfileError::UnsupportedStage(_) => "unsupported_stage",
        ProfileError::ProfileNotFound(_) => "profile_not_found",
        ProfileError::UnsupportedFormat(_) => "unsupported_format",
        ProfileError::UnsupportedChannelCount(_) => "unsupported_channels",
        ProfileError::CatalogCorrupt(_) => "catalog_corrupt",
    }
}

fn run<'l, T: Default>(
    env: &mut EnvUnowned<'l>,
    body: impl FnOnce(&mut Env<'l>) -> Outcome<T>,
) -> T {
    env.with_env(|env| -> jni::errors::Result<T> {
        match body(env) {
            Ok(value) => Ok(value),
            Err(Failure::Jni(error)) => Err(error),
            Err(Failure::Profile(error)) => {
                crate::throw(env, profile_code(&error), &error.to_string())?;
                Err(jni::errors::Error::JavaException)
            }
            Err(Failure::Json(error)) => {
                crate::throw(env, "invalid_argument", &format!("malformed JSON: {error}"))?;
                Err(jni::errors::Error::JavaException)
            }
            Err(Failure::Bad(message)) => {
                crate::throw(env, "invalid_argument", &message)?;
                Err(jni::errors::Error::JavaException)
            }
        }
    })
    .resolve::<ThrowRuntimeExAndDefault>()
}

static NEXT_HANDLE: AtomicU64 = AtomicU64::new(1);
static PROCESSORS: Lazy<Mutex<HashMap<u64, Arc<Mutex<ProfileProcessor>>>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));

fn reserve_handle() -> Outcome<u64> {
    let id = NEXT_HANDLE.fetch_add(1, Ordering::Relaxed);
    if id == 0 {
        return Err(bad("Passage Profiles handle namespace exhausted"));
    }
    Ok(id)
}

fn processor(handle: i64) -> Outcome<Arc<Mutex<ProfileProcessor>>> {
    let id =
        u64::try_from(handle).map_err(|_| bad(format!("profile handle {handle} is not open")))?;
    PROCESSORS
        .lock()
        .get(&id)
        .cloned()
        .ok_or_else(|| bad(format!("profile handle {handle} is not open")))
}

fn summary_json(profile: &usbdac_profiles::CorrectionProfile<'_>) -> Value {
    let summary = profile.summary;
    json!({
        "id": summary.id,
        "name": summary.name,
        "source": summary.source,
        "rig": summary.rig,
        "kind": summary.kind.code(),
        "preampDb": summary.preamp_db,
        "filterCount": summary.filter_count,
        "designRateHz": summary.design_rate_hz,
        "peakGainDb": summary.max_gain_db,
    })
}

fn curve_json(curve: &ProfileCurve) -> Value {
    json!({
        "frequencies": curve.frequencies_hz,
        "magnitudeDb": curve.magnitude_db,
        "outputDb": curve.output_db,
        "effectivePreampDb": curve.effective_preamp_db,
        "peakGainDb": curve.max_gain_db,
    })
}

fn format_from_json(text: &str) -> Outcome<PcmFormat> {
    let value: Value = serde_json::from_str(text)?;
    let field = |name: &str| {
        value
            .get(name)
            .and_then(Value::as_u64)
            .ok_or_else(|| bad(format!("format.{name} must be a non-negative integer")))
    };
    let samples = field("sampleRate")?;
    let channels = field("channels")?;
    let valid_bits = field("validBits")?;
    let subslot_bytes = field("subslotBytes")?;
    let encoding = match value.get("encoding").and_then(Value::as_str) {
        Some("pcm") => SampleEncoding::SignedInt,
        Some("pcm_u8") => SampleEncoding::Unsigned8,
        Some("pcm_float32") => SampleEncoding::Float32,
        Some(other) => {
            return Err(bad(format!(
                "encoding {other} cannot carry a profile; DoP and native DSD need an explicit DSD-to-PCM conversion"
            )))
        }
        None => return Err(bad("format.encoding is missing")),
    };
    PcmFormat::new(
        u32::try_from(samples).map_err(|_| bad("sampleRate is too large"))?,
        u8::try_from(channels).map_err(|_| bad("channels is too large"))?,
        u8::try_from(valid_bits).map_err(|_| bad("validBits is too large"))?,
        u8::try_from(subslot_bytes).map_err(|_| bad("subslotBytes is too large"))?,
        encoding,
    )
    .map_err(Into::into)
}

fn stats_json(processor: &ProfileProcessor) -> Value {
    json!({
        "effectivePreampDb": processor.effective_preamp_db(),
        "peakGainDb": processor.max_gain_db(),
        "bassBoostDb": processor.bass_boost_db(),
        "trebleBoostDb": processor.treble_boost_db(),
        "requestedMaxGainDb": processor.requested_max_gain_db(),
        "customized": processor.customized(),
        "clampedBands": processor.clamped_bands(),
        "clippedSamples": processor.clipped_samples(),
        "invalidSamples": processor.invalid_samples(),
        "addedLatencyFrames": processor.added_latency_frames(),
        "crossfading": processor.is_crossfading(),
        "stages": processor.stages().iter().map(|stage| json!({
            "kind": stage.kind,
            "profileId": stage.profile_id,
            "name": stage.name,
            "label": stage.label,
            "customized": stage.customized,
        })).collect::<Vec<_>>(),
    })
}

fn write_json<'l>(env: &mut Env<'l>, value: Value) -> Outcome<JString<'l>> {
    let text = value.to_string();
    Ok(JString::from_str(env, text)?)
}

fn require_writable(env: &mut Env<'_>, buffer: &JByteBuffer<'_>) -> Outcome<()> {
    if env
        .call_method(buffer, jni_str!("isReadOnly"), jni_sig!("()Z"), &[])?
        .z()?
    {
        return Err(bad("the output buffer is read-only"));
    }
    Ok(())
}

// ---- Catalogue --------------------------------------------------------------------------------

#[jni_mangle("dev.usbdac.internal.Native")]
pub fn profiles_catalog_version<'l>(mut env: EnvUnowned<'l>, _class: JObject<'l>) -> JString<'l> {
    run(&mut env, |env| {
        Ok(JString::from_str(env, Catalog::embedded().version())?)
    })
}

#[jni_mangle("dev.usbdac.internal.Native")]
pub fn profiles_catalog_count<'l>(mut env: EnvUnowned<'l>, _class: JObject<'l>) -> i32 {
    run(&mut env, |_env| {
        Ok(Catalog::embedded().profile_count() as i32)
    })
}

#[jni_mangle("dev.usbdac.internal.Native")]
pub fn profiles_search<'l>(
    mut env: EnvUnowned<'l>,
    _class: JObject<'l>,
    query: JString<'l>,
    limit: i32,
) -> JString<'l> {
    run(&mut env, |env| {
        let query = if query.is_null() {
            return Err(bad("the search query is null"));
        } else {
            query.try_to_string(env)?
        };
        let limit = usize::try_from(limit).unwrap_or(0);
        let results = Catalog::embedded().search(&query, limit);
        write_json(
            env,
            Value::Array(
                results
                    .iter()
                    .map(|summary| {
                        json!({
                            "id": summary.id,
                            "name": summary.name,
                            "source": summary.source,
                            "rig": summary.rig,
                            "kind": summary.kind.code(),
                            "preampDb": summary.preamp_db,
                            "filterCount": summary.filter_count,
                            "designRateHz": summary.design_rate_hz,
                            "peakGainDb": summary.max_gain_db,
                        })
                    })
                    .collect(),
            ),
        )
    })
}

#[jni_mangle("dev.usbdac.internal.Native")]
pub fn profiles_browse<'l>(
    mut env: EnvUnowned<'l>,
    _class: JObject<'l>,
    offset: i32,
    limit: i32,
) -> JString<'l> {
    run(&mut env, |env| {
        let offset = usize::try_from(offset).unwrap_or(0);
        let limit = usize::try_from(limit).unwrap_or(0);
        let results = Catalog::embedded().browse(offset, limit);
        write_json(
            env,
            Value::Array(
                results
                    .iter()
                    .map(|summary| {
                        json!({
                            "id": summary.id,
                            "name": summary.name,
                            "source": summary.source,
                            "rig": summary.rig,
                            "kind": summary.kind.code(),
                            "preampDb": summary.preamp_db,
                            "filterCount": summary.filter_count,
                            "designRateHz": summary.design_rate_hz,
                            "peakGainDb": summary.max_gain_db,
                        })
                    })
                    .collect(),
            ),
        )
    })
}

#[jni_mangle("dev.usbdac.internal.Native")]
pub fn profiles_correction<'l>(
    mut env: EnvUnowned<'l>,
    _class: JObject<'l>,
    id: JString<'l>,
) -> JObject<'l> {
    run(&mut env, |env| {
        if id.is_null() {
            return Err(bad("the profile id is null"));
        }
        let id = id.try_to_string(env)?;
        match Catalog::embedded().correction(&id) {
            Some(profile) => Ok(JObject::from(JString::from_str(
                env,
                summary_json(&profile).to_string(),
            )?)),
            None => Ok(JObject::null()),
        }
    })
}

// ---- Profiles and processors ------------------------------------------------------------------

#[jni_mangle("dev.usbdac.internal.Native")]
pub fn profiles_profile_template<'l>(mut env: EnvUnowned<'l>, _class: JObject<'l>) -> JString<'l> {
    run(&mut env, |env| {
        Ok(JString::from_str(
            env,
            PassageProfile::default().to_json()?.as_str(),
        )?)
    })
}

#[jni_mangle("dev.usbdac.internal.Native")]
pub fn profiles_profile_parse<'l>(
    mut env: EnvUnowned<'l>,
    _class: JObject<'l>,
    profile_json: JString<'l>,
) -> JString<'l> {
    run(&mut env, |env| {
        if profile_json.is_null() {
            return Err(bad("the profile JSON is null"));
        }
        let text = profile_json.try_to_string(env)?;
        let profile = PassageProfile::from_json(&text)?;
        Ok(JString::from_str(env, profile.to_json()?.as_str())?)
    })
}

#[jni_mangle("dev.usbdac.internal.Native")]
pub fn profiles_curve<'l>(
    mut env: EnvUnowned<'l>,
    _class: JObject<'l>,
    profile_json: JString<'l>,
    sample_rate: i32,
    points: i32,
) -> JString<'l> {
    run(&mut env, |env| {
        if profile_json.is_null() {
            return Err(bad("the profile JSON is null"));
        }
        let profile = PassageProfile::from_json(&profile_json.try_to_string(env)?)?;
        let rate = u32::try_from(sample_rate).map_err(|_| bad("sample rate must be positive"))?;
        let format = PcmFormat::new(rate, 2, 16, 2, SampleEncoding::SignedInt)?;
        let processor = ProfileProcessor::new(Catalog::embedded(), &profile, format)?;
        let curve = processor.curve(usize::try_from(points).unwrap_or(128));
        write_json(env, curve_json(&curve))
    })
}

#[jni_mangle("dev.usbdac.internal.Native")]
pub fn profiles_processor_create<'l>(
    mut env: EnvUnowned<'l>,
    _class: JObject<'l>,
    format_json: JString<'l>,
    profile_json: JString<'l>,
) -> i64 {
    run(&mut env, |env| {
        if format_json.is_null() || profile_json.is_null() {
            return Err(bad("format or profile JSON is null"));
        }
        let format = format_from_json(&format_json.try_to_string(env)?)?;
        let profile = PassageProfile::from_json(&profile_json.try_to_string(env)?)?;
        let processor = ProfileProcessor::new(Catalog::embedded(), &profile, format)?;
        let handle = reserve_handle()?;
        PROCESSORS
            .lock()
            .insert(handle, Arc::new(Mutex::new(processor)));
        Ok(handle as i64)
    })
}

#[jni_mangle("dev.usbdac.internal.Native")]
pub fn profiles_processor_process<'l>(
    mut env: EnvUnowned<'l>,
    _class: JObject<'l>,
    handle: i64,
    buffer: JByteBuffer<'l>,
    offset: i32,
    count: i32,
) -> i32 {
    run(&mut env, |env| {
        let processor = processor(handle)?;
        if buffer.is_null() {
            return Err(bad("the PCM buffer is null"));
        }
        let offset = usize::try_from(offset).map_err(|_| bad("offset must not be negative"))?;
        let count = usize::try_from(count).map_err(|_| bad("count must not be negative"))?;
        if count == 0 {
            return Ok(0);
        }
        let capacity = env
            .get_direct_buffer_capacity(&buffer)
            .map_err(|_| bad("the PCM buffer is not a direct ByteBuffer"))?;
        if offset.checked_add(count).is_none_or(|end| end > capacity) {
            return Err(bad("PCM offset + count exceeds the buffer capacity"));
        }
        require_writable(env, &buffer)?;
        let base = env
            .get_direct_buffer_address(&buffer)
            .map_err(|_| bad("the PCM buffer is not a direct ByteBuffer"))?;
        // SAFETY: the range was checked against the direct buffer capacity.
        let bytes = unsafe { std::slice::from_raw_parts_mut(base.add(offset), count) };
        let processed = processor.lock().process(bytes);
        i32::try_from(processed).map_err(|_| bad("processed byte count is too large"))
    })
}

#[jni_mangle("dev.usbdac.internal.Native")]
pub fn profiles_processor_reset<'l>(mut env: EnvUnowned<'l>, _class: JObject<'l>, handle: i64) {
    run(&mut env, |_env| {
        processor(handle)?.lock().reset();
        Ok(())
    })
}

#[jni_mangle("dev.usbdac.internal.Native")]
pub fn profiles_processor_stats<'l>(
    mut env: EnvUnowned<'l>,
    _class: JObject<'l>,
    handle: i64,
) -> JString<'l> {
    run(&mut env, |env| {
        let stats = stats_json(&processor(handle)?.lock());
        write_json(env, stats)
    })
}

#[jni_mangle("dev.usbdac.internal.Native")]
pub fn profiles_processor_curve<'l>(
    mut env: EnvUnowned<'l>,
    _class: JObject<'l>,
    handle: i64,
    points: i32,
) -> JString<'l> {
    run(&mut env, |env| {
        let processor = processor(handle)?;
        let curve = processor
            .lock()
            .curve(usize::try_from(points).unwrap_or(128));
        write_json(env, curve_json(&curve))
    })
}

#[jni_mangle("dev.usbdac.internal.Native")]
pub fn profiles_processor_close<'l>(mut env: EnvUnowned<'l>, _class: JObject<'l>, handle: i64) {
    run(&mut env, |_env| {
        let id = u64::try_from(handle).map_err(|_| bad("profile handle is not open"))?;
        PROCESSORS
            .lock()
            .remove(&id)
            .map(|_| ())
            .ok_or_else(|| bad(format!("profile handle {handle} is not open")))
    })
}

#[jni_mangle("dev.usbdac.internal.Native")]
pub fn profiles_import_equalizer_apo<'l>(
    mut env: EnvUnowned<'l>,
    _class: JObject<'l>,
    text: JString<'l>,
    name: JString<'l>,
) -> JString<'l> {
    run(&mut env, |env| {
        if text.is_null() {
            return Err(bad("the Equalizer APO text is null"));
        }
        let text = text.try_to_string(env)?;
        let name = if name.is_null() {
            None
        } else {
            Some(name.try_to_string(env)?)
        };
        let stage = Stage::ParametricEq(ParametricEq::from_equalizer_apo(&text, name)?);
        write_json(env, serde_json::to_value(stage)?)
    })
}

/// Hands the processor `next` to the playing processor `handle` with a
/// crossfade (`fade_frames < 0` uses the 20 ms default). On success `next`'s
/// handle is closed: the playing processor owns it now. A format mismatch or
/// a `next` still in use by another call leaves both handles open.
#[jni_mangle("dev.usbdac.internal.Native")]
pub fn profiles_processor_crossfade<'l>(
    mut env: EnvUnowned<'l>,
    _class: JObject<'l>,
    handle: i64,
    next: i64,
    fade_frames: i32,
) {
    run(&mut env, |_env| {
        if handle == next {
            return Err(bad("a processor cannot cross-fade to itself"));
        }
        let target = processor(handle)?;
        let incoming = processor(next)?;
        // One lock at a time, so two hand-overs in opposite directions
        // cannot deadlock.
        let incoming_format = incoming.lock().format();
        let target_format = target.lock().format();
        if incoming_format != target_format {
            return Err(ProfileError::UnsupportedFormat(
                "a crossfade needs both profiles at the same PCM format".to_string(),
            )
            .into());
        }
        let id = u64::try_from(next).map_err(|_| bad("profile handle is not open"))?;
        drop(incoming);
        let next_processor = {
            // Under the registry lock nobody can take a new reference, so the
            // count decides: remove only a processor no call is using.
            let mut registry = PROCESSORS.lock();
            let entry = registry
                .get(&id)
                .ok_or_else(|| bad(format!("profile handle {next} is not open")))?;
            if Arc::strong_count(entry) > 1 {
                return Err(bad(format!("profile handle {next} is in use")));
            }
            let removed = registry.remove(&id).expect("checked above");
            Arc::try_unwrap(removed)
                .map_err(|_| bad(format!("profile handle {next} is in use")))?
                .into_inner()
        };
        let mut target = target.lock();
        let frames =
            u32::try_from(fade_frames).unwrap_or_else(|_| target.default_crossfade_frames());
        target.crossfade_to(next_processor, frames)?;
        Ok(())
    })
}
