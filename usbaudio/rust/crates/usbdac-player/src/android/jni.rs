//! JNI callbacks use opaque tokens and never invoke consumer code on the Java thread.
use super::lifetime::{Cleanup, PlayerLease, Terminal};
use super::wire;
use crate::CloseOutcome;
use jni::objects::{JByteArray, JClass};
use jni::sys::{jint, jlong};
use jni::{jni_str, Env, EnvUnowned, NativeMethod};
use std::collections::HashMap;
use std::sync::{Condvar, Mutex, OnceLock};

type Key = (i64, i64);
static RETIRED_PLAYER_WATERMARK: std::sync::atomic::AtomicI64 =
    std::sync::atomic::AtomicI64::new(0);
struct CallbackEntry {
    mailbox: PlayerLease,
    runtime: Arc<RuntimeInner>,
    accepting: bool,
    wire_minor: i32,
    configured: bool,
    configured_signal_revision: u64,
    configured_signal: Option<crate::ConfiguredSignalSnapshot>,
}
fn registry() -> &'static Mutex<HashMap<Key, CallbackEntry>> {
    static REGISTRY: OnceLock<Mutex<HashMap<Key, CallbackEntry>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}
fn insert(
    runtime: Arc<RuntimeInner>,
    player: i64,
    lease: PlayerLease,
    wire_minor: i32,
    configured: bool,
) -> bool {
    match registry().lock() {
        Ok(mut map) if !map.contains_key(&(runtime.token, player)) => {
            map.insert(
                (runtime.token, player),
                CallbackEntry {
                    mailbox: lease,
                    runtime,
                    accepting: true,
                    wire_minor,
                    configured,
                    configured_signal_revision: 0,
                    configured_signal: None,
                },
            );
            true
        }
        _ => false,
    }
}
fn lookup(runtime: i64, player: i64) -> Option<PlayerLease> {
    registry()
        .lock()
        .ok()?
        .get(&(runtime, player))
        .map(|entry| entry.mailbox.clone())
}
fn lookup_callback(
    runtime: i64,
    player: i64,
) -> Option<(PlayerLease, super::lifetime::OwnedCallbackGuard)> {
    let map = registry().lock().ok()?;
    let entry = map.get(&(runtime, player))?;
    if !entry.accepting {
        return None;
    }
    // Increment while holding the registry lock, before disposal can revoke admission.
    let guard = entry.mailbox.owned_callback_guard();
    Some((entry.mailbox.clone(), guard))
}

#[derive(Default)]
struct DispatchState {
    pending: bool,
    deadline: Option<std::time::Instant>,
}
struct Dispatcher {
    state: Mutex<DispatchState>,
    changed: Condvar,
}
fn dispatcher() -> Result<&'static Arc<Dispatcher>> {
    static DISPATCHER: OnceLock<Option<Arc<Dispatcher>>> = OnceLock::new();
    DISPATCHER
        .get_or_init(|| {
            let dispatcher = Arc::new(Dispatcher {
                state: Mutex::new(DispatchState::default()),
                changed: Condvar::new(),
            });
            let worker = dispatcher.clone();
            std::thread::Builder::new()
                .name("usbdac-dispatch".into())
                .spawn(move || loop {
                    let Ok(mut state) = worker.state.lock() else {
                        break;
                    };
                    while !state.pending {
                        if let Some(deadline) = state.deadline {
                            let duration =
                                deadline.saturating_duration_since(std::time::Instant::now());
                            let Ok((next, timeout)) = worker.changed.wait_timeout(state, duration)
                            else {
                                return;
                            };
                            state = next;
                            if timeout.timed_out() {
                                state.pending = true;
                            }
                        } else {
                            let Ok(next) = worker.changed.wait(state) else {
                                return;
                            };
                            state = next;
                        }
                    }
                    state.pending = false;
                    state.deadline = None;
                    drop(state);
                    let leases = registry()
                        .lock()
                        .map(|map| {
                            map.values()
                                .map(|entry| entry.mailbox.clone())
                                .collect::<Vec<_>>()
                        })
                        .unwrap_or_default();
                    let mut next_deadline: Option<std::time::Instant> = None;
                    for lease in leases {
                        if let Some(deadline) = lease.expire_deadline(std::time::Instant::now()) {
                            next_deadline = Some(
                                next_deadline.map_or(deadline, |current| current.min(deadline)),
                            );
                        }
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            lease.dispatch_wakers()
                        }));
                    }
                    if refresh_late_receipts() {
                        let retry = std::time::Instant::now() + std::time::Duration::from_secs(2);
                        next_deadline =
                            Some(next_deadline.map_or(retry, |current| current.min(retry)));
                    }
                    if reclaim_ready() {
                        let retry =
                            std::time::Instant::now() + std::time::Duration::from_millis(100);
                        next_deadline =
                            Some(next_deadline.map_or(retry, |current| current.min(retry)));
                    }
                    if let Ok(mut state) = worker.state.lock() {
                        if let Some(deadline) = next_deadline {
                            state.deadline = Some(
                                state
                                    .deadline
                                    .map_or(deadline, |current| current.min(deadline)),
                            );
                        }
                    }
                })
                .ok()?;
            Some(dispatcher)
        })
        .as_ref()
        .ok_or(PlaybackError::ResourceLimit)
}
fn read_receipt(
    runtime: &RuntimeInner,
    player: i64,
    name: &'static jni::strings::JNIStr,
) -> Result<Option<Vec<u8>>> {
    with_vm(&runtime.vm, |env| {
        let object = env
            .call_static_method(
                &runtime.class,
                name,
                jni_sig!("(JJ)[B"),
                &[JValue::Long(runtime.token), JValue::Long(player)],
            )
            .and_then(|v| v.l())
            .map_err(|_| bridge_error(env))?;
        if object.is_null() {
            return Ok(None);
        }
        let array = JByteArray::cast_local(env, object).map_err(|_| bridge_error(env))?;
        if array.len(env).map_err(|_| bridge_error(env))? > 65536 {
            return Err(PlaybackError::BridgeFailed);
        }
        env.convert_byte_array(&array)
            .map(Some)
            .map_err(|_| bridge_error(env))
    })
}
/// Shared low-rate readback survives a missed terminal or cleanup callback.
fn refresh_late_receipts() -> bool {
    let entries = match registry().lock() {
        Ok(map) => map
            .iter()
            .filter_map(|(key, entry)| {
                (entry.wire_minor >= wire::RETIREMENT_MINOR
                    && entry.accepting
                    && entry.mailbox.close_requested())
                .then(|| (*key, entry.runtime.clone(), entry.mailbox.clone()))
            })
            .collect::<Vec<_>>(),
        Err(_) => return false,
    };
    let mut retry = false;
    for (key, runtime, mailbox) in entries {
        if mailbox.read_terminal().is_none() {
            match read_receipt(&runtime, key.1, jni_str!("terminalReceipt")) {
                Ok(Some(bytes)) if bytes.len() == 12 => {
                    let seq = i64::from_be_bytes(bytes[..8].try_into().expect("checked"));
                    let outcome = match i32::from_be_bytes(bytes[8..].try_into().expect("checked"))
                    {
                        wire::SUCCEEDED => Some(CloseOutcome::Succeeded),
                        wire::FAILED => Some(CloseOutcome::Failed),
                        wire::UNRESOLVED => Some(CloseOutcome::Unresolved),
                        _ => None,
                    };
                    if seq <= 0
                        || outcome.is_none()
                        || mailbox
                            .terminal(Terminal {
                                sequence: seq,
                                outcome: outcome.unwrap_or(CloseOutcome::Unresolved),
                                receipt: bytes,
                            })
                            .is_err()
                    {
                        mailbox.fail();
                    } else {
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            mailbox.dispatch_wakers()
                        }));
                    }
                }
                Ok(Some(_)) => mailbox.fail(),
                _ => {}
            }
        }
        if let Some(terminal) = mailbox.read_terminal() {
            if mailbox.read_cleanup().is_none() {
                match read_receipt(&runtime, key.1, jni_str!("cleanupReceipt")) {
                    Ok(Some(proof)) => {
                        let seq = serde_json::from_slice::<serde_json::Value>(&proof)
                            .ok()
                            .and_then(|v| v.get("cleanup_sequence").and_then(|v| v.as_i64()))
                            .unwrap_or(0);
                        if super::cleanup::validate(&proof, key.0, key.1, terminal.sequence, seq)
                            .is_err()
                            || mailbox
                                .cleanup(Cleanup {
                                    sequence: seq,
                                    proof,
                                })
                                .is_err()
                        {
                            mailbox.fail();
                        }
                    }
                    Ok(None) => {}
                    Err(_) => {}
                }
            }
        }
        if mailbox.read_cleanup().is_none() {
            retry = true;
        }
    }
    retry
}

