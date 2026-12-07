//! JNI bindings for `usbdac-core`: `libusbdac.so`.
//!
//! The Java/Kotlin side is the object `dev.usbdac.internal.Native`; each
//! `external fun` below has the Rust function of the same name in
//! `snake_case`. Declare them `@JvmStatic`. Handles are opaque `Long` ids into
//! a registry, never pointers. Failures are `IllegalStateException`s whose
//! message starts with `usbdac:<code>: `; see `docs/API.md` for the codes, the
//! JSON schemas and the event type codes.
//!
//! Everything that talks to the DAC (`dacOpen`, `dacNegotiate`, `streamOpen`,
//! the volume calls, closing) blocks for tens to hundreds of milliseconds:
//! call them off the main thread. `streamWrite` and the cheap getters never
//! block.

mod aaudio;
mod capture;
mod capture_json;
mod convert;
mod dsd_pcm;
mod json;
mod listener;
mod pioneer;
mod playback;
mod profiles;
mod registry;
mod routing;
mod scarlett;
#[cfg(feature = "validator")]
mod validator;

use jni::errors::ThrowRuntimeExAndDefault;
use jni::objects::{JByteArray, JByteBuffer, JObject, JString};
use jni::strings::JNIString;
use jni::{jni_mangle, jni_str, Env, EnvUnowned};
use listener::JavaListener;
use once_cell::sync::Lazy;
use parking_lot::Mutex;
use registry::DacEntry;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;
use usbdac_core::{Dac, DacListener, Error};

struct PlayerOriginalOwnerState {
    revoked: bool,
    in_flight: usize,
    finalizing: bool,
}
struct PlayerOriginalOwner {
    id: u64,
    state: Mutex<PlayerOriginalOwnerState>,
}
static PLAYER_ORIGINAL_OWNERS: Lazy<Mutex<HashMap<u64, Arc<PlayerOriginalOwner>>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));
struct PlayerOriginalLease(Arc<PlayerOriginalOwner>);
fn finish_player_original_owner(owner: &Arc<PlayerOriginalOwner>) {
    Dac::revoke_player_original_owner(owner.id);
    let mut owners = PLAYER_ORIGINAL_OWNERS.lock();
    if owners
        .get(&owner.id)
        .is_some_and(|current| Arc::ptr_eq(current, owner))
    {
        owners.remove(&owner.id);
    }
}
impl Drop for PlayerOriginalLease {
    fn drop(&mut self) {
        let finish = {
            let mut state = self.0.state.lock();
            state.in_flight -= 1;
            if state.revoked && state.in_flight == 0 && !state.finalizing {
                state.finalizing = true;
                true
            } else {
                false
            }
        };
        if finish {
            finish_player_original_owner(&self.0);
        }
    }
}
fn player_original_lease(owner: u64) -> Outcome<PlayerOriginalLease> {
    let owners = PLAYER_ORIGINAL_OWNERS.lock();
    let entry = owners
        .get(&owner)
        .cloned()
        .ok_or_else(|| Failure::Bad("stale Player original owner".into()))?;
    {
        let mut state = entry.state.lock();
        if state.revoked {
            return Err(Failure::Bad("revoked Player original owner".into()));
        }
        state.in_flight = state
            .in_flight
            .checked_add(1)
            .ok_or_else(|| Failure::Bad("Player owner operation capacity exceeded".into()))?;
    }
    Ok(PlayerOriginalLease(entry))
}

#[jni_mangle("dev.usbdac.internal.Native")]
pub fn player_original_owner_create<'l>(mut env: EnvUnowned<'l>, _class: JObject<'l>) -> i64 {
    run(&mut env, |_env| {
        let mut owners = PLAYER_ORIGINAL_OWNERS.lock();
        if owners.len() >= 256 {
            return Err(Failure::Bad(
                "Player original owner capacity exceeded".into(),
            ));
        }
        let [id] = registry::reserve_ids()?;
        let value = id.value();
        owners.insert(
            value,
            Arc::new(PlayerOriginalOwner {
                id: value,
                state: Mutex::new(PlayerOriginalOwnerState {
                    revoked: false,
                    in_flight: 0,
                    finalizing: false,
                }),
            }),
        );
        Ok(value as i64)
    })
}

#[jni_mangle("dev.usbdac.internal.Native")]
pub fn player_original_owner_release<'l>(mut env: EnvUnowned<'l>, _class: JObject<'l>, owner: i64) {
    run(&mut env, |_env| {
        let value = u64::try_from(owner)
            .map_err(|_| Failure::Bad("invalid Player original owner".into()))?;
        let entry = PLAYER_ORIGINAL_OWNERS
            .lock()
            .get(&value)
            .cloned()
            .ok_or_else(|| Failure::Bad("stale Player original owner".into()))?;
        let finish = {
            let mut state = entry.state.lock();
            state.revoked = true;
            if state.in_flight == 0 && !state.finalizing {
                state.finalizing = true;
                true
            } else {
                false
            }
        };
        if finish {
            finish_player_original_owner(&entry);
        }
        Ok(())
    })
}

#[jni_mangle("dev.usbdac.internal.Native")]
pub fn player_original_owner_retired<'l>(
    mut env: EnvUnowned<'l>,
    _class: JObject<'l>,
    owner: i64,
) -> bool {
    run(&mut env, |_env| {
        let value = u64::try_from(owner)
            .map_err(|_| Failure::Bad("invalid Player original owner".into()))?;
        Ok(!PLAYER_ORIGINAL_OWNERS.lock().contains_key(&value))
    })
}

/// What went wrong inside a native call.
#[cfg_attr(test, derive(Debug))]
enum Failure {
    Dac(Error),
    Bad(String),
    Jni(jni::errors::Error),
}

impl From<Error> for Failure {
    fn from(error: Error) -> Self {
        Failure::Dac(error)
    }
}

impl From<jni::errors::Error> for Failure {
    fn from(error: jni::errors::Error) -> Self {
        Failure::Jni(error)
    }
}

impl From<json::BadRequest> for Failure {
    fn from(error: json::BadRequest) -> Self {
        Failure::Bad(error.0)
    }
}

type Outcome<T> = Result<T, Failure>;

/// Throws `IllegalStateException("usbdac:<code>: <message>")`.
fn throw(env: &mut Env<'_>, code: &str, message: &str) -> jni::errors::Result<()> {
    env.throw_new(
        jni_str!("java/lang/IllegalStateException"),
        JNIString::new(format!("usbdac:{code}: {message}")),
    )
}

/// Runs a native method body: a failure becomes the documented exception and
/// the type's default value is returned to Java.
fn run<'l, T: Default>(
    env: &mut EnvUnowned<'l>,
    body: impl FnOnce(&mut Env<'l>) -> Outcome<T>,
) -> T {
    env.with_env(|env| -> jni::errors::Result<T> {
        match body(env) {
            Ok(value) => Ok(value),
            Err(Failure::Dac(error)) => {
                throw(env, error.code(), &error.message())?;
                Err(jni::errors::Error::JavaException)
            }
            Err(Failure::Bad(message)) => {
                throw(env, "invalid_argument", &message)?;
                Err(jni::errors::Error::JavaException)
            }
            Err(Failure::Jni(error)) => Err(error),
        }
    })
    .resolve::<ThrowRuntimeExAndDefault>()
}

fn string_of(env: &Env<'_>, text: &JString<'_>) -> Outcome<String> {
    if text.is_null() {
        return Err(Failure::Bad("a required string argument is null".into()));
    }
    Ok(text.try_to_string(env)?)
}

fn optional_string_of(env: &Env<'_>, text: &JString<'_>) -> Outcome<Option<String>> {
    if text.is_null() {
        return Ok(None);
    }
    Ok(Some(text.try_to_string(env)?))
}

fn java_string<'l>(env: &mut Env<'l>, value: &Value) -> Outcome<JString<'l>> {
    Ok(JString::from_str(env, value.to_string())?)
}

fn listener_of(env: &Env<'_>, target: &JObject<'_>) -> Outcome<Option<Arc<dyn DacListener>>> {
    if target.is_null() {
        return Ok(None);
    }
    let global = env.new_global_ref(target)?;
    Ok(Some(Arc::new(JavaListener::new(global))))
}

/// Rank positive rate candidates using the same policy as USB negotiation.
#[jni_mangle("dev.usbdac.internal.NativeRateRanking")]
pub fn rank<'l>(
    mut env: EnvUnowned<'l>,
    _class: JObject<'l>,
    requested: i32,
    values: JString<'l>,
) -> JString<'l> {
    run(&mut env, |env| {
        if requested <= 0 {
            return Err(Failure::Bad("requested rate must be positive".into()));
        }
        let input = string_of(env, &values)?;
        let mut rates: Vec<u32> = serde_json::from_str(&input)
            .map_err(|_| Failure::Bad("rates must be a JSON array of positive integers".into()))?;
        if rates.len() > 8192
            || rates.contains(&0)
            || rates.iter().any(|&rate| rate > i32::MAX as u32)
        {
            return Err(Failure::Bad("rate candidates out of range".into()));
        }
        usbdac_core::rank_sample_rates(&mut rates, requested as u32);
        Ok(JString::from_str(
            env,
            serde_json::to_string(&rates).expect("rate array serialization"),
        )?)
    })
}

/// Compare synthetic PCM descriptor admission with the production core predicates.
#[jni_mangle("dev.usbdac.internal.NativeRateRanking")]
pub fn pcm_admission<'l>(
    mut env: EnvUnowned<'l>,
    _class: JObject<'l>,
    values: JString<'l>,
) -> JString<'l> {
    run(&mut env, |env| {
        let values: Vec<u32> = serde_json::from_str(&string_of(env, &values)?)
            .map_err(|_| Failure::Bad("invalid PCM admission input".into()))?;
        Ok(JString::from_str(
            env,
            if usbdac_core::pcm_admission_probe(&values) {
                "true"
            } else {
                "false"
            },
        )?)
    })
}

// ---- library --------------------------------------------------------------

/// The library version, `"<major>.<minor>.<patch>"`.
#[jni_mangle("dev.usbdac.internal.Native")]
pub fn version<'l>(mut env: EnvUnowned<'l>, _class: JObject<'l>) -> JString<'l> {
    run(&mut env, |env| {
        Ok(JString::from_str(env, env!("CARGO_PKG_VERSION"))?)
    })
}

/// Read-only BADD proof before interface claims and native registration.
#[jni_mangle("dev.usbdac.internal.Native")]
pub fn badd_descriptor_witness<'l>(
    mut env: EnvUnowned<'l>,
    _class: JObject<'l>,
    fd: i32,
    active_id: i32,
    snapshot: JByteArray<'l>,
) -> i32 {
    run(&mut env, |env| {
        if !(1..=255).contains(&active_id) {
            return Ok(0);
        }
        let len = snapshot.len(env)?;
        if !(9..=16384).contains(&len) {
            return Ok(0);
        }
        let mut bytes = vec![0i8; len];
        snapshot.get_region(env, 0, &mut bytes)?;
        let raw: Vec<u8> = bytes.into_iter().map(|b| b as u8).collect();
        Ok(i32::from(
            usbdac_core::try_badd_descriptor_witness(fd, active_id as u8, &raw).unwrap_or(0),
        ))
    })
}

/// The kernel driver bound to USB interface `interface` on the usbfs `fd`
/// (`USBDEVFS_GETDRIVER`): `"driver:<name>"`, `"none"` when no driver is bound,
/// or `"error:<reason>"` when the request failed or was refused. Never throws.
/// The Kotlin hand-back takes an interface it did not claim only when this
/// names `snd-usb-audio`.
#[jni_mangle("dev.usbdac.internal.Native")]
pub fn usb_interface_driver<'l>(
    mut env: EnvUnowned<'l>,
    _class: JObject<'l>,
    fd: i32,
    interface: i32,
) -> JString<'l> {
    run(&mut env, |env| {
        Ok(JString::from_str(
            env,
            interface_driver_wire(fd, interface),
        )?)
    })
}

fn interface_driver_wire(fd: i32, interface: i32) -> String {
    let Ok(interface) = u8::try_from(interface) else {
        return "error:interface number out of range".into();
    };
    match usbdac_core::usbfs_interface_driver(fd, interface) {
        Ok(Some(name)) => format!("driver:{name}"),
        Ok(None) => "none".into(),
        Err(error) => format!("error:{error}"),
    }
}

/// Routes the library's logging to logcat (tag `usbdac`). `level` is 0 off,
/// 1 error, 2 warn, 3 info, 4 debug, 5 trace. Safe to call again to change the
/// level. A no-op off Android.
#[jni_mangle("dev.usbdac.internal.Native")]
pub fn set_log_level<'l>(mut env: EnvUnowned<'l>, _class: JObject<'l>, level: i32) {
    run(&mut env, |_env| {
        init_logging(level);
        Ok(())
    })
}

fn level_filter(level: i32) -> log::LevelFilter {
    match level {
        i32::MIN..=0 => log::LevelFilter::Off,
        1 => log::LevelFilter::Error,
        2 => log::LevelFilter::Warn,
        3 => log::LevelFilter::Info,
        4 => log::LevelFilter::Debug,
        _ => log::LevelFilter::Trace,
    }
}

#[cfg(target_os = "android")]
fn init_logging(level: i32) {
    let filter = level_filter(level);
    android_logger::init_once(
        android_logger::Config::default()
            .with_max_level(log::LevelFilter::Trace)
            .with_tag("usbdac"),
    );
    log::set_max_level(filter);
}

#[cfg(not(target_os = "android"))]
fn init_logging(level: i32) {
    log::set_max_level(level_filter(level));
}

// ---- DAC ------------------------------------------------------------------