/// Revoke callback admission first, then dispose outside the registry lock after actual quiescence.
fn reclaim_ready() -> bool {
    let candidates = match registry().lock() {
        Ok(mut map) => map
            .iter_mut()
            .filter_map(|(key, entry)| {
                let terminal = entry.mailbox.read_terminal()?;
                let cleanup = entry.mailbox.read_cleanup()?;
                entry.accepting = false;
                Some((
                    *key,
                    entry.runtime.clone(),
                    entry.mailbox.clone(),
                    terminal.sequence,
                    cleanup.sequence,
                ))
            })
            .collect::<Vec<_>>(),
        Err(_) => return false,
    };
    let mut retry = false;
    for (key, runtime, mailbox, close, cleanup) in candidates {
        if !mailbox.callbacks_quiescent() {
            retry = true;
            continue;
        }
        let result = runtime.invoke(
            jni_str!("disposePlayback"),
            jni_sig!("(JJJJ)I"),
            &[
                JValue::Long(key.0),
                JValue::Long(key.1),
                JValue::Long(close),
                JValue::Long(cleanup),
            ],
        );
        if matches!(result, Ok(wire::ACK | wire::DUPLICATE | wire::STALE)) {
            if let Ok(mut map) = registry().lock() {
                if map
                    .get(&key)
                    .is_some_and(|entry| !entry.accepting && Arc::ptr_eq(&entry.mailbox, &mailbox))
                {
                    map.remove(&key);
                    RETIRED_PLAYER_WATERMARK.fetch_max(key.1, std::sync::atomic::Ordering::AcqRel);
                }
            }
        } else {
            retry = true;
        }
    }
    retry
}

fn signal_dispatcher() {
    if let Ok(dispatcher) = dispatcher() {
        if let Ok(mut state) = dispatcher.state.lock() {
            state.pending = true;
            dispatcher.changed.notify_one();
        }
    }
}
fn schedule_deadline(deadline: std::time::Instant) {
    if let Ok(dispatcher) = dispatcher() {
        if let Ok(mut state) = dispatcher.state.lock() {
            state.deadline = Some(
                state
                    .deadline
                    .map_or(deadline, |current| current.min(deadline)),
            );
            dispatcher.changed.notify_one();
        }
    }
}

struct FailurePolicy;
impl jni::errors::ErrorPolicy<jint, jni::errors::Error> for FailurePolicy {
    type Captures<'a: 'b, 'b> = (i64, i64);
    fn on_error<'a: 'b, 'b>(
        env: &mut Env<'a>,
        key: &mut (i64, i64),
        _: jni::errors::Error,
    ) -> jni::errors::Result<jint> {
        if let Some(lease) = lookup(key.0, key.1) {
            lease.fail();
            signal_dispatcher();
        }
        let _ = clear_expected_exception(env);
        Ok(wire::BRIDGE_FAILED)
    }
    fn on_panic<'a: 'b, 'b>(
        env: &mut Env<'a>,
        key: &mut (i64, i64),
        _: Box<dyn std::any::Any + Send>,
    ) -> jni::errors::Result<jint> {
        if let Some(lease) = lookup(key.0, key.1) {
            lease.fail();
            signal_dispatcher();
        }
        let _ = clear_expected_exception(env);
        Ok(wire::BRIDGE_FAILED)
    }
    fn on_internal_jni_error<'a: 'b, 'b>(_: &mut (i64, i64), _: jni::errors::Error) -> jint {
        wire::BRIDGE_FAILED
    }
    fn on_internal_panic<'a: 'b, 'b>(_: &mut (i64, i64), _: Box<dyn std::any::Any + Send>) -> jint {
        wire::BRIDGE_FAILED
    }
}
extern "system" fn on_event<'a>(
    mut env: EnvUnowned<'a>,
    _: JClass<'a>,
    runtime: jlong,
    player: jlong,
    bytes: JByteArray<'a>,
) -> jint {
    env.with_env(|env| -> jni::errors::Result<jint> {
        let Some((lease, _guard)) = lookup_callback(runtime, player) else {
            return Ok(wire::STALE);
        };
        if bytes.len(env)? > 65536 {
            return Ok(wire::INVALID);
        }
        let bytes = env.convert_byte_array(&bytes)?;
        let signal = if bytes.first() == Some(&wire::CONFIGURED_SIGNAL_SNAPSHOT) {
            let allowed = registry()
                .lock()
                .ok()
                .and_then(|m| {
                    m.get(&(runtime, player))
                        .map(|v| v.configured && v.wire_minor == wire::CONFIGURED_MINOR)
                })
                .unwrap_or(false);
            if !allowed {
                return Ok(wire::BRIDGE_FAILED);
            }
            match super::configured_signal::decode(&bytes) {
                Ok(value) => Some(value),
                Err(_) => return Ok(wire::BRIDGE_FAILED),
            }
        } else {
            None
        };
        let mut allow_late = false;
        if let Some(value) = signal {
            let Ok(mut map) = registry().lock() else {
                return Ok(wire::BRIDGE_FAILED);
            };
            let Some(entry) = map.get_mut(&(runtime, player)) else {
                return Ok(wire::STALE);
            };
            if value.revision <= entry.configured_signal_revision {
                return Ok(wire::BRIDGE_FAILED);
            }
            allow_late = value.active
                && value.terminal
                && entry
                    .configured_signal
                    .as_ref()
                    .and_then(|old| old.binding.as_ref())
                    .zip(value.binding.as_ref())
                    .is_some_and(|(old, new)| {
                        old.visit == new.visit && old.selection_revision == new.selection_revision
                    });
            entry.configured_signal_revision = value.revision;
            entry.configured_signal = if value.active { Some(value) } else { None };
        }
        if matches!(
            bytes.first(),
            Some(&wire::ERROR) | Some(&wire::OUTPUT_ERROR)
        ) {
            lease.mark_close_requested();
        }
        let result = match if allow_late {
            lease.late_configured_signal(bytes)
        } else {
            lease.event(bytes)
        } {
            Ok(()) => wire::ACK,
            Err(crate::PlaybackError::QueueOverflow) => wire::OVERFLOW,
            Err(_) => wire::BRIDGE_FAILED,
        };
        signal_dispatcher();
        Ok(result)
    })
    .resolve_with::<FailurePolicy, _>(|| (runtime, player))
}
extern "system" fn on_retired<'a>(
    mut env: EnvUnowned<'a>,
    _: JClass<'a>,
    runtime: jlong,
    player: jlong,
    sequence: jlong,
    outcome: jint,
    bytes: JByteArray<'a>,
) -> jint {
    env.with_env(|env| -> jni::errors::Result<jint> {
        let Some((lease, _guard)) = lookup_callback(runtime, player) else {
            return Ok(wire::STALE);
        };
        let outcome = match outcome {
            wire::SUCCEEDED => CloseOutcome::Succeeded,
            wire::FAILED => CloseOutcome::Failed,
            wire::UNRESOLVED => CloseOutcome::Unresolved,
            _ => return Ok(wire::INVALID),
        };
        if sequence <= 0 {
            return Ok(wire::INVALID);
        }
        if bytes.len(env)? > 65536 {
            return Ok(wire::INVALID);
        }
        let receipt = env.convert_byte_array(&bytes)?;
        if receipt.len() != 12
            || receipt[..8] != sequence.to_be_bytes()
            || receipt[8..] != (outcome_id(outcome)).to_be_bytes()
        {
            return Ok(wire::INVALID);
        }
        let result = match lease.terminal(Terminal {
            sequence,
            outcome,
            receipt,
        }) {
            Ok(true) => wire::ACK,
            Ok(false) => wire::DUPLICATE,
            Err(_) => wire::BRIDGE_FAILED,
        };
        signal_dispatcher();
        Ok(result)
    })
    .resolve_with::<FailurePolicy, _>(|| (runtime, player))
}
extern "system" fn on_cleanup<'a>(
    mut env: EnvUnowned<'a>,
    _: JClass<'a>,
    runtime: jlong,
    player: jlong,
    sequence: jlong,
    bytes: JByteArray<'a>,
) -> jint {
    env.with_env(|env| -> jni::errors::Result<jint> {
        let Some((lease, _guard)) = lookup_callback(runtime, player) else {
            return Ok(wire::STALE);
        };
        if sequence <= 0 {
            return Ok(wire::INVALID);
        }
        if bytes.len(env)? > 65536 {
            return Ok(wire::INVALID);
        }
        let permitted = registry()
            .lock()
            .ok()
            .and_then(|map| {
                map.get(&(runtime, player))
                    .map(|entry| entry.wire_minor >= wire::RETIREMENT_MINOR)
            })
            .unwrap_or(false);
        if !permitted {
            return Ok(wire::INVALID);
        }
        let Some(terminal) = lease.read_terminal() else {
            return Ok(wire::UNAVAILABLE);
        };
        let proof = env.convert_byte_array(&bytes)?;
        if super::cleanup::validate(&proof, runtime, player, terminal.sequence, sequence).is_err() {
            return Ok(wire::INVALID);
        }
        let result = match lease.cleanup(Cleanup { sequence, proof }) {
            Ok(true) => wire::ACK,
            Ok(false) => wire::DUPLICATE,
            Err(_) => wire::INVALID,
        };
        signal_dispatcher();
        Ok(result)
    })
    .resolve_with::<FailurePolicy, _>(|| (runtime, player))
}
fn outcome_id(outcome: CloseOutcome) -> i32 {
    match outcome {
        CloseOutcome::Succeeded => wire::SUCCEEDED,
        CloseOutcome::Failed => wire::FAILED,
        CloseOutcome::Unresolved => wire::UNRESOLVED,
    }
}
/// This exact table is registered only after Kotlin grants the registration reservation.
pub(crate) fn methods() -> [NativeMethod<'static>; 3] {
    // SAFETY: each trampoline uses the static JNI ABI and exactly the descriptor shown.
    unsafe {
        [
            NativeMethod::from_raw_parts(
                jni_str!("onEvent"),
                jni_str!("(JJ[B)I"),
                on_event as *mut _,
            ),
            NativeMethod::from_raw_parts(
                jni_str!("onRetired"),
                jni_str!("(JJJI[B)I"),
                on_retired as *mut _,
            ),
            NativeMethod::from_raw_parts(
                jni_str!("onCleanup"),
                jni_str!("(JJJ[B)I"),
                on_cleanup as *mut _,
            ),
        ]
    }
}