/// Read-only exact vendor PCM proof before Android detaches its dedicated interface.
#[jni_mangle("dev.usbdac.internal.Native")]
pub fn dac_vendor_pcm_preflight<'l>(
    mut env: EnvUnowned<'l>,
    _class: JObject<'l>,
    fd: i32,
    device_info_json: JString<'l>,
) -> JString<'l> {
    run(&mut env, |env| {
        let info = json::parse_device_info(&string_of(env, &device_info_json)?)?;
        let profile = Dac::vendor_pcm_preflight(fd, &info)?;
        java_string(
            env,
            &serde_json::json!(profile.map(|(configuration, interface)| serde_json::json!({
                "configuration_id": configuration, "interface_id": interface,
            }))),
        )
    })
}

/// Read-only exact vendor PCM configuration and complete interface ownership proof.
#[jni_mangle("dev.usbdac.internal.Native")]
pub fn dac_vendor_pcm_claims_preflight<'l>(
    mut env: EnvUnowned<'l>,
    _class: JObject<'l>,
    fd: i32,
    device_info_json: JString<'l>,
) -> JString<'l> {
    run(&mut env, |env| {
        let info = json::parse_device_info(&string_of(env, &device_info_json)?)?;
        let profile = Dac::vendor_pcm_claims_preflight(fd, &info)?;
        java_string(
            env,
            &serde_json::json!(
                profile.map(|(configuration, interfaces)| serde_json::json!({
                    "configuration_id": configuration, "interfaces": interfaces,
                }))
            ),
        )
    })
}

#[jni_mangle("dev.usbdac.internal.Native")]
pub fn dac_feedback_preflight<'l>(
    mut env: EnvUnowned<'l>,
    _class: JObject<'l>,
    fd: i32,
    device_info_json: JString<'l>,
) -> JString<'l> {
    run(&mut env, |env| {
        let info = json::parse_device_info(&string_of(env, &device_info_json)?)?;
        let (configuration_id, interfaces) = Dac::feedback_preflight(fd, &info)?;
        java_string(
            env,
            &serde_json::json!({"configuration_id": configuration_id, "interfaces": interfaces}),
        )
    })
}

/// Opens the DAC behind `fd`. `deviceInfoJson` and `configJson` (nullable) are
/// documented in `docs/API.md`. Returns the DAC handle.
#[jni_mangle("dev.usbdac.internal.Native")]
pub fn dac_open<'l>(
    mut env: EnvUnowned<'l>,
    _class: JObject<'l>,
    fd: i32,
    device_info_json: JString<'l>,
    config_json: JString<'l>,
) -> i64 {
    run(&mut env, |env| {
        let info = json::parse_device_info(&string_of(env, &device_info_json)?)?;
        let config = json::parse_config(optional_string_of(env, &config_json)?.as_deref())?;
        registry::reserve_then(|[id, retirement]| -> Outcome<i64> {
            let dac = Dac::open(fd, info, config)?;
            Ok(registry::insert_dac(id, DacEntry::new(dac, retirement)) as i64)
        })
    })
}

/// Player-only open: capture raw original controls before startup mutation.
#[jni_mangle("dev.usbdac.internal.Native")]
pub fn dac_open_player<'l>(
    mut env: EnvUnowned<'l>,
    _class: JObject<'l>,
    fd: i32,
    device_info_json: JString<'l>,
    config_json: JString<'l>,
    attachment_generation: i64,
    owner_id: i64,
    claim_snapshot: i64,
) -> i64 {
    run(&mut env, |env| {
        let generation = u64::try_from(attachment_generation)
            .ok()
            .filter(|value| *value > 0)
            .ok_or_else(|| Failure::Bad("invalid Player attachment generation".into()))?;
        let owner = u64::try_from(owner_id)
            .ok()
            .filter(|value| *value > 0)
            .ok_or_else(|| Failure::Bad("invalid Player original owner".into()))?;
        let _owner_lease = player_original_lease(owner)?;
        let claim = if claim_snapshot == 0 {
            None
        } else {
            Some(
                u64::try_from(claim_snapshot)
                    .ok()
                    .filter(|value| *value > 0)
                    .ok_or_else(|| Failure::Bad("invalid Player original claim".into()))?,
            )
        };
        let info = json::parse_device_info(&string_of(env, &device_info_json)?)?;
        let config = json::parse_config(optional_string_of(env, &config_json)?.as_deref())?;
        registry::reserve_then(|[id, retirement]| -> Outcome<i64> {
            let dac = Dac::open_player(fd, info, config, generation, owner, claim)?;
            Ok(registry::insert_dac(id, DacEntry::new(dac, retirement)) as i64)
        })
    })
}

fn player_original_args(owner: i64, snapshot: i64, generation: i64) -> Outcome<(u64, u64, u64)> {
    let positive = |value: i64| {
        u64::try_from(value)
            .ok()
            .filter(|value| *value > 0)
            .ok_or_else(|| Failure::Bad("invalid Player original control authority".into()))
    };
    let owner = positive(owner)?;
    Ok((owner, positive(snapshot)?, positive(generation)?))
}

#[jni_mangle("dev.usbdac.internal.Native")]
pub fn player_original_id<'l>(
    mut env: EnvUnowned<'l>,
    _class: JObject<'l>,
    dac: i64,
    owner: i64,
    generation: i64,
) -> i64 {
    run(&mut env, |_env| {
        let (owner, _, generation) = player_original_args(owner, 1, generation)?;
        let _owner_lease = player_original_lease(owner)?;
        i64::try_from(
            registry::dac(dac)?
                .dac
                .player_original_id(owner, generation)?,
        )
        .map_err(|_| Failure::Bad("Player original snapshot id out of range".into()))
    })
}

#[jni_mangle("dev.usbdac.internal.Native")]
pub fn player_original_controls<'l>(
    mut env: EnvUnowned<'l>,
    _class: JObject<'l>,
    dac: i64,
    owner: i64,
    snapshot: i64,
    generation: i64,
) -> JString<'l> {
    run(&mut env, |env| {
        let (owner, snapshot, generation) = player_original_args(owner, snapshot, generation)?;
        let _owner_lease = player_original_lease(owner)?;
        let value = registry::dac(dac)?
            .dac
            .player_original_controls(owner, snapshot, generation)?;
        Ok(JString::from_str(env, value.to_string())?)
    })
}

fn validate_player_control_fence(value: &Value) -> Outcome<()> {
    let object = value
        .as_object()
        .ok_or_else(|| Failure::Bad("Player control fence must be an object".into()))?;
    let allowed_top = [
        "snapshotId",
        "attachmentGeneration",
        "captureCapacityExceeded",
        "controls",
    ];
    if object
        .keys()
        .any(|key| !allowed_top.contains(&key.as_str()))
    {
        return Err(Failure::Bad("unknown Player control fence field".into()));
    }
    let routes = object
        .get("controls")
        .and_then(Value::as_array)
        .ok_or_else(|| Failure::Bad("missing Player control routes".into()))?;
    if routes.len() > 32 {
        return Err(Failure::Bad("too many Player control routes".into()));
    }
    let mut seen = std::collections::HashSet::new();
    for route in routes {
        let obj = route
            .as_object()
            .ok_or_else(|| Failure::Bad("invalid Player control route".into()))?;
        let allowed = [
            "interface",
            "unit",
            "protocol",
            "volumeSelector",
            "muteSelector",
            "muteChannel",
            "resolution",
            "ranges",
            "topologyMatches",
            "channels",
            "originalMute",
            "originalMuteKnown",
            "currentMute",
            "restoreMute",
        ];
        if obj.keys().any(|key| !allowed.contains(&key.as_str())) {
            return Err(Failure::Bad("unknown Player control route field".into()));
        }
        let interface = obj
            .get("interface")
            .and_then(Value::as_u64)
            .filter(|v| *v <= 255)
            .ok_or_else(|| Failure::Bad("invalid control interface".into()))?;
        let unit = obj
            .get("unit")
            .and_then(Value::as_u64)
            .filter(|v| *v <= 255)
            .ok_or_else(|| Failure::Bad("invalid control unit".into()))?;
        let protocol = obj
            .get("protocol")
            .and_then(Value::as_str)
            .filter(|v| ["Uac1", "Uac2", "Uac3"].contains(v))
            .ok_or_else(|| Failure::Bad("invalid control protocol".into()))?;
        if !seen.insert((interface, unit, protocol.to_owned())) {
            return Err(Failure::Bad("duplicate Player control route".into()));
        }
        for field in ["volumeSelector", "muteSelector", "resolution"] {
            if obj.get(field).is_some_and(|v| v.as_i64().is_none()) {
                return Err(Failure::Bad("invalid control metadata".into()));
            }
        }
        if obj.get("topologyMatches").is_some_and(|v| !v.is_boolean())
            || obj
                .get("originalMuteKnown")
                .is_some_and(|v| !v.is_boolean())
            || obj
                .get("currentMute")
                .is_some_and(|v| !v.is_null() && !v.is_boolean())
            || obj
                .get("originalMute")
                .is_some_and(|v| !v.is_null() && !v.is_boolean())
        {
            return Err(Failure::Bad("invalid control read outcome".into()));
        }
        if let Some(ranges) = obj.get("ranges") {
            let ranges = ranges
                .as_array()
                .ok_or_else(|| Failure::Bad("invalid control ranges".into()))?;
            if ranges.len() > 32 {
                return Err(Failure::Bad("too many control ranges".into()));
            }
            for range in ranges {
                let range = range
                    .as_object()
                    .ok_or_else(|| Failure::Bad("invalid control range".into()))?;
                if range.len() != 3
                    || ["min", "max", "resolution"].iter().any(|key| {
                        range
                            .get(*key)
                            .and_then(Value::as_i64)
                            .and_then(|v| i16::try_from(v).ok())
                            .is_none()
                    })
                {
                    return Err(Failure::Bad("invalid control range values".into()));
                }
            }
        }
        if obj
            .get("muteChannel")
            .is_some_and(|v| !v.is_null() && v.as_u64().filter(|n| *n <= 255).is_none())
        {
            return Err(Failure::Bad("invalid mute channel".into()));
        }
        if obj.get("restoreMute").is_some_and(|v| !v.is_boolean()) {
            return Err(Failure::Bad("invalid mute fence".into()));
        }
        if obj.get("restoreMute").and_then(Value::as_bool) == Some(true)
            && obj.get("currentMute").and_then(Value::as_bool).is_none()
        {
            return Err(Failure::Bad("missing expected mute value".into()));
        }
        let channels = obj
            .get("channels")
            .and_then(Value::as_array)
            .ok_or_else(|| Failure::Bad("missing fenced channels".into()))?;
        if channels.len() > 32 {
            return Err(Failure::Bad("too many fenced channels".into()));
        }
        let mut seen_channels = std::collections::HashSet::new();
        for channel in channels {
            let entry = channel
                .as_object()
                .ok_or_else(|| Failure::Bad("invalid fenced channel".into()))?;
            if entry.keys().any(|key| {
                ![
                    "channel",
                    "originalRaw",
                    "originalKnown",
                    "currentRaw",
                    "restore",
                ]
                .contains(&key.as_str())
            }) {
                return Err(Failure::Bad("unknown fenced channel field".into()));
            }
            let index = entry
                .get("channel")
                .and_then(Value::as_u64)
                .filter(|v| *v <= 255)
                .ok_or_else(|| Failure::Bad("invalid channel".into()))?;
            if !seen_channels.insert(index) {
                return Err(Failure::Bad("duplicate fenced channel".into()));
            }
            if entry.get("originalKnown").is_some_and(|v| !v.is_boolean())
                || ["originalRaw", "currentRaw"].iter().any(|key| {
                    entry.get(*key).is_some_and(|v| {
                        !v.is_null() && v.as_i64().and_then(|n| i16::try_from(n).ok()).is_none()
                    })
                })
            {
                return Err(Failure::Bad("invalid channel read outcome".into()));
            }
            if entry.get("restore").is_some_and(|v| !v.is_boolean()) {
                return Err(Failure::Bad("invalid restoration flag".into()));
            }
            if entry.get("restore").and_then(Value::as_bool) == Some(true)
                && entry
                    .get("currentRaw")
                    .and_then(Value::as_i64)
                    .and_then(|v| i16::try_from(v).ok())
                    .is_none()
            {
                return Err(Failure::Bad("missing expected channel value".into()));
            }
        }
    }
    Ok(())
}

#[jni_mangle("dev.usbdac.internal.Native")]
pub fn player_restore_original<'l>(
    mut env: EnvUnowned<'l>,
    _class: JObject<'l>,
    dac: i64,
    owner: i64,
    snapshot: i64,
    generation: i64,
    expected_json: JString<'l>,
) -> JString<'l> {
    run(&mut env, |env| {
        let (owner, snapshot, generation) = player_original_args(owner, snapshot, generation)?;
        let _owner_lease = player_original_lease(owner)?;
        let text = string_of(env, &expected_json)?;
        if text.len() > 65_536 {
            return Err(Failure::Bad("Player control fence exceeds capacity".into()));
        }
        let expected: Value = serde_json::from_str(&text)
            .map_err(|error| Failure::Bad(format!("invalid Player control fence: {error}")))?;
        validate_player_control_fence(&expected)?;
        let value = registry::dac(dac)?
            .dac
            .player_restore_original(owner, snapshot, generation, &expected)?;
        Ok(JString::from_str(env, value.to_string())?)
    })
}

#[jni_mangle("dev.usbdac.internal.Native")]
pub fn dac_await_retirement<'l>(mut env: EnvUnowned<'l>, _class: JObject<'l>) -> bool {
    run(&mut env, |_env| {
        Ok(Dac::await_usb_retirement(std::time::Duration::from_millis(
            500,
        )))
    })
}