use super::lifetime::{Mailbox, Submission};
use crate::{PlaybackError, Result};
use jni::objects::{Global, JObject, JValue};
use jni::{jni_sig, AttachConfig, AttachmentExceptionPolicy, JavaVM};
use std::future::Future;
use std::pin::Pin;
use std::sync::{mpsc, Arc};
use std::task::{Context, Poll, Waker};

static IMAGE_COOKIE: u8 = 0;
fn registration_lock() -> &'static Mutex<()> {
    static LOCK: Mutex<()> = Mutex::new(());
    &LOCK
}
// Retained even if commit fails: native method pointers may already be installed.
struct RegistrationRecord {
    class: Global<JClass<'static>>,
    result: Result<()>,
}
fn registered_classes() -> &'static Mutex<Vec<RegistrationRecord>> {
    static CLASSES: OnceLock<Mutex<Vec<RegistrationRecord>>> = OnceLock::new();
    CLASSES.get_or_init(|| Mutex::new(Vec::new()))
}
type AttachJob = Box<dyn FnOnce() + Send + 'static>;
fn attach_worker() -> &'static mpsc::SyncSender<AttachJob> {
    static WORKER: OnceLock<mpsc::SyncSender<AttachJob>> = OnceLock::new();
    WORKER.get_or_init(|| {
        let (tx, rx) = mpsc::sync_channel::<AttachJob>(32);
        let _ = std::thread::Builder::new()
            .name("usbdac-attach".into())
            .spawn(move || {
                while let Ok(job) = rx.recv() {
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
                }
            });
        tx
    })
}
/// Classify only deliberately mapped exceptions. JNI permits ExceptionOccurred and
/// ExceptionClear while pending; type inspection occurs only after clearing.
/// Unknown throwables, including VirtualMachineError and ThreadDeath, are restored.
fn clear_expected_exception(env: &mut Env<'_>) -> bool {
    if !env.exception_check() {
        return true;
    }
    let Some(throwable) = env.exception_occurred() else {
        return false;
    };
    env.exception_clear();
    let expected = [
        jni_str!("java/lang/IllegalArgumentException"),
        jni_str!("java/lang/IllegalStateException"),
        jni_str!("java/lang/ClassNotFoundException"),
        jni_str!("java/lang/NoSuchMethodError"),
    ]
    .iter()
    .try_fold(false, |matched, class| {
        if matched {
            Ok(true)
        } else {
            env.is_instance_of(&throwable, *class)
        }
    });
    match expected {
        Ok(true) => true,
        _ => {
            // A failed classification may itself leave an exception. Restore the
            // original throwable, not the secondary lookup failure.
            if env.exception_check() {
                env.exception_clear();
            }
            let _ = env.throw(&throwable);
            false
        }
    }
}
fn bridge_error(env: &mut Env<'_>) -> PlaybackError {
    if clear_expected_exception(env) {
        PlaybackError::BridgeFailed
    } else {
        PlaybackError::JavaExceptionPending
    }
}
fn with_vm<T>(vm: &JavaVM, operation: impl FnOnce(&mut Env<'_>) -> Result<T>) -> Result<T> {
    // The default JNI attachment policy catches post-call exceptions. Preserve a pending
    // unexpected throwable instead; do not even push a local frame until the precheck passes.
    vm.attach_current_thread_with_config(
        || AttachConfig::new().exceptions_policy(AttachmentExceptionPolicy::Ignore),
        None,
        |env| {
            if env.exception_check() {
                return Err(PlaybackError::JavaExceptionPending);
            }
            env.with_local_frame(32, operation)
        },
    )
}
fn load_class<'a>(env: &mut Env<'a>, context: &JObject<'_>, name: &str) -> Result<JClass<'a>> {
    let loader = env
        .call_method(
            context,
            jni_str!("getClassLoader"),
            jni_sig!("()Ljava/lang/ClassLoader;"),
            &[],
        )
        .and_then(|v| v.l())
        .map_err(|_| bridge_error(env))?;
    let name = env.new_string(name).map_err(|_| bridge_error(env))?;
    let name_obj: JObject = name.into();
    let class = env
        .call_method(
            &loader,
            jni_str!("loadClass"),
            jni_sig!("(Ljava/lang/String;)Ljava/lang/Class;"),
            &[JValue::Object(&name_obj)],
        )
        .and_then(|v| v.l())
        .map_err(|_| bridge_error(env))?;
    JClass::cast_local(env, class).map_err(|_| bridge_error(env))
}

/// Bootstrap executes on a bounded worker queue; polling never blocks the Looper.
#[derive(Default)]
struct AttachState {
    result: Option<Result<AndroidRuntime>>,
    waker: Option<Waker>,
}
pub struct AttachTicket(Arc<Mutex<AttachState>>);
impl AttachTicket {
    pub fn poll(&self) -> Result<Option<AndroidRuntime>> {
        self.0
            .lock()
            .map_err(|_| PlaybackError::BridgeFailed)?
            .result
            .take()
            .transpose()
    }
}
impl Future for AttachTicket {
    type Output = Result<AndroidRuntime>;
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let Ok(mut state) = self.0.lock() else {
            return Poll::Ready(Err(PlaybackError::BridgeFailed));
        };
        if let Some(result) = state.result.take() {
            Poll::Ready(result)
        } else {
            state.waker = Some(cx.waker().clone());
            Poll::Pending
        }
    }
}
#[derive(Clone)]
pub struct AndroidRuntime {
    inner: Arc<RuntimeInner>,
}
struct RuntimeInner {
    vm: JavaVM,
    class: Global<JClass<'static>>,
    token: i64,
    minor: i32,
}
impl AndroidRuntime {
    /// Call from a normal Android bootstrap with a live application or activity context.
    pub fn attach(env: &mut Env<'_>, context: &JObject<'_>) -> Result<AttachTicket> {
        Self::attach_minor(env, context, wire::MINOR)
    }
    /// Require wire 1.1 selected-output support before creating or accessing media.
    pub fn attach_selected(env: &mut Env<'_>, context: &JObject<'_>) -> Result<AttachTicket> {
        Self::attach_minor(env, context, wire::SELECTED_MINOR)
    }
    /// Require the opt-in standard format aggregate and typed source envelope.
    pub fn attach_standard(env: &mut Env<'_>, context: &JObject<'_>) -> Result<AttachTicket> {
        Self::attach_minor(env, context, wire::STANDARD_MINOR)
    }
    /// Require the explicit host-bound original-DSD transport intent (wire 1.3).
    pub fn attach_dsd(env: &mut Env<'_>, context: &JObject<'_>) -> Result<AttachTicket> {
        Self::attach_minor(env, context, wire::DSD_MINOR)
    }
    /// Require the instance-scoped late-cleanup proof schema (wire 1.4).
    pub fn attach_retirement(env: &mut Env<'_>, context: &JObject<'_>) -> Result<AttachTicket> {
        Self::attach_minor(env, context, wire::RETIREMENT_MINOR)
    }
    /// Require the additive platform DRM host binding and direct-route schema.
    pub fn attach_platform_drm(env: &mut Env<'_>, context: &JObject<'_>) -> Result<AttachTicket> {
        Self::attach_minor(env, context, wire::PLATFORM_DRM_MINOR)
    }
    /// Require the configured wire lane; no legacy downgrade is attempted.
    pub fn attach_configured(env: &mut Env<'_>, context: &JObject<'_>) -> Result<AttachTicket> {
        Self::attach_minor(env, context, wire::CONFIGURED_MINOR)
    }
    fn attach_minor(env: &mut Env<'_>, context: &JObject<'_>, minor: i32) -> Result<AttachTicket> {
        if env.exception_check() {
            return Err(PlaybackError::JavaExceptionPending);
        }
        dispatcher()?;
        let vm = env.get_java_vm().map_err(|_| bridge_error(env))?;
        let context = env.new_global_ref(context).map_err(|_| bridge_error(env))?;
        let state = Arc::new(Mutex::new(AttachState::default()));
        let completed = state.clone();
        attach_worker()
            .try_send(Box::new(move || {
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let worker_vm = vm.clone();
                    with_vm(&worker_vm, |env| -> Result<AndroidRuntime> {
                        let _guard = registration_lock()
                            .lock()
                            .map_err(|_| PlaybackError::BridgeFailed)?;
                        let runtime = load_class(env, context.as_ref(), wire::RUNTIME_CLASS)?;
                        let callback = load_class(env, context.as_ref(), wire::CALLBACK_CLASS)?;
                        let prior = {
                            let records = registered_classes()
                                .lock()
                                .map_err(|_| PlaybackError::BridgeFailed)?;
                            let mut found = None;
                            for record in records.iter() {
                                if env
                                    .is_same_object(&record.class, &callback)
                                    .map_err(|_| bridge_error(env))?
                                {
                                    found = Some(record.result.clone());
                                    break;
                                }
                            }
                            found
                        };
                        if let Some(result) = prior {
                            result?;
                        } else {
                            let retained = env
                                .new_global_ref(&callback)
                                .map_err(|_| bridge_error(env))?;
                            let index = {
                                let mut records = registered_classes()
                                    .lock()
                                    .map_err(|_| PlaybackError::BridgeFailed)?;
                                if records.len() >= 64 {
                                    return Err(PlaybackError::ResourceLimit);
                                }
                                let index = records.len();
                                // Retain before RegisterNatives, including any unwind or failed commit.
                                records.push(RegistrationRecord {
                                    class: retained,
                                    result: Err(PlaybackError::BridgeFailed),
                                });
                                index
                            };
                            let cookie = (&IMAGE_COOKIE as *const u8 as usize as i64) & i64::MAX;
                            let mut claim = 0;
                            let registration = std::panic::catch_unwind(
                                std::panic::AssertUnwindSafe(|| -> Result<()> {
                                    claim = env
                                        .call_static_method(
                                            &runtime,
                                            jni_str!("claimRegistration"),
                                            jni_sig!("(JII)J"),
                                            &[
                                                JValue::Long(cookie),
                                                JValue::Int(wire::MAJOR),
                                                JValue::Int(minor),
                                            ],
                                        )
                                        .and_then(|v| v.j())
                                        .map_err(|_| bridge_error(env))?;
                                    if claim == i64::MIN || claim == 0 {
                                        Err(PlaybackError::IncompatibleRuntime)
                                    } else if claim > 0 {
                                        unsafe {
                                            env.register_native_methods(&callback, &methods())
                                        }
                                        .map_err(|_| bridge_error(env))?;
                                        env.call_static_method(
                                            &runtime,
                                            jni_str!("commitRegistration"),
                                            jni_sig!("(J)V"),
                                            &[JValue::Long(claim)],
                                        )
                                        .map_err(|_| bridge_error(env))?;
                                        Ok(())
                                    } else {
                                        Ok(())
                                    }
                                }),
                            )
                            .unwrap_or(Err(PlaybackError::BridgeFailed));
                            if registration.is_err() && claim > 0 {
                                if clear_expected_exception(env) {
                                    let _ = env.call_static_method(
                                        &runtime,
                                        jni_str!("abortRegistration"),
                                        jni_sig!("(JI)V"),
                                        &[JValue::Long(claim), JValue::Int(wire::BRIDGE_FAILED)],
                                    );
                                    let _ = clear_expected_exception(env);
                                }
                            }
                            if claim == i64::MIN {
                                // No native table was registered; do not poison a later legacy attach.
                                registered_classes()
                                    .lock()
                                    .map_err(|_| PlaybackError::BridgeFailed)?
                                    .remove(index);
                                return Err(PlaybackError::IncompatibleRuntime);
                            }
                            registered_classes()
                                .lock()
                                .map_err(|_| PlaybackError::BridgeFailed)?[index]
                                .result = registration.clone();
                            registration?;
                        }
                        let token = env
                            .call_static_method(
                                &runtime,
                                jni_str!("attach"),
                                jni_sig!("(Landroid/content/Context;II)J"),
                                &[
                                    JValue::Object(context.as_ref()),
                                    JValue::Int(wire::MAJOR),
                                    JValue::Int(minor),
                                ],
                            )
                            .and_then(|v| v.j())
                            .map_err(|_| bridge_error(env))?;
                        if token <= 0 {
                            return Err(if minor > wire::MINOR {
                                PlaybackError::IncompatibleRuntime
                            } else {
                                PlaybackError::RuntimeUnavailable
                            });
                        }
                        let class = env
                            .new_global_ref(&runtime)
                            .map_err(|_| bridge_error(env))?;
                        Ok(AndroidRuntime {
                            inner: Arc::new(RuntimeInner {
                                vm: vm.clone(),
                                class,
                                token,
                                minor,
                            }),
                        })
                    })
                }))
                .unwrap_or(Err(PlaybackError::BridgeFailed));
                let wake = if let Ok(mut state) = completed.lock() {
                    state.result = Some(outcome);
                    state.waker.take()
                } else {
                    None
                };
                if let Some(waker) = wake {
                    waker.wake();
                }
            }))
            .map_err(|_| PlaybackError::ResourceLimit)?;
        Ok(AttachTicket(state))
    }
}