/// Retains an owner-specific retirement token across removal of its DAC handle.
#[jni_mangle("dev.usbdac.internal.Native")]
pub fn dac_retirement_token<'l>(mut env: EnvUnowned<'l>, _class: JObject<'l>, dac: i64) -> i64 {
    run(&mut env, |_env| Ok(registry::retirement_token(dac)? as i64))
}
#[jni_mangle("dev.usbdac.internal.Native")]
pub fn dac_await_retirement_token<'l>(
    mut env: EnvUnowned<'l>,
    _class: JObject<'l>,
    token: i64,
) -> bool {
    run(&mut env, |_env| {
        registry::await_retirement(token).map_err(Into::into)
    })
}
#[jni_mangle("dev.usbdac.internal.Native")]
pub fn dac_release_retirement_token<'l>(mut env: EnvUnowned<'l>, _class: JObject<'l>, token: i64) {
    run(&mut env, |_env| {
        registry::release_retirement(token).map_err(Into::into)
    })
}
#[jni_mangle("dev.usbdac.internal.Native")]
pub fn dac_await_connection_retirement<'l>(
    mut env: EnvUnowned<'l>,
    _class: JObject<'l>,
    fd: i32,
) -> bool {
    run(&mut env, |_env| {
        Dac::await_connection_retirement(fd, std::time::Duration::from_millis(500))
            .map_err(Into::into)
    })
}

#[jni_mangle("dev.usbdac.internal.Native")]
pub fn dac_set_close_hand_back<'l>(
    mut env: EnvUnowned<'l>,
    _class: JObject<'l>,
    dac: i64,
    restore_volume: bool,
    restore_routing: bool,
) {
    run(&mut env, |_env| {
        registry::dac(dac)?.dac.set_close_hand_back(
            if restore_volume {
                usbdac_core::CloseVolume::Restore
            } else {
                usbdac_core::CloseVolume::Keep
            },
            if restore_routing {
                usbdac_core::HandBack::RestoreOriginal
            } else {
                usbdac_core::HandBack::Keep
            },
        )?;
        Ok(())
    })
}

/// Closes the DAC and every stream opened from it. The handle is invalid
/// afterwards. A close that fails still releases the handle.
#[jni_mangle("dev.usbdac.internal.Native")]
pub fn dac_close<'l>(mut env: EnvUnowned<'l>, _class: JObject<'l>, dac: i64) {
    run(&mut env, |_env| {
        let (entry, streams) = registry::remove_dac(dac)?;
        for capture in registry::remove_dac_captures(dac) {
            let _ = capture.close();
        }
        for stream in streams {
            if let Ok(stream) = Arc::try_unwrap(stream) {
                let _ = stream.close();
            }
        }
        // If another call still holds the DAC, the last holder closes it.
        if let Ok(entry) = Arc::try_unwrap(entry) {
            entry.dac.close()?;
        }
        Ok(())
    })
}

#[jni_mangle("dev.usbdac.internal.Native")]
pub fn dac_capabilities<'l>(mut env: EnvUnowned<'l>, _class: JObject<'l>, dac: i64) -> JString<'l> {
    run(&mut env, |env| {
        let entry = registry::dac(dac)?;
        let capabilities = entry.dac.capabilities()?;
        java_string(env, &json::capabilities(&capabilities))
    })
}

#[jni_mangle("dev.usbdac.internal.Native")]
pub fn dac_feedback_trace<'l>(
    mut env: EnvUnowned<'l>,
    _class: JObject<'l>,
    dac: i64,
) -> JString<'l> {
    run(&mut env, |env| {
        let entry = registry::dac(dac)?;
        let trace = entry
            .dac
            .feedback_trace()
            .map(|trace| json::feedback_trace(&trace, entry.dac.info()))
            .unwrap_or(serde_json::Value::Null);
        java_string(env, &trace)
    })
}

/// Negotiates the wire format for `requestJson`. The result carries a
/// `format_id` to pass to `streamOpen`.
#[jni_mangle("dev.usbdac.internal.Native")]
pub fn dac_negotiate<'l>(
    mut env: EnvUnowned<'l>,
    _class: JObject<'l>,
    dac: i64,
    request_json: JString<'l>,
) -> JString<'l> {
    run(&mut env, |env| {
        let request = json::parse_request(&string_of(env, &request_json)?)?;
        let entry = registry::dac(dac)?;
        let [id] = registry::reserve_ids()?;
        let format = entry.dac.negotiate(&request)?;
        let description = json::stream_format(0, &format);
        let id = entry.remember_format(id, format)?;
        let mut description = description;
        description["format_id"] = Value::from(id);
        java_string(env, &description)
    })
}

/// Negotiate a bounded ordered candidate list using one retained-owner reservation.
#[jni_mangle("dev.usbdac.internal.Native")]
pub fn dac_negotiate_candidates<'l>(
    mut env: EnvUnowned<'l>,
    _class: JObject<'l>,
    dac: i64,
    requests_json: JString<'l>,
) -> JString<'l> {
    run(&mut env, |env| {
        let value: Value = serde_json::from_str(&string_of(env, &requests_json)?)
            .map_err(|error| Failure::Bad(format!("invalid candidate list: {error}")))?;
        let array = value
            .as_array()
            .ok_or_else(|| Failure::Bad("candidate list must be an array".into()))?;
        if array.is_empty() || array.len() > 8 {
            return Err(Failure::Bad("expected one to eight PCM candidates".into()));
        }
        let requests = array
            .iter()
            .map(|item| json::parse_request(&item.to_string()))
            .collect::<Result<Vec<_>, _>>()?;
        let entry = registry::dac(dac)?;
        let [id] = registry::reserve_ids()?;
        let format = entry.dac.negotiate_candidates(&requests)?;
        let mut description = json::stream_format(0, &format);
        let id = entry.remember_format(id, format)?;
        description["format_id"] = Value::from(id);
        java_string(env, &description)
    })
}

#[jni_mangle("dev.usbdac.internal.Native")]
pub fn dac_negotiate_pcm_layout<'l>(
    mut env: EnvUnowned<'l>,
    _class: JObject<'l>,
    dac: i64,
    request: JString<'l>,
    constraint: JString<'l>,
) -> JString<'l> {
    run(&mut env, |env| {
        let (request, constraint) = json::parse_pcm_layout_request(
            &string_of(env, &request)?,
            &string_of(env, &constraint)?,
        )?;
        let entry = registry::dac(dac)?;
        registry::reserve_then(|[id]| -> Outcome<JString<'l>> {
            let previous = registry::snapshot_layout(&entry);
            let receipt = match entry.dac.negotiate_pcm_layout(&request, &constraint) {
                Ok(receipt) => Arc::new(receipt),
                Err(error) => {
                    registry::refresh_layout(&entry, previous);
                    return Err(error.into());
                }
            };
            let value = json::pcm_layout_envelope(id.value(), &receipt);
            let receipt_id = id.value();
            registry::publish_layout(&entry, id, receipt)?;
            match java_string(env, &value) {
                Ok(value) => Ok(value),
                Err(error) => {
                    registry::remove_layout_exact(&entry, receipt_id);
                    Err(error)
                }
            }
        })
    })
}

#[jni_mangle("dev.usbdac.internal.Native")]
pub fn dac_negotiate_pcm_layout_candidates<'l>(
    mut env: EnvUnowned<'l>,
    _class: JObject<'l>,
    dac: i64,
    requests: JString<'l>,
    constraint: JString<'l>,
) -> JString<'l> {
    run(&mut env, |env| {
        let (requests, constraint) = json::parse_pcm_layout_candidates(
            &string_of(env, &requests)?,
            &string_of(env, &constraint)?,
        )?;
        let entry = registry::dac(dac)?;
        registry::reserve_then(|[id]| -> Outcome<JString<'l>> {
            let previous = registry::snapshot_layout(&entry);
            let receipt = match entry
                .dac
                .negotiate_pcm_layout_candidates(&requests, &constraint)
            {
                Ok(receipt) => Arc::new(receipt),
                Err(error) => {
                    registry::refresh_layout(&entry, previous);
                    return Err(error.into());
                }
            };
            let value = json::pcm_layout_envelope(id.value(), &receipt);
            let receipt_id = id.value();
            registry::publish_layout(&entry, id, receipt)?;
            match java_string(env, &value) {
                Ok(value) => Ok(value),
                Err(error) => {
                    registry::remove_layout_exact(&entry, receipt_id);
                    Err(error)
                }
            }
        })
    })
}

#[jni_mangle("dev.usbdac.internal.Native")]
pub fn stream_open_pcm_layout<'l>(
    mut env: EnvUnowned<'l>,
    _class: JObject<'l>,
    dac: i64,
    receipt: i64,
    listener: JObject<'l>,
) -> i64 {
    run(&mut env, |env| {
        let entry = registry::dac(dac)?;
        registry::reserve_then(|[stream_id]| -> Outcome<i64> {
            let listener = listener_of(env, &listener)?
                .ok_or_else(|| Failure::Bad("the stream listener must not be null".into()))?;
            let attempt = registry::reserve_layout_attempt(&entry, receipt)?;
            let result = entry.dac.open_pcm_layout(attempt.receipt(), listener);
            registry::finish_layout_attempt(&entry, &attempt);
            let stream = result?;
            Ok(registry::insert_stream(&entry, stream_id, stream)? as i64)
        })
    })
}

#[jni_mangle("dev.usbdac.internal.Native")]
pub fn dac_negotiate_dsd_layout<'l>(
    mut env: EnvUnowned<'l>,
    _class: JObject<'l>,
    dac: i64,
    request: JString<'l>,
    constraint: JString<'l>,
) -> JString<'l> {
    run(&mut env, |env| {
        let (request, constraint) = json::parse_dsd_layout_request(
            &string_of(env, &request)?,
            &string_of(env, &constraint)?,
        )?;
        let entry = registry::dac(dac)?;
        registry::reserve_then(|[id]| -> Outcome<JString<'l>> {
            let receipt = Arc::new(entry.dac.negotiate_dsd_layout(&request, &constraint)?);
            let value = json::dsd_layout_envelope(id.value(), &receipt);
            let receipt_id = id.value();
            registry::publish_dsd_layout(&entry, id, receipt)?;
            match java_string(env, &value) {
                Ok(value) => Ok(value),
                Err(error) => {
                    registry::remove_dsd_layout_exact(&entry, receipt_id);
                    Err(error)
                }
            }
        })
    })
}
#[jni_mangle("dev.usbdac.internal.Native")]
pub fn stream_open_dsd_layout<'l>(
    mut env: EnvUnowned<'l>,
    _class: JObject<'l>,
    dac: i64,
    receipt: i64,
    listener: JObject<'l>,
) -> i64 {
    run(&mut env, |env| {
        let entry = registry::dac(dac)?;
        registry::reserve_then(|[stream_id]| -> Outcome<i64> {
            let listener = listener_of(env, &listener)?
                .ok_or_else(|| Failure::Bad("the stream listener must not be null".into()))?;
            let attempt = registry::reserve_dsd_layout_attempt(&entry, receipt)?;
            let result = entry.dac.open_dsd_layout(attempt.receipt(), listener);
            registry::finish_dsd_layout_attempt(&entry, &attempt);
            Ok(registry::insert_stream(&entry, stream_id, result?)? as i64)
        })
    })
}

/// Sets the listener for device-level events (volume, device loss); `null`
/// clears it.
#[jni_mangle("dev.usbdac.internal.Native")]
pub fn dac_set_listener<'l>(
    mut env: EnvUnowned<'l>,
    _class: JObject<'l>,
    dac: i64,
    listener: JObject<'l>,
) {
    run(&mut env, |env| {
        let entry = registry::dac(dac)?;
        entry.dac.set_listener(listener_of(env, &listener)?);
        Ok(())
    })
}

// ---- stream ---------------------------------------------------------------

/// Opens the stream for a negotiated `formatId`. `listener` receives the
/// stream's events and must have `onEvent(Int, Long, Double, String?)`.
#[jni_mangle("dev.usbdac.internal.Native")]
pub fn stream_open<'l>(
    mut env: EnvUnowned<'l>,
    _class: JObject<'l>,
    dac: i64,
    format_id: i64,
    listener: JObject<'l>,
) -> i64 {
    run(&mut env, |env| {
        let entry = registry::dac(dac)?;
        let format = u64::try_from(format_id)
            .ok()
            .and_then(|id| entry.format(id))
            .ok_or_else(|| {
                Failure::Dac(Error::InvalidArgument(format!(
                    "format {format_id} was not negotiated on this DAC"
                )))
            })?;
        registry::reserve_then(|[stream_id]| -> Outcome<i64> {
            let listener = listener_of(env, &listener)?
                .ok_or_else(|| Failure::Bad("the stream listener must not be null".into()))?;
            let stream = entry.dac.open_stream(&format, listener)?;
            Ok(registry::insert_stream(&entry, stream_id, stream)? as i64)
        })
    })
}

/// Drains and replaces a stream, retaining its registration on timeout. The replacement
/// JSON is allocated before atomic registration so an allocation failure cannot leak a handle.
#[jni_mangle("dev.usbdac.internal.Native")]
pub fn stream_reconfigure<'l>(
    mut env: EnvUnowned<'l>,
    _class: JObject<'l>,
    dac: i64,
    current: i64,
    request_json: JString<'l>,
    timeout_ms: i64,
    listener: JObject<'l>,
) -> JString<'l> {
    run(&mut env, |env| {
        let request = json::parse_request(&string_of(env, &request_json)?)?;
        reconfigure_registered(env, dac, current, &[request], timeout_ms, &listener)
    })
}