fn status(code: i32) -> Result<()> {
    match code {
        wire::ACK | wire::DUPLICATE => Ok(()),
        wire::INVALID => Err(PlaybackError::InvalidInput),
        wire::UNAVAILABLE => Err(PlaybackError::RuntimeUnavailable),
        wire::OVERFLOW => Err(PlaybackError::QueueOverflow),
        wire::NOT_BUILT => Err(PlaybackError::NotBuilt),
        _ => Err(PlaybackError::BridgeFailed),
    }
}
impl RuntimeInner {
    fn invoke(
        &self,
        name: &'static jni::strings::JNIStr,
        signature: jni::signature::MethodSignature<'static, 'static>,
        args: &[JValue<'_>],
    ) -> Result<i32> {
        with_vm(&self.vm, |env| {
            env.call_static_method(&self.class, name, &signature, args)
                .and_then(|v| v.i())
                .map_err(|_| bridge_error(env))
        })
    }
    fn submit(&self, player: i64, bytes: &[u8]) -> Result<()> {
        with_vm(&self.vm, |env| {
            let array = env
                .byte_array_from_slice(bytes)
                .map_err(|_| bridge_error(env))?;
            let array_obj: JObject = array.into();
            let code = env
                .call_static_method(
                    &self.class,
                    jni_str!("submit"),
                    jni_sig!("(JJ[B)I"),
                    &[
                        JValue::Long(self.token),
                        JValue::Long(player),
                        JValue::Object(&array_obj),
                    ],
                )
                .and_then(|v| v.i())
                .map_err(|_| bridge_error(env))?;
            status(code)
        })
    }
    fn abort(&self, player: i64) {
        let result = self.invoke(
            jni_str!("abortPlayback"),
            jni_sig!("(JJI)I"),
            &[
                JValue::Long(self.token),
                JValue::Long(player),
                JValue::Int(wire::BRIDGE_FAILED),
            ],
        );
        if result == Ok(wire::EMPTY_ABORTED) {
            let removed = registry()
                .lock()
                .ok()
                .and_then(|mut map| map.remove(&(self.token, player)));
            drop(removed);
        }
    }
}
impl Drop for RuntimeInner {
    fn drop(&mut self) {
        let _ = self.invoke(
            jni_str!("releaseRuntime"),
            jni_sig!("(J)I"),
            &[JValue::Long(self.token)],
        );
    }
}
/// A player is usable after its BUILT event has been observed through `poll`.
pub struct Playback {
    runtime: Arc<RuntimeInner>,
    token: i64,
    mailbox: PlayerLease,
    submission: Submission,
    built: bool,
    closing: bool,
    selected_mode: bool,
    standard_mode: bool,
    last_sequence: u64,
    deferred_snapshot: Option<crate::PlaybackSnapshot>,
    selected: Option<crate::SelectedUsbSnapshot>,
    dsd: Option<crate::OriginalDsdSnapshot>,
    dsd_conversion: Option<crate::DsdConvertedPcmSnapshot>,
    platform_drm: Option<crate::PlatformDrmSnapshot>,
    control_results: std::collections::VecDeque<crate::ControlResult>,
    drm_visits: Vec<crate::PlatformDrmVisitDetail>,
    configured_mode: bool,
    configured_signal: Option<crate::ConfiguredSignalSnapshot>,
    configured_signal_revision: u64,
}
impl AndroidRuntime {
    pub fn create(&self) -> Result<Playback> {
        self.create_with_output(wire::CREATE, 0)
    }
    pub fn create_recording(&self) -> Result<Playback> {
        self.create_with_output(wire::CREATE, 1)
    }
    /// Force the SDK direct USB selector, using only already-granted Android USB permission.
    pub fn create_selected_usb(&self, policy: crate::SelectedUsbPolicy) -> Result<Playback> {
        if self.inner.minor < wire::SELECTED_MINOR {
            return Err(PlaybackError::IncompatibleRuntime);
        }
        self.create_with_output(
            wire::CREATE_SELECTED,
            (policy.allow_conversion as u64)
                | ((policy.allow_widening as u64) << 1)
                | ((policy.require_hardware_volume as u64) << 2),
        )
    }
    /// Opt into the standard aggregate with ordinary Android PCM output.
    pub fn create_standard_android(&self) -> Result<Playback> {
        if self.inner.minor < wire::STANDARD_MINOR {
            return Err(PlaybackError::IncompatibleRuntime);
        }
        self.create_with_output(wire::CREATE_STANDARD, 0)
    }
    /// Opt into the same aggregate with the strict configured USB PCM selector.
    pub fn create_standard_selected_usb(
        &self,
        policy: crate::SelectedUsbPolicy,
    ) -> Result<Playback> {
        if self.inner.minor < wire::STANDARD_MINOR {
            return Err(PlaybackError::IncompatibleRuntime);
        }
        let flags = 1
            | ((policy.allow_conversion as u64) << 1)
            | ((policy.allow_widening as u64) << 2)
            | ((policy.require_hardware_volume as u64) << 3);
        self.create_with_output(wire::CREATE_STANDARD, flags)
    }
    /// Use the standard aggregate with a host-Application-bound exact DSD DAC.
    pub fn create_standard_dsd(
        &self,
        intent: crate::DsdTransportIntent,
        pcm: crate::DsdPcmRoute,
    ) -> Result<Playback> {
        if self.inner.minor < wire::DSD_MINOR {
            return Err(PlaybackError::IncompatibleRuntime);
        }
        let flags = match pcm {
            crate::DsdPcmRoute::Android => 0,
            crate::DsdPcmRoute::SelectedUsb(policy) => {
                8 | ((policy.allow_conversion as u64) << 4)
                    | ((policy.allow_widening as u64) << 5)
                    | ((policy.require_hardware_volume as u64) << 6)
            }
        };
        self.create_with_output(wire::CREATE_DSD_STANDARD, intent.wire() | flags)
    }
    /// A host binding supplies the MediaItem DRM configuration and optional provider.
    /// Android playback does not require opting in to the preferred direct route.
    pub fn create_standard_platform_drm(
        &self,
        route: crate::PlatformDrmRoute,
        binding: crate::PlatformDrmBinding,
    ) -> Result<Playback> {
        self.create_standard_platform_drm_with_pcm_policy(
            route,
            binding,
            crate::PlatformDrmPcmPolicy::default(),
        )
    }
    pub fn create_standard_platform_drm_with_pcm_policy(
        &self,
        route: crate::PlatformDrmRoute,
        binding: crate::PlatformDrmBinding,
        policy: crate::PlatformDrmPcmPolicy,
    ) -> Result<Playback> {
        if self.inner.minor < wire::PLATFORM_DRM_MINOR {
            return Err(PlaybackError::IncompatibleRuntime);
        }
        let route_flags = match route {
            crate::PlatformDrmRoute::Android => 0,
            crate::PlatformDrmRoute::DirectUsbPreferPlatformSecurity => 1,
            crate::PlatformDrmRoute::DirectUsbPreferL3 => 3,
        };
        let flags = if route_flags == 0 {
            0
        } else {
            route_flags
                | ((policy.allow_conversion as u64) << 2)
                | ((policy.allow_widening as u64) << 3)
                | ((policy.require_hardware_volume as u64) << 4)
                | ((policy.allow_float_to_24 as u64) << 5)
        };
        self.create_with_binding(
            wire::CREATE_PLATFORM_DRM,
            flags,
            binding == crate::PlatformDrmBinding::ApplicationHost,
        )
    }
    /// Create a configured player with a fresh Kotlin-owned host binding. The binding
    /// contains Android route and optional source authority, never raw wire credentials.
    pub fn create_configured_playback(
        &self,
        env: &mut Env<'_>,
        options: &crate::ConfiguredPlaybackOptions,
    ) -> Result<Playback> {
        self.create_configured_internal(env, None, options)
    }
    /// Supply an already-created host binding; ordinary callers use the Application host path.
    pub fn create_configured_playback_with_binding(
        &self,
        env: &mut Env<'_>,
        binding: &JObject<'_>,
        options: &crate::ConfiguredPlaybackOptions,
    ) -> Result<Playback> {
        if binding.is_null() {
            return Err(PlaybackError::InvalidInput);
        }
        self.create_configured_internal(env, Some(binding), options)
    }
    fn create_configured_internal(
        &self,
        env: &mut Env<'_>,
        binding: Option<&JObject<'_>>,
        options: &crate::ConfiguredPlaybackOptions,
    ) -> Result<Playback> {
        if self.inner.minor != wire::CONFIGURED_MINOR {
            return Err(PlaybackError::IncompatibleRuntime);
        }
        // Validate all public intent before allocating a runtime reservation.
        super::commands::encode_configured(crate::CommandId::new(1)?, options, 1)?;
        let binding = match binding {
            Some(binding) => Some(env.new_global_ref(binding).map_err(|_| bridge_error(env))?),
            None => None,
        };
        with_vm(&self.inner.vm, |env| {
            for (name, signature) in [
                (jni_str!("reservePlaybackConfigured"), jni_sig!("(JJ)J")),
                (
                    jni_str!("bindConfiguredPlayback"),
                    jni_sig!("(JJLdev/usbdac/player/runtime/RustConfiguredPlaybackBinding;)J"),
                ),
                (jni_str!("configuredCapabilities"), jni_sig!("(J)[B")),
                (jni_str!("registerConfiguredPlayback"), jni_sig!("(JJ[B)J")),
            ] {
                match env.get_static_method_id(&self.inner.class, name, signature) {
                    Ok(_) => (),
                    Err(jni::errors::Error::MethodNotFound { .. }) => {
                        return Err(PlaybackError::IncompatibleRuntime)
                    }
                    Err(_) => return Err(bridge_error(env)),
                }
            }
            let object = env
                .call_static_method(
                    &self.inner.class,
                    jni_str!("configuredCapabilities"),
                    jni_sig!("(J)[B"),
                    &[JValue::Long(self.inner.token)],
                )
                .and_then(|v| v.l())
                .map_err(|_| bridge_error(env))?;
            if object.is_null() {
                return Err(PlaybackError::UnsupportedCapability);
            }
            let array = JByteArray::cast_local(env, object).map_err(|_| bridge_error(env))?;
            if array.len(env).map_err(|_| bridge_error(env))? > 4096 {
                return Err(PlaybackError::BridgeFailed);
            }
            let bytes = env
                .convert_byte_array(&array)
                .map_err(|_| bridge_error(env))?;
            let cap: serde_json::Value =
                serde_json::from_slice(&bytes).map_err(|_| PlaybackError::BridgeFailed)?;
            let map = cap.as_object().ok_or(PlaybackError::BridgeFailed)?;
            if map.get("schemaVersion").and_then(|v| v.as_u64()) != Some(1) {
                return Err(PlaybackError::UnsupportedCapability);
            }
            if map.len() != 10 {
                return Err(PlaybackError::BridgeFailed);
            }
            let flag = |key: &str| -> Result<bool> {
                map.get(key)
                    .and_then(|v| v.as_bool())
                    .ok_or(PlaybackError::BridgeFailed)
            };
            let configured = flag("configured")?;
            let standard = flag("standard")?;
            let selected = flag("selectedUsb")?;
            let digital = flag("digital")?;
            let iec = flag("iec")?;
            let dsd = flag("dsd")?;
            let drm = flag("drm")?;
            let _controls = flag("controls")?;
            let codecs = map
                .get("codecs")
                .and_then(|v| v.as_object())
                .ok_or(PlaybackError::BridgeFailed)?;
            if codecs.len() != 2
                || ["AC3", "EAC3_BASE"].iter().any(|k| {
                    !matches!(
                        codecs.get(*k).and_then(|v| v.as_str()),
                        Some("available" | "unavailable" | "qualification_missing")
                    )
                })
            {
                return Err(PlaybackError::BridgeFailed);
            }
            if !configured || !standard || matches!(options.pcm, crate::ConfiguredPcmOutput::SelectedUsb(_) | crate::ConfiguredPcmOutput::PreferredUsb(_)) && !selected ||
                (!matches!(options.digital, crate::AndroidDigitalPolicy::Disabled) || matches!(options.pcm, crate::ConfiguredPcmOutput::Android(crate::AndroidPcmEndpointIntent::SelectedDigital | crate::AndroidPcmEndpointIntent::SelectedDigitalWithPcm16Conversion))) && !digital || options.custom_iec.enabled && !iec ||
                options.input.dsd != crate::ConfiguredDsdInputIntent::StandardPcmDefault && !dsd ||
                (options.input.drm_binding != crate::PlatformDrmBinding::Media3Default || options.input.drm_route != crate::ConfiguredDrmRoute::FollowPcm) && !drm {
                return Err(PlaybackError::UnsupportedCapability);
            }
            for codec in &options.custom_iec.codecs {
                let name = match codec {
                    crate::ConfiguredIecCodec::Ac3 => "AC3",
                    crate::ConfiguredIecCodec::Eac3Base => "EAC3_BASE",
                };
                if codecs.get(name).and_then(|v| v.as_str()) != Some("available") {
                    return Err(PlaybackError::UnsupportedCapability);
                }
            }
            Ok(())
        })?;
        let submission = Submission::default();
        let mailbox = Arc::new(Mailbox::default());
        let token = submission.send(|id| {
            let token = with_vm(&self.inner.vm, |env| {
                env.call_static_method(
                    &self.inner.class,
                    jni_str!("reservePlaybackConfigured"),
                    jni_sig!("(JJ)J"),
                    &[JValue::Long(self.inner.token), JValue::Long(id)],
                )
                .and_then(|v| v.j())
                .map_err(|_| bridge_error(env))
            })?;
            if token <= 0 {
                return Err(PlaybackError::ResourceLimit);
            }
            if !insert(
                self.inner.clone(),
                token,
                mailbox.clone(),
                wire::CONFIGURED_MINOR,
                true,
            ) {
                self.inner.abort(token);
                return Err(PlaybackError::BridgeFailed);
            }
            let request =
                super::commands::encode_configured(crate::CommandId::new(id)?, options, 1)?;
            let binding_token = match with_vm(&self.inner.vm, |env| {
                if let Some(binding) = &binding {
                    env.call_static_method(
                        &self.inner.class,
                        jni_str!("bindConfiguredPlayback"),
                        jni_sig!("(JJLdev/usbdac/player/runtime/RustConfiguredPlaybackBinding;)J"),
                        &[
                            JValue::Long(self.inner.token),
                            JValue::Long(token),
                            JValue::Object(binding.as_ref()),
                        ],
                    )
                    .and_then(|v| v.j())
                    .map_err(|_| bridge_error(env))
                } else {
                    let array = env
                        .byte_array_from_slice(&request)
                        .map_err(|_| bridge_error(env))?;
                    let object = JObject::from(array);
                    env.call_static_method(
                        &self.inner.class,
                        jni_str!("registerConfiguredPlayback"),
                        jni_sig!("(JJ[B)J"),
                        &[
                            JValue::Long(self.inner.token),
                            JValue::Long(token),
                            JValue::Object(&object),
                        ],
                    )
                    .and_then(|v| v.j())
                    .map_err(|_| bridge_error(env))
                }
            }) {
                Ok(n) if n > 0 => n,
                Ok(-1) => {
                    self.inner.abort(token);
                    return Err(PlaybackError::ConfiguredUnavailable(
                        crate::ConfiguredPlaybackUnavailable::MissingHost,
                    ));
                }
                Ok(_) => {
                    self.inner.abort(token);
                    return Err(PlaybackError::StaleBinding);
                }
                Err(error) => {
                    self.inner.abort(token);
                    return Err(error);
                }
            };
            let command = match super::commands::encode_configured(
                crate::CommandId::new(id)?,
                options,
                binding_token,
            ) {
                Ok(command) => command,
                Err(error) => {
                    self.inner.abort(token);
                    return Err(error);
                }
            };
            if let Err(error) = self.inner.submit(token, &command) {
                self.inner.abort(token);
                return Err(error);
            }
            Ok(token)
        })?;
        Ok(Playback {
            runtime: self.inner.clone(),
            token,
            mailbox,
            submission,
            built: false,
            closing: false,
            selected_mode: matches!(
                options.pcm,
                crate::ConfiguredPcmOutput::SelectedUsb(_)
                    | crate::ConfiguredPcmOutput::PreferredUsb(_)
            ),
            standard_mode: true,
            last_sequence: 0,
            deferred_snapshot: None,
            selected: None,
            dsd: None,
            dsd_conversion: None,
            platform_drm: None,
            control_results: std::collections::VecDeque::new(),
            drm_visits: Vec::new(),
            configured_mode: true,
            configured_signal: None,
            configured_signal_revision: 0,
        })
    }
    /// Retry closing a configured host binding rejected before adoption.
    pub fn retry_configured_binding_retirement(&self) -> Result<()> {
        if self.inner.minor != wire::CONFIGURED_MINOR {
            return Err(PlaybackError::IncompatibleRuntime);
        }
        let code = self.inner.invoke(
            jni_str!("retryConfiguredBindingRetirement"),
            jni_sig!("(J)I"),
            &[JValue::Long(self.inner.token)],
        )?;
        match code {
            wire::ACK | wire::DUPLICATE => Ok(()),
            wire::UNAVAILABLE => Err(PlaybackError::RetirementUnresolved),
            _ => Err(PlaybackError::BridgeFailed),
        }
    }
    /// Retry a host binding retirement that failed before the binding could be adopted.
    pub fn retry_platform_drm_retirement(&self) -> Result<()> {
        if self.inner.minor < wire::PLATFORM_DRM_MINOR {
            return Err(PlaybackError::IncompatibleRuntime);
        }
        let status = with_vm(&self.inner.vm, |env| {
            env.call_static_method(
                &self.inner.class,
                jni_str!("retryPlatformDrmRetirement"),
                jni_sig!("(J)I"),
                &[JValue::Long(self.inner.token)],
            )
            .and_then(|v| v.i())
            .map_err(|_| bridge_error(env))
        })?;
        match status {
            wire::ACK | wire::DUPLICATE => Ok(()),
            wire::UNAVAILABLE => Err(PlaybackError::RetirementUnresolved),
            _ => Err(PlaybackError::BridgeFailed),
        }
    }
    fn create_with_output(&self, kind: u8, value: u64) -> Result<Playback> {
        self.create_with_binding(kind, value, false)
    }
    fn create_with_binding(&self, kind: u8, value: u64, host: bool) -> Result<Playback> {
        let submission = Submission::default();
        let mailbox = Arc::new(Mailbox::default());
        let token = submission.send(|id| {
            let token = with_vm(&self.inner.vm, |env| {
                env.call_static_method(
                    &self.inner.class,
                    if self.inner.minor >= wire::PLATFORM_DRM_MINOR {
                        jni_str!("reservePlaybackPlatformDrm")
                    } else if self.inner.minor >= wire::RETIREMENT_MINOR {
                        jni_str!("reservePlaybackRetirement")
                    } else if kind == wire::CREATE_DSD_STANDARD {
                        jni_str!("reservePlaybackDsdStandard")
                    } else if kind == wire::CREATE_STANDARD {
                        jni_str!("reservePlaybackStandard")
                    } else if kind == wire::CREATE_SELECTED {
                        jni_str!("reservePlaybackSelected")
                    } else {
                        jni_str!("reservePlayback")
                    },
                    jni_sig!("(JJ)J"),
                    &[JValue::Long(self.inner.token), JValue::Long(id)],
                )
                .and_then(|v| v.j())
                .map_err(|_| bridge_error(env))
            })?;
            if token <= 0 {
                return Err(PlaybackError::ResourceLimit);
            }
            let reservation_minor = if self.inner.minor >= wire::PLATFORM_DRM_MINOR {
                wire::PLATFORM_DRM_MINOR
            } else if self.inner.minor >= wire::RETIREMENT_MINOR {
                wire::RETIREMENT_MINOR
            } else if kind == wire::CREATE_DSD_STANDARD {
                wire::DSD_MINOR
            } else if kind == wire::CREATE_STANDARD {
                wire::STANDARD_MINOR
            } else if kind == wire::CREATE_SELECTED {
                wire::SELECTED_MINOR
            } else {
                wire::MINOR
            };
            if !insert(
                self.inner.clone(),
                token,
                mailbox.clone(),
                reservation_minor,
                false,
            ) {
                self.inner.abort(token);
                return Err(PlaybackError::BridgeFailed);
            }
            let host_token = if host {
                match with_vm(&self.inner.vm, |env| {
                    env.call_static_method(
                        &self.inner.class,
                        jni_str!("registerPlatformDrm"),
                        jni_sig!("(JJ)J"),
                        &[JValue::Long(self.inner.token), JValue::Long(token)],
                    )
                    .and_then(|v| v.j())
                    .map_err(|_| bridge_error(env))
                }) {
                    Ok(n) if n > 0 => n,
                    Ok(_) => {
                        self.inner.abort(token);
                        return Err(PlaybackError::TargetUnavailable);
                    }
                    Err(e) => {
                        self.inner.abort(token);
                        return Err(e);
                    }
                }
            } else {
                0
            };
            let command = if kind == wire::CREATE_PLATFORM_DRM {
                super::typed_commands::encode_platform_drm(
                    crate::CommandId::new(id)?,
                    value as u8,
                    host_token,
                )?
            } else {
                super::commands::encode(kind, crate::CommandId::new(id)?, None, Some(value))?
            };
            if let Err(error) = self.inner.submit(token, &command) {
                self.inner.abort(token);
                return Err(error);
            }
            Ok(token)
        })?;
        Ok(Playback {
            runtime: self.inner.clone(),
            token,
            mailbox,
            submission,
            built: false,
            closing: false,
            selected_mode: kind == wire::CREATE_SELECTED
                || (kind == wire::CREATE_STANDARD && value & 1 != 0)
                || (kind == wire::CREATE_DSD_STANDARD && value & 8 != 0),
            standard_mode: kind == wire::CREATE_STANDARD
                || kind == wire::CREATE_DSD_STANDARD
                || kind == wire::CREATE_PLATFORM_DRM,
            last_sequence: 0,
            deferred_snapshot: None,
            selected: None,
            dsd: None,
            dsd_conversion: None,
            platform_drm: None,
            control_results: std::collections::VecDeque::new(),
            drm_visits: Vec::new(),
            configured_mode: false,
            configured_signal: None,
            configured_signal_revision: 0,
        })
    }
}
impl Playback {
    fn command(
        &self,
        kind: u8,
        source: Option<&crate::SourceSpec>,
        value: Option<u64>,
    ) -> Result<()> {
        if !self.built || self.closing {
            return Err(PlaybackError::NotBuilt);
        }
        self.submission.send(|id| {
            let command = super::commands::encode(kind, crate::CommandId::new(id)?, source, value)?;
            self.runtime.submit(self.token, &command)
        })
    }
    pub fn set_source(&self, source: &crate::SourceSpec) -> Result<()> {
        self.command(wire::SET_URI, Some(source), None)
    }
    /// Use an explicitly typed source through the standard Media3 aggregate.
    pub fn set_typed_source(&self, source: &crate::TypedSource) -> Result<()> {
        if !self.standard_mode || !self.built || self.closing {
            return Err(PlaybackError::NotBuilt);
        }
        self.submission.send(|id| {
            let command =
                super::typed_commands::encode_typed_source(crate::CommandId::new(id)?, source)?;
            self.runtime.submit(self.token, &command)
        })
    }
    fn control(&self, kind: u8, revision: i64, value: f64, db: bool) -> Result<crate::CommandId> {
        if self.runtime.minor != wire::CONFIGURED_MINOR {
            return Err(PlaybackError::UnsupportedCapability);
        }
        if !self.built || self.closing {
            return Err(PlaybackError::NotBuilt);
        }
        self.submission.send(|id| {
            let command_id = crate::CommandId::new(id)?;
            let command = if db {
                super::commands::encode_device_db(command_id, revision, value)?
            } else {
                super::commands::encode_control(kind, command_id, revision, value)?
            };
            self.runtime.submit(self.token, &command)?;
            Ok(command_id)
        })
    }
    /// The returned id is queue acceptance; poll for the separate control result.
    pub fn set_player_gain(&self, revision: i64, gain: f32) -> Result<crate::CommandId> {
        self.control(wire::SET_PLAYER_GAIN, revision, gain as f64, false)
    }
    pub fn set_player_muted(&self, revision: i64, muted: bool) -> Result<crate::CommandId> {
        self.control(
            wire::SET_PLAYER_MUTE,
            revision,
            u8::from(muted) as f64,
            false,
        )
    }
    pub fn set_device_fraction(&self, revision: i64, fraction: f64) -> Result<crate::CommandId> {
        self.control(wire::SET_DEVICE_LEVEL, revision, fraction, false)
    }
    pub fn set_device_db(&self, revision: i64, db: f64) -> Result<crate::CommandId> {
        self.control(wire::SET_DEVICE_LEVEL, revision, db, true)
    }
    pub fn set_device_muted(&self, revision: i64, muted: bool) -> Result<crate::CommandId> {
        self.control(
            wire::SET_DEVICE_MUTE,
            revision,
            u8::from(muted) as f64,
            false,
        )
    }
    /// Permanently revoke configured IEC authorization; no re-enable command exists.
    pub fn revoke_custom_iec(&self, revision: i64) -> Result<crate::CommandId> {
        self.control(wire::REVOKE_CUSTOM_IEC, revision, 0.0, false)
    }
    /// Results are populated while polling the playback event stream.
    pub fn take_control_result(&mut self) -> Option<crate::ControlResult> {
        self.control_results.pop_front()
    }
    pub fn prepare(&self) -> Result<()> {
        self.command(wire::PREPARE, None, None)
    }
    pub fn play(&self) -> Result<()> {
        self.command(wire::PLAY, None, None)
    }
    pub fn pause(&self) -> Result<()> {
        self.command(wire::PAUSE, None, None)
    }
    pub fn stop(&self) -> Result<()> {
        self.command(wire::STOP, None, None)
    }
    pub fn seek_ms(&self, value: u64) -> Result<()> {
        self.command(wire::SEEK_MS, None, Some(value))
    }
    pub fn read_recording(&self, max_bytes: u32) -> Result<Option<Vec<u8>>> {
        if !(1..=65536).contains(&max_bytes) {
            return Err(PlaybackError::InvalidInput);
        }
        with_vm(&self.runtime.vm, |env| {
            let object = env
                .call_static_method(
                    &self.runtime.class,
                    jni_str!("recordingRead"),
                    jni_sig!("(JJI)[B"),
                    &[
                        JValue::Long(self.runtime.token),
                        JValue::Long(self.token),
                        JValue::Int(max_bytes as i32),
                    ],
                )
                .and_then(|v| v.l())
                .map_err(|_| bridge_error(env))?;
            if object.is_null() {
                return Ok(None);
            }
            let array = JByteArray::cast_local(env, object).map_err(|_| bridge_error(env))?;
            if array.len(env).map_err(|_| bridge_error(env))? > max_bytes as usize {
                return Err(PlaybackError::BridgeFailed);
            }
            env.convert_byte_array(&array)
                .map(Some)
                .map_err(|_| bridge_error(env))
        })
    }
    /// Dispose only the closed, drained recording buffer. This does not prove stock source retirement.
    pub fn retire_recording(&self) -> Result<()> {
        status(self.runtime.invoke(
            jni_str!("recordingRetire"),
            jni_sig!("(JJ)I"),
            &[JValue::Long(self.runtime.token), JValue::Long(self.token)],
        )?)
    }
    /// Most recent immutable diagnostic from the configured selector, if one has arrived.
    pub fn selected_usb_snapshot(&self) -> Option<&crate::SelectedUsbSnapshot> {
        self.selected.as_ref()
    }
    /// Latest occurrence-bound DSD source progress; counter values are estimates.
    pub fn dsd_snapshot(&self) -> Option<&crate::OriginalDsdSnapshot> {
        self.dsd.as_ref()
    }
    /// Latest fully accounted converted-PCM span; no exact original-bit presentation is implied.
    pub fn dsd_conversion_snapshot(&self) -> Option<&crate::DsdConvertedPcmSnapshot> {
        self.dsd_conversion.as_ref()
    }
    pub fn platform_drm_snapshot(&self) -> Option<&crate::PlatformDrmSnapshot> {
        self.platform_drm.as_ref()
    }
    /// Bounded sanitized visits since the last explicit occurrence reset.
    pub fn platform_drm_visit_details(&self) -> &[crate::PlatformDrmVisitDetail] {
        &self.drm_visits
    }
    /// Latest coherent configured checkpoint; diagnostic IDs are not authority.
    pub fn configured_signal_snapshot(&self) -> Option<&crate::ConfiguredSignalSnapshot> {
        self.configured_signal.as_ref()
    }
    pub fn poll(&mut self) -> Result<Option<crate::PlaybackSnapshot>> {
        if self.mailbox.failed() {
            return Err(PlaybackError::BridgeFailed);
        }
        if let Some(snapshot) = self.deferred_snapshot.take() {
            return Ok(Some(snapshot));
        }
        while let Some(event) = self.mailbox.take_event() {
            if event.len() < 9 {
                return Err(PlaybackError::BridgeFailed);
            }
            let sequence = u64::try_from(i64::from_be_bytes(
                event[1..9]
                    .try_into()
                    .map_err(|_| PlaybackError::BridgeFailed)?,
            ))
            .map_err(|_| PlaybackError::BridgeFailed)?;
            if sequence <= self.last_sequence {
                return Err(PlaybackError::BridgeFailed);
            }
            self.last_sequence = sequence;
            match event.first().copied() {
                Some(wire::BUILT)
                    if event.len() == 17 && event[9..17] == 1_i64.to_be_bytes() && !self.built =>
                {
                    self.built = true
                }
                Some(wire::STATE) => return super::events::decode(&event).map(Some),
                Some(wire::CONTROL_RESULT) if self.runtime.minor == wire::CONFIGURED_MINOR => {
                    if self.control_results.len() >= 64 {
                        return Err(PlaybackError::QueueOverflow);
                    }
                    self.control_results
                        .push_back(super::events::decode_control_result(&event)?);
                }
                Some(wire::SELECTED_CLEAR)
                    if self.selected_mode
                        && self.runtime.minor >= wire::DSD_MINOR
                        && event.len() == 9 =>
                {
                    self.selected = None;
                }
                Some(wire::DSD_CONVERSION)
                    if self.standard_mode && self.runtime.minor >= wire::DSD_MINOR =>
                {
                    self.dsd_conversion = super::events::decode_dsd_conversion(&event)?;
                }
                Some(wire::DSD_EVIDENCE)
                    if self.standard_mode && self.runtime.minor >= wire::DSD_MINOR =>
                {
                    self.dsd = super::events::decode_dsd(&event)?;
                }
                Some(wire::CONFIGURED_SIGNAL_SNAPSHOT)
                    if self.runtime.minor == wire::CONFIGURED_MINOR && self.configured_mode =>
                {
                    let snapshot = super::configured_signal::decode(&event)?;
                    if snapshot.revision <= self.configured_signal_revision {
                        return Err(PlaybackError::BridgeFailed);
                    }
                    self.configured_signal_revision = snapshot.revision;
                    self.configured_signal = if snapshot.active {
                        Some(snapshot)
                    } else {
                        None
                    };
                }
                Some(wire::PLATFORM_DRM_VISIT_DETAIL)
                    if self.runtime.minor == wire::CONFIGURED_MINOR =>
                {
                    match super::events::decode_platform_drm_visit_detail(&event)? {
                        None => self.drm_visits.clear(),
                        Some(detail) => {
                            if let Some(existing) = self.drm_visits.iter_mut().find(|v| {
                                v.occurrence == detail.occurrence
                                    && v.selection_revision == detail.selection_revision
                                    && v.visit_revision == detail.visit_revision
                                    && v.physical_leg_revision == detail.physical_leg_revision
                            }) {
                                *existing = detail;
                            } else {
                                if self.drm_visits.len() >= 32 {
                                    self.drm_visits.remove(0);
                                }
                                self.drm_visits.push(detail);
                            }
                        }
                    }
                }
                Some(wire::PLATFORM_DRM_REPORT)
                    if self.standard_mode && self.runtime.minor >= wire::PLATFORM_DRM_MINOR =>
                {
                    self.platform_drm = super::events::decode_platform_drm(&event)?;
                }
                Some(wire::PLATFORM_RESTART_FAILURE)
                    if self.standard_mode
                        && self.runtime.minor >= wire::PLATFORM_DRM_MINOR
                        && event.len() == 25 =>
                {
                    use crate::PlatformRestartFailureReason as R;
                    let reason = match i64::from_be_bytes(
                        event[9..17]
                            .try_into()
                            .map_err(|_| PlaybackError::BridgeFailed)?,
                    ) {
                        1 => R::OutputRetirementUnavailable,
                        2 => R::OutputRetirementDeadline,
                        3 => R::StopDispatchUnavailable,
                        4 => R::ResourceRetirementUnavailable,
                        5 => R::DecoderRetirementFailed,
                        6 => R::RetirementDeadline,
                        7 => R::RebuildUnavailable,
                        8 => R::TrackRestorationUnavailable,
                        9 => R::Other,
                        10 => R::SourceContinuationUnavailable,
                        _ => return Err(PlaybackError::BridgeFailed),
                    };
                    let code = i64::from_be_bytes(
                        event[17..25]
                            .try_into()
                            .map_err(|_| PlaybackError::BridgeFailed)?,
                    );
                    let original_error_code = if code == -1 {
                        None
                    } else {
                        Some(i32::try_from(code).map_err(|_| PlaybackError::BridgeFailed)?)
                    };
                    return Err(PlaybackError::PlatformRestartFailed {
                        reason,
                        original_error_code,
                    });
                }
                Some(wire::SELECTED) if self.selected_mode => {
                    self.selected = Some(super::events::decode_selected(&event)?);
                }
                Some(wire::OUTPUT_ERROR) if self.selected_mode && event.len() == 17 => {
                    let code = i64::from_be_bytes(
                        event[9..17]
                            .try_into()
                            .map_err(|_| PlaybackError::BridgeFailed)?,
                    );
                    if !(1..=6).contains(&code) {
                        return Err(PlaybackError::BridgeFailed);
                    }
                    // The legacy poll signature remains unchanged; poll_selected exposes the
                    // typed outcome without adding variants to the legacy error enum.
                    return Err(PlaybackError::PlayerFailure(-4000 - code as i32));
                }
                Some(wire::ERROR) if event.len() == 17 => {
                    let code = i64::from_be_bytes(
                        event[9..17]
                            .try_into()
                            .map_err(|_| PlaybackError::BridgeFailed)?,
                    );
                    return Err(PlaybackError::PlayerFailure(
                        i32::try_from(code).map_err(|_| PlaybackError::BridgeFailed)?,
                    ));
                }
                _ => return Err(PlaybackError::BridgeFailed),
            }
        }
        if self.mailbox.read_terminal().is_some() {
            Err(PlaybackError::NotBuilt)
        } else {
            Ok(None)
        }
    }
    /// Poll selected output with explicit permission, route and track outcomes.
    pub fn poll_selected(
        &mut self,
    ) -> std::result::Result<Option<crate::PlaybackSnapshot>, crate::SelectedPlaybackError> {
        use crate::{SelectedOutputFailure as O, SelectedPlaybackError as E};
        if !self.selected_mode {
            return Err(E::Playback(PlaybackError::InvalidInput));
        }
        self.poll().map_err(|error| match error {
            PlaybackError::PlayerFailure(-4001) => E::Output(O::PermissionRequired),
            PlaybackError::PlayerFailure(-4002) => E::Output(O::DeviceLost),
            PlaybackError::PlayerFailure(-4003) => E::Output(O::Unsupported),
            PlaybackError::PlayerFailure(-4004) => E::Output(O::Unavailable),
            PlaybackError::PlayerFailure(-4005) => E::Output(O::NoCompatibleAudioTrack),
            PlaybackError::PlayerFailure(-4006) => E::Output(O::PolicyOrRouteBlocked),
            other => E::Playback(other),
        })
    }
    pub fn next_snapshot(&mut self) -> NextSnapshot<'_> {
        NextSnapshot(self)
    }
    pub fn when_built(&mut self) -> WhenBuilt<'_> {
        WhenBuilt(self)
    }
    pub fn retirement(&mut self) -> Retirement<'_> {
        Retirement(self)
    }
    pub fn close(&mut self) -> Result<()> {
        if self.closing {
            return Ok(());
        }
        self.closing = true;
        if let Some(deadline) = self
            .mailbox
            .start_close_deadline(std::time::Duration::from_secs(2))
        {
            schedule_deadline(deadline);
        }
        status(self.runtime.invoke(
            jni_str!("requestClose"),
            jni_sig!("(JJ)I"),
            &[JValue::Long(self.runtime.token), JValue::Long(self.token)],
        )?)
    }
    pub fn close_outcome(&self) -> Result<Option<crate::CloseOutcome>> {
        if let Some(terminal) = self.mailbox.read_terminal() {
            return Ok(Some(terminal.outcome));
        }
        if !self.closing {
            return Ok(None);
        }
        let receipt = with_vm(&self.runtime.vm, |env| -> Result<Option<Vec<u8>>> {
            let object = env
                .call_static_method(
                    &self.runtime.class,
                    jni_str!("terminalReceipt"),
                    jni_sig!("(JJ)[B"),
                    &[JValue::Long(self.runtime.token), JValue::Long(self.token)],
                )
                .and_then(|v| v.l())
                .map_err(|_| bridge_error(env))?;
            if object.is_null() {
                return Ok(None);
            }
            let array = JByteArray::cast_local(env, object).map_err(|_| bridge_error(env))?;
            if array.len(env).map_err(|_| bridge_error(env))? != 12 {
                return Err(PlaybackError::BridgeFailed);
            }
            env.convert_byte_array(&array)
                .map(Some)
                .map_err(|_| bridge_error(env))
        })?;
        let Some(bytes) = receipt else {
            return Ok(None);
        };
        let sequence = i64::from_be_bytes(
            bytes[..8]
                .try_into()
                .map_err(|_| PlaybackError::BridgeFailed)?,
        );
        let outcome = match i32::from_be_bytes(
            bytes[8..]
                .try_into()
                .map_err(|_| PlaybackError::BridgeFailed)?,
        ) {
            wire::SUCCEEDED => CloseOutcome::Succeeded,
            wire::FAILED => CloseOutcome::Failed,
            wire::UNRESOLVED => CloseOutcome::Unresolved,
            _ => return Err(PlaybackError::BridgeFailed),
        };
        if sequence <= 0 {
            return Err(PlaybackError::BridgeFailed);
        }
        self.mailbox.terminal(Terminal {
            sequence,
            outcome,
            receipt: bytes,
        })?;
        signal_dispatcher();
        Ok(Some(outcome))
    }
}
pub struct NextSnapshot<'a>(&'a mut Playback);
impl Future for NextSnapshot<'_> {
    type Output = Result<crate::PlaybackSnapshot>;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        loop {
            match self.0.poll() {
                Ok(Some(snapshot)) => return Poll::Ready(Ok(snapshot)),
                Err(error) => return Poll::Ready(Err(error)),
                Ok(None) => {
                    if !self.0.mailbox.register_event_waker(cx.waker()) {
                        return Poll::Pending;
                    }
                }
            }
        }
    }
}
pub struct WhenBuilt<'a>(&'a mut Playback);
impl Future for WhenBuilt<'_> {
    type Output = Result<()>;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        loop {
            if self.0.built {
                return Poll::Ready(Ok(()));
            }
            match self.0.poll() {
                Ok(Some(snapshot)) if self.0.built => {
                    self.0.deferred_snapshot = Some(snapshot);
                    return Poll::Ready(Ok(()));
                }
                Ok(None) if self.0.built => return Poll::Ready(Ok(())),
                Ok(Some(_)) => return Poll::Ready(Err(PlaybackError::BridgeFailed)),
                Err(error) => return Poll::Ready(Err(error)),
                _ => {
                    if !self.0.mailbox.register_event_waker(cx.waker()) {
                        return Poll::Pending;
                    }
                }
            }
        }
    }
}
pub struct Retirement<'a>(&'a mut Playback);
impl Future for Retirement<'_> {
    type Output = Result<crate::CloseReceipt>;
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.0.closing {
            return Poll::Ready(Err(PlaybackError::InvalidInput));
        }
        loop {
            if let Some(receipt) = self.0.mailbox.caller_receipt() {
                return Poll::Ready(Ok(receipt));
            }
            if self.0.mailbox.failed() {
                return Poll::Ready(Err(PlaybackError::BridgeFailed));
            }
            if !self.0.mailbox.register_terminal_waker(cx.waker()) {
                return Poll::Pending;
            }
        }
    }
}
impl Drop for Playback {
    fn drop(&mut self) {
        let _ = self.close();
    }
}