/// Reconfigure from a bounded list of equivalent source-layout candidates.
#[jni_mangle("dev.usbdac.internal.Native")]
pub fn stream_reconfigure_candidates<'l>(
    mut env: EnvUnowned<'l>,
    _class: JObject<'l>,
    dac: i64,
    current: i64,
    requests_json: JString<'l>,
    timeout_ms: i64,
    listener: JObject<'l>,
) -> JString<'l> {
    run(&mut env, |env| {
        let value: Value = serde_json::from_str(&string_of(env, &requests_json)?)
            .map_err(|error| Failure::Bad(format!("invalid candidate list: {error}")))?;
        let array = value
            .as_array()
            .ok_or_else(|| Failure::Bad("candidate list must be an array".into()))?;
        if array.is_empty() || array.len() > 4 {
            return Err(Failure::Bad(
                "candidate list must contain one to four entries".into(),
            ));
        }
        let requests = array
            .iter()
            .map(|item| json::parse_request(&item.to_string()))
            .collect::<Result<Vec<_>, _>>()?;
        reconfigure_registered(env, dac, current, &requests, timeout_ms, &listener)
    })
}

fn reconfigure_registered<'l>(
    env: &mut Env<'l>,
    dac: i64,
    current: i64,
    requests: &[usbdac_core::StreamRequest],
    timeout_ms: i64,
    listener: &JObject<'l>,
) -> Outcome<JString<'l>> {
    let timeout =
        u64::try_from(timeout_ms).map_err(|_| Failure::Bad("negative drain timeout".into()))?;
    let entry = registry::dac(dac)?;
    let old = registry::stream_for_dac(&entry, current)?;
    registry::reserve_then(|[stream_id, format_id]| -> Outcome<JString<'l>> {
        let listener = listener_of(env, listener)?
            .ok_or_else(|| Failure::Bad("stream listener is required".into()))?;
        let report = entry.dac.reconfigure_stream_candidates(
            &old,
            requests,
            listener,
            std::time::Duration::from_millis(timeout),
        )?;
        let id = stream_id.value();
        let format_id = entry.remember_format(format_id, report.stream.format().clone())?;
        let response = serde_json::json!({"stream_id": id,
        "format": json::stream_format(format_id, report.stream.format()),
        "rolled_back": report.rollback_cause.is_some(),
        "error_code": report.rollback_cause.as_ref().map(|e| e.code()),
        "error_message": report.rollback_cause.as_ref().map(|e| e.message())});
        let result = java_string(env, &response)?;
        registry::replace_stream(&entry, current, stream_id, report.stream)?;
        Ok(result)
    })
}

#[jni_mangle("dev.usbdac.internal.Native")]
pub fn stream_close<'l>(mut env: EnvUnowned<'l>, _class: JObject<'l>, stream: i64) {
    run(&mut env, |_env| {
        let stream = registry::remove_stream(stream)?;
        // If a call is still using it, it closes when that call returns.
        if let Ok(stream) = Arc::try_unwrap(stream) {
            stream.close()?;
        }
        Ok(())
    })
}

/// Writes `count` wire-layout bytes starting at `offset` of a direct
/// `ByteBuffer`. Returns the bytes taken (see the sample layouts in
/// `docs/API.md`). Does not move the buffer's position.
#[jni_mangle("dev.usbdac.internal.Native")]
pub fn stream_write<'l>(
    mut env: EnvUnowned<'l>,
    _class: JObject<'l>,
    stream: i64,
    buffer: JByteBuffer<'l>,
    offset: i32,
    count: i32,
) -> i32 {
    run(&mut env, |env| {
        let stream = registry::stream(stream)?;
        if buffer.is_null() {
            return Err(Failure::Bad("the buffer is null".into()));
        }
        let (offset, count) = match (usize::try_from(offset), usize::try_from(count)) {
            (Ok(offset), Ok(count)) => (offset, count),
            _ => return Err(Failure::Bad("offset and count must not be negative".into())),
        };
        let capacity = env
            .get_direct_buffer_capacity(&buffer)
            .map_err(|_| Failure::Bad("the buffer is not a direct ByteBuffer".into()))?;
        if offset.checked_add(count).is_none_or(|end| end > capacity) {
            return Err(Failure::Bad(format!(
                "offset {offset} + count {count} exceeds the buffer capacity {capacity}"
            )));
        }
        let base = env
            .get_direct_buffer_address(&buffer)
            .map_err(|_| Failure::Bad("the buffer is not a direct ByteBuffer".into()))?;
        // SAFETY: the range was checked against the direct buffer's capacity,
        // and the buffer object is kept alive by the caller for this call.
        let bytes = unsafe { std::slice::from_raw_parts(base.add(offset), count) };
        let taken = stream.write(bytes)?;
        Ok(i32::try_from(taken).unwrap_or(i32::MAX))
    })
}

#[jni_mangle("dev.usbdac.internal.Native")]
pub fn stream_writable_bytes<'l>(mut env: EnvUnowned<'l>, _class: JObject<'l>, stream: i64) -> i32 {
    run(&mut env, |_env| {
        Ok(i32::try_from(registry::stream(stream)?.writable_bytes()).unwrap_or(i32::MAX))
    })
}

#[jni_mangle("dev.usbdac.internal.Native")]
pub fn stream_play<'l>(mut env: EnvUnowned<'l>, _class: JObject<'l>, stream: i64) {
    run(&mut env, |_env| Ok(registry::stream(stream)?.play()?))
}

#[jni_mangle("dev.usbdac.internal.Native")]
pub fn stream_pause<'l>(mut env: EnvUnowned<'l>, _class: JObject<'l>, stream: i64) {
    run(&mut env, |_env| Ok(registry::stream(stream)?.pause()?))
}

#[jni_mangle("dev.usbdac.internal.Native")]
pub fn stream_flush<'l>(mut env: EnvUnowned<'l>, _class: JObject<'l>, stream: i64) {
    run(&mut env, |_env| Ok(registry::stream(stream)?.flush()?))
}

#[jni_mangle("dev.usbdac.internal.Native")]
pub fn stream_drain<'l>(mut env: EnvUnowned<'l>, _class: JObject<'l>, stream: i64) {
    run(&mut env, |_env| Ok(registry::stream(stream)?.drain()?))
}

#[jni_mangle("dev.usbdac.internal.Native")]
pub fn stream_is_drained<'l>(mut env: EnvUnowned<'l>, _class: JObject<'l>, stream: i64) -> bool {
    run(&mut env, |_env| Ok(registry::stream(stream)?.is_drained()))
}

/// The stream state code: 0 buffering, 1 playing, 2 paused, 3 draining,
/// 4 drained, 5 closed, 6 failed.
#[jni_mangle("dev.usbdac.internal.Native")]
pub fn stream_state<'l>(mut env: EnvUnowned<'l>, _class: JObject<'l>, stream: i64) -> i32 {
    run(&mut env, |_env| {
        Ok(registry::stream(stream)?.state().code())
    })
}

#[jni_mangle("dev.usbdac.internal.Native")]
pub fn stream_played_frames<'l>(mut env: EnvUnowned<'l>, _class: JObject<'l>, stream: i64) -> i64 {
    run(&mut env, |_env| {
        Ok(i64::try_from(registry::stream(stream)?.played_frames()).unwrap_or(i64::MAX))
    })
}

#[jni_mangle("dev.usbdac.internal.Native")]
pub fn stream_latency_frames<'l>(mut env: EnvUnowned<'l>, _class: JObject<'l>, stream: i64) -> i64 {
    run(&mut env, |_env| {
        Ok(i64::try_from(registry::stream(stream)?.latency_frames()).unwrap_or(i64::MAX))
    })
}

#[jni_mangle("dev.usbdac.internal.Native")]
pub fn stream_stats<'l>(mut env: EnvUnowned<'l>, _class: JObject<'l>, stream: i64) -> JString<'l> {
    run(&mut env, |env| {
        let stats = registry::stream(stream)?.stats();
        java_string(env, &json::stream_stats(&stats))
    })
}

#[jni_mangle("dev.usbdac.internal.Native")]
pub fn stream_is_bit_perfect<'l>(
    mut env: EnvUnowned<'l>,
    _class: JObject<'l>,
    stream: i64,
) -> bool {
    run(&mut env, |_env| {
        Ok(registry::stream(stream)?.is_bit_perfect())
    })
}

#[jni_mangle("dev.usbdac.internal.Native")]
pub fn stream_set_software_gain<'l>(
    mut env: EnvUnowned<'l>,
    _class: JObject<'l>,
    stream: i64,
    gain: f32,
) {
    run(&mut env, |_env| {
        Ok(registry::stream(stream)?.set_software_gain(gain)?)
    })
}

#[jni_mangle("dev.usbdac.internal.Native")]
pub fn stream_set_host_processing<'l>(
    mut env: EnvUnowned<'l>,
    _class: JObject<'l>,
    stream: i64,
    active: bool,
) {
    run(&mut env, |_env| {
        registry::stream(stream)?.set_host_processing(active);
        Ok(())
    })
}

// ---- volume ---------------------------------------------------------------

fn volume_of(dac: i64) -> Outcome<usbdac_core::VolumeControl> {
    registry::dac(dac)?.dac.volume().ok_or_else(|| {
        Failure::Dac(Error::Control(
            "the DAC has no hardware volume control".into(),
        ))
    })
}

/// The volume range as JSON, or `null` if the DAC has no hardware volume.
#[jni_mangle("dev.usbdac.internal.Native")]
pub fn volume_range<'l>(mut env: EnvUnowned<'l>, _class: JObject<'l>, dac: i64) -> JString<'l> {
    run(&mut env, |env| match registry::dac(dac)?.dac.volume() {
        Some(volume) => java_string(env, &json::volume_range(&volume.range()?)),
        None => Ok(JString::null()),
    })
}

#[jni_mangle("dev.usbdac.internal.Native")]
pub fn volume_get<'l>(mut env: EnvUnowned<'l>, _class: JObject<'l>, dac: i64) -> JString<'l> {
    run(&mut env, |env| {
        java_string(env, &json::volume_state(&volume_of(dac)?.get()?))
    })
}

#[jni_mangle("dev.usbdac.internal.Native")]
pub fn volume_set_db<'l>(
    mut env: EnvUnowned<'l>,
    _class: JObject<'l>,
    dac: i64,
    db: f64,
) -> JString<'l> {
    run(&mut env, |env| {
        java_string(env, &json::volume_state(&volume_of(dac)?.set_db(db)?))
    })
}

#[jni_mangle("dev.usbdac.internal.Native")]
pub fn volume_set_fraction<'l>(
    mut env: EnvUnowned<'l>,
    _class: JObject<'l>,
    dac: i64,
    fraction: f64,
) -> JString<'l> {
    run(&mut env, |env| {
        java_string(
            env,
            &json::volume_state(&volume_of(dac)?.set_fraction(fraction)?),
        )
    })
}

/// `direction` > 0 up, < 0 down; `steps` 0 selects the default of 16.
#[jni_mangle("dev.usbdac.internal.Native")]
pub fn volume_step<'l>(
    mut env: EnvUnowned<'l>,
    _class: JObject<'l>,
    dac: i64,
    direction: i32,
    steps: i32,
) -> JString<'l> {
    run(&mut env, |env| {
        let direction = direction.clamp(-1, 1) as i8;
        let steps = steps.clamp(0, 255) as u8;
        java_string(
            env,
            &json::volume_state(&volume_of(dac)?.step(direction, steps)?),
        )
    })
}

#[jni_mangle("dev.usbdac.internal.Native")]
pub fn volume_set_mute<'l>(
    mut env: EnvUnowned<'l>,
    _class: JObject<'l>,
    dac: i64,
    muted: bool,
) -> JString<'l> {
    run(&mut env, |env| {
        java_string(env, &json::volume_state(&volume_of(dac)?.set_mute(muted)?))
    })
}

/// What the library did with the DAC's level when it was opened, as JSON
/// (`docs/API.md` section 11), or `null` if the DAC has no hardware volume.
#[jni_mangle("dev.usbdac.internal.Native")]
pub fn volume_startup<'l>(mut env: EnvUnowned<'l>, _class: JObject<'l>, dac: i64) -> JString<'l> {
    run(&mut env, |env| match registry::dac(dac)?.dac.volume() {
        Some(volume) => java_string(env, &json::startup_report(&volume.startup())),
        None => Ok(JString::null()),
    })
}

/// The recorded original level in dB, or NaN if there is none.
#[jni_mangle("dev.usbdac.internal.Native")]
pub fn volume_original_db<'l>(mut env: EnvUnowned<'l>, _class: JObject<'l>, dac: i64) -> f64 {
    run(&mut env, |_env| {
        Ok(volume_of(dac)?.original_db().unwrap_or(f64::NAN))
    })
}

/// Writes the original level back now. True if something was restored.
#[jni_mangle("dev.usbdac.internal.Native")]
pub fn volume_hand_back<'l>(mut env: EnvUnowned<'l>, _class: JObject<'l>, dac: i64) -> bool {
    run(&mut env, |_env| Ok(volume_of(dac)?.hand_back()?))
}

#[cfg(test)]
mod interface_driver_tests {
    use super::interface_driver_wire;

    #[test]
    fn a_bad_request_is_an_error_string_never_a_driver() {
        assert_eq!(
            interface_driver_wire(-1, 256),
            "error:interface number out of range"
        );
        assert_eq!(
            interface_driver_wire(-1, -1),
            "error:interface number out of range"
        );
        assert!(interface_driver_wire(-1, 0).starts_with("error:"));
    }
}
