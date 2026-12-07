//! Handles: every `Long` the Java side holds is an id into these tables, never
//! a pointer. A stale or foreign id is an `invalid_argument` error, not a crash.

use once_cell::sync::Lazy;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use usbdac_core::DacCaptureStream;
use usbdac_core::{ConstrainedPcmFormat, Dac, DacStream, Error, PcmLayoutAdmission, StreamFormat};

/// One counter for every kind of handle, so a DAC id is never also a valid
/// stream id.
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, PartialEq, Eq)]
pub struct ReservedId(u64);
impl ReservedId {
    pub fn value(&self) -> u64 {
        self.0
    }
}

fn reserve_from<const N: usize>(counter: &AtomicU64) -> Result<[ReservedId; N], Error> {
    let count =
        u64::try_from(N).map_err(|_| Error::InvalidState("handle namespace exhausted".into()))?;
    if count == 0 {
        return Err(Error::InvalidArgument("empty handle reservation".into()));
    }
    let first = counter
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |first| {
            let end = first.checked_add(count)?;
            (first > 0 && end <= (i64::MAX as u64) + 1).then_some(end)
        })
        .map_err(|_| Error::InvalidState("handle namespace exhausted".into()))?;
    Ok(std::array::from_fn(|i| ReservedId(first + i as u64)))
}

pub fn reserve_ids<const N: usize>() -> Result<[ReservedId; N], Error> {
    reserve_from(&NEXT_ID)
}

fn reserve_then_from<const N: usize, T, E: From<Error>>(
    counter: &AtomicU64,
    operation: impl FnOnce([ReservedId; N]) -> Result<T, E>,
) -> Result<T, E> {
    operation(reserve_from(counter).map_err(E::from)?)
}

pub fn reserve_then<const N: usize, T, E: From<Error>>(
    operation: impl FnOnce([ReservedId; N]) -> Result<T, E>,
) -> Result<T, E> {
    reserve_then_from(&NEXT_ID, operation)
}

/// Negotiated formats kept per DAC, so `streamOpen` can take a `format_id`.
const FORMATS_KEPT: usize = 16;

/// Each DAC owns a distinct table; tokens share the global handle namespace.
#[derive(Default)]
struct Gen1Snapshots(Vec<(u64, usbdac_core::scarlett::Gen1Readback)>);

struct LayoutBinding<T> {
    id: u64,
    receipt: Arc<T>,
    attempt: Option<Arc<()>>,
}
impl Gen1Snapshots {
    fn remember(&mut self, id: ReservedId, snapshot: usbdac_core::scarlett::Gen1Readback) -> u64 {
        let id = id.value();
        self.0.push((id, snapshot));
        if self.0.len() > 8 {
            self.0.remove(0);
        }
        id
    }
    fn get(&self, id: i64) -> Result<usbdac_core::scarlett::Gen1Readback, Error> {
        let key = u64::try_from(id).map_err(|_| stale("first-generation snapshot", id))?;
        self.0
            .iter()
            .find(|(candidate, _)| *candidate == key)
            .map(|(_, v)| v.clone())
            .ok_or_else(|| stale("first-generation snapshot", id))
    }
}

pub struct DacEntry {
    pub dac: Dac,
    formats: Mutex<Vec<(u64, StreamFormat)>>,
    streams: Mutex<Vec<u64>>,
    routing: Mutex<Vec<(u64, usbdac_core::routing::RoutingSnapshot)>>,
    scarlett_mux: Mutex<Vec<(u64, usbdac_core::scarlett::MuxSnapshot)>>,
    fcp: Mutex<Vec<(u64, usbdac_core::scarlett::FcpReadback)>>,
    gen1: Mutex<Gen1Snapshots>,
    retirement_id: ReservedId,
    retirement_issued: Mutex<bool>,
    layout: Mutex<Option<LayoutBinding<ConstrainedPcmFormat>>>,
    dsd_layout: Mutex<Option<LayoutBinding<usbdac_core::ConstrainedDsdFormat>>>,
}

impl DacEntry {
    pub fn new(dac: Dac, retirement_id: ReservedId) -> Self {
        Self {
            dac,
            formats: Mutex::new(Vec::new()),
            streams: Mutex::new(Vec::new()),
            routing: Mutex::new(Vec::new()),
            scarlett_mux: Mutex::new(Vec::new()),
            fcp: Mutex::new(Vec::new()),
            gen1: Mutex::new(Gen1Snapshots::default()),
            retirement_id,
            retirement_issued: Mutex::new(false),
            layout: Mutex::new(None),
            dsd_layout: Mutex::new(None),
        }
    }

    /// Snapshots never cross DAC owners and disappear with this entry. Bound retained USB
    /// descriptor memory; callers rediscover when an old snapshot has been evicted.
    pub fn remember_routing(
        &self,
        id: ReservedId,
        snapshot: usbdac_core::routing::RoutingSnapshot,
    ) -> Result<u64, Error> {
        // Lock registration through insertion, so close either invalidates this result
        // or has already removed the owner and rejects insertion.
        let dacs = DACS.lock();
        if !dacs
            .values()
            .any(|entry| std::ptr::eq(Arc::as_ptr(entry), self))
        {
            return Err(Error::InvalidState(
                "DAC closed during routing discovery".into(),
            ));
        }
        let id = id.value();
        let mut snapshots = self.routing.lock();
        snapshots.push((id, snapshot));
        if snapshots.len() > 8 {
            snapshots.remove(0);
        }
        Ok(id)
    }

    pub fn routing(&self, id: i64) -> Result<usbdac_core::routing::RoutingSnapshot, Error> {
        let id = u64::try_from(id).map_err(|_| stale("routing snapshot", id))?;
        self.routing
            .lock()
            .iter()
            .find(|(key, _)| *key == id)
            .map(|(_, snapshot)| snapshot.clone())
            .ok_or_else(|| stale("routing snapshot", id as i64))
    }

    /// Retain only native-observed raw banks, scoped to this open DAC owner.
    pub fn remember_scarlett_mux(
        &self,
        id: ReservedId,
        snapshot: usbdac_core::scarlett::MuxSnapshot,
    ) -> Result<u64, Error> {
        let dacs = DACS.lock();
        if !dacs
            .values()
            .any(|entry| std::ptr::eq(Arc::as_ptr(entry), self))
        {
            return Err(Error::InvalidState(
                "DAC closed during Scarlett mux read".into(),
            ));
        }
        let id = id.value();
        let mut snapshots = self.scarlett_mux.lock();
        snapshots.push((id, snapshot));
        if snapshots.len() > 8 {
            snapshots.remove(0);
        }
        Ok(id)
    }

    pub fn scarlett_mux(&self, id: i64) -> Result<usbdac_core::scarlett::MuxSnapshot, Error> {
        let id = u64::try_from(id).map_err(|_| stale("Scarlett mux snapshot", id))?;
        self.scarlett_mux
            .lock()
            .iter()
            .find(|(key, _)| *key == id)
            .map(|(_, snapshot)| snapshot.clone())
            .ok_or_else(|| stale("Scarlett mux snapshot", id as i64))
    }

    /// Retain native-observed FCP state only, bounded to eight snapshots per owner.
    pub fn remember_fcp(
        &self,
        id: ReservedId,
        snapshot: usbdac_core::scarlett::FcpReadback,
    ) -> Result<u64, Error> {
        let dacs = DACS.lock();
        if !dacs
            .values()
            .any(|entry| std::ptr::eq(Arc::as_ptr(entry), self))
        {
            return Err(Error::InvalidState("DAC closed during FCP read".into()));
        }
        let id = id.value();
        let mut snapshots = self.fcp.lock();
        snapshots.push((id, snapshot));
        if snapshots.len() > 8 {
            snapshots.remove(0);
        }
        Ok(id)
    }

    pub fn fcp(&self, id: i64) -> Result<usbdac_core::scarlett::FcpReadback, Error> {
        let key = u64::try_from(id).map_err(|_| stale("FCP snapshot", id))?;
        self.fcp
            .lock()
            .iter()
            .find(|(candidate, _)| *candidate == key)
            .map(|(_, snapshot)| snapshot.clone())
            .ok_or_else(|| stale("FCP snapshot", id))
    }

    /// Only explicitly retained first-generation native readback grants an edit token.
    pub fn remember_gen1(
        &self,
        id: ReservedId,
        snapshot: usbdac_core::scarlett::Gen1Readback,
    ) -> Result<u64, Error> {
        let dacs = DACS.lock();
        if !dacs
            .values()
            .any(|entry| std::ptr::eq(Arc::as_ptr(entry), self))
        {
            return Err(Error::InvalidState(
                "DAC closed during first-generation read".into(),
            ));
        }
        Ok(self.gen1.lock().remember(id, snapshot))
    }

    pub fn gen1(&self, id: i64) -> Result<usbdac_core::scarlett::Gen1Readback, Error> {
        self.gen1.lock().get(id)
    }

    pub fn remember_format(&self, id: ReservedId, format: StreamFormat) -> Result<u64, Error> {
        let dacs = DACS.lock();
        if !dacs
            .values()
            .any(|entry| std::ptr::eq(Arc::as_ptr(entry), self))
        {
            return Err(Error::InvalidState(
                "DAC closed during format negotiation".into(),
            ));
        }
        let id = id.value();
        let mut formats = self.formats.lock();
        formats.push((id, format));
        if formats.len() > FORMATS_KEPT {
            formats.remove(0);
        }
        Ok(id)
    }

    pub fn format(&self, id: u64) -> Option<StreamFormat> {
        self.formats
            .lock()
            .iter()
            .find(|(candidate, _)| *candidate == id)
            .map(|(_, format)| format.clone())
    }

    pub fn add_stream(&self, id: u64) {
        self.streams.lock().push(id);
    }

    pub fn forget_stream(&self, id: u64) {
        self.streams.lock().retain(|candidate| *candidate != id);
    }

    pub fn take_streams(&self) -> Vec<u64> {
        std::mem::take(&mut *self.streams.lock())
    }
}

static DACS: Lazy<Mutex<HashMap<u64, Arc<DacEntry>>>> = Lazy::new(|| Mutex::new(HashMap::new()));

fn registered(dacs: &HashMap<u64, Arc<DacEntry>>, entry: &Arc<DacEntry>) -> bool {
    dacs.values().any(|owner| Arc::ptr_eq(owner, entry))
}

pub fn publish_layout(
    entry: &Arc<DacEntry>,
    id: ReservedId,
    receipt: Arc<ConstrainedPcmFormat>,
) -> Result<(), Error> {
    entry.dac.with_pcm_layout_admission(&receipt, |admission| {
        let dacs = DACS.lock();
        if admission != PcmLayoutAdmission::Admitted || !registered(&dacs, entry) {
            return Err(Error::InvalidState(
                "layout receipt is stale or DAC closed".into(),
            ));
        }
        *entry.layout.lock() = Some(LayoutBinding {
            id: id.value(),
            receipt: receipt.clone(),
            attempt: None,
        });
        Ok(())
    })
}

pub fn publish_dsd_layout(
    entry: &Arc<DacEntry>,
    id: ReservedId,
    receipt: Arc<usbdac_core::ConstrainedDsdFormat>,
) -> Result<(), Error> {
    entry.dac.with_dsd_layout_admission(&receipt, |admission| {
        let dacs = DACS.lock();
        if admission != PcmLayoutAdmission::Admitted || !registered(&dacs, entry) {
            return Err(Error::InvalidState(
                "DSD receipt is stale or DAC closed".into(),
            ));
        }
        *entry.dsd_layout.lock() = Some(LayoutBinding {
            id: id.value(),
            receipt: receipt.clone(),
            attempt: None,
        });
        Ok(())
    })
}
pub struct DsdLayoutAttempt {
    id: u64,
    receipt: Arc<usbdac_core::ConstrainedDsdFormat>,
    marker: Arc<()>,
}
impl DsdLayoutAttempt {
    pub fn receipt(&self) -> &usbdac_core::ConstrainedDsdFormat {
        &self.receipt
    }
}
pub fn reserve_dsd_layout_attempt(
    entry: &Arc<DacEntry>,
    id: i64,
) -> Result<DsdLayoutAttempt, Error> {
    let id = u64::try_from(id).map_err(|_| stale("DSD layout receipt", id))?;
    let dacs = DACS.lock();
    if !registered(&dacs, entry) {
        return Err(Error::InvalidState("DAC closed".into()));
    }
    let (receipt, marker) = begin_binding(&mut entry.dsd_layout.lock(), id)?;
    Ok(DsdLayoutAttempt {
        id,
        receipt,
        marker,
    })
}
pub fn finish_dsd_layout_attempt(entry: &Arc<DacEntry>, attempt: &DsdLayoutAttempt) {
    entry
        .dac
        .with_dsd_layout_admission(&attempt.receipt, |admission| {
            let dacs = DACS.lock();
            if registered(&dacs, entry) {
                finish_binding(
                    &mut entry.dsd_layout.lock(),
                    attempt.id,
                    &attempt.marker,
                    admission == PcmLayoutAdmission::Admitted,
                );
            }
        });
}
pub fn remove_dsd_layout_exact(entry: &Arc<DacEntry>, id: u64) {
    let dacs = DACS.lock();
    if registered(&dacs, entry) {
        remove_binding(&mut entry.dsd_layout.lock(), id);
    }
}

pub struct LayoutSnapshot {
    id: u64,
    receipt: Arc<ConstrainedPcmFormat>,
}
pub fn snapshot_layout(entry: &Arc<DacEntry>) -> Option<LayoutSnapshot> {
    entry.layout.lock().as_ref().map(|binding| LayoutSnapshot {
        id: binding.id,
        receipt: binding.receipt.clone(),
    })
}
pub fn refresh_layout(entry: &Arc<DacEntry>, snapshot: Option<LayoutSnapshot>) {
    if let Some(LayoutSnapshot { id, receipt }) = snapshot {
        entry.dac.with_pcm_layout_admission(&receipt, |admission| {
            let dacs = DACS.lock();
            if registered(&dacs, entry) && admission == PcmLayoutAdmission::NotAdmitted {
                let mut slot = entry.layout.lock();
                remove_binding(&mut slot, id);
            }
        });
    }
}

pub struct LayoutAttempt {
    id: u64,
    receipt: Arc<ConstrainedPcmFormat>,
    marker: Arc<()>,
}
impl LayoutAttempt {
    pub fn receipt(&self) -> &ConstrainedPcmFormat {
        &self.receipt
    }
}

fn begin_binding<T>(
    slot: &mut Option<LayoutBinding<T>>,
    id: u64,
) -> Result<(Arc<T>, Arc<()>), Error> {
    let binding = slot
        .as_mut()
        .filter(|binding| binding.id == id)
        .ok_or_else(|| stale("layout receipt", id as i64))?;
    if binding.attempt.is_some() {
        return Err(Error::Busy);
    }
    let marker = Arc::new(());
    binding.attempt = Some(marker.clone());
    Ok((binding.receipt.clone(), marker))
}

fn finish_binding<T>(
    slot: &mut Option<LayoutBinding<T>>,
    id: u64,
    marker: &Arc<()>,
    admitted: bool,
) {
    let matched = slot.as_ref().is_some_and(|binding| {
        binding.id == id
            && binding
                .attempt
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, marker))
    });
    if matched {
        if admitted {
            slot.as_mut().expect("matched").attempt = None;
        } else {
            *slot = None;
        }
    }
}

fn remove_binding<T>(slot: &mut Option<LayoutBinding<T>>, id: u64) {
    if slot.as_ref().is_some_and(|binding| binding.id == id) {
        *slot = None;
    }
}

pub fn reserve_layout_attempt(entry: &Arc<DacEntry>, id: i64) -> Result<LayoutAttempt, Error> {
    let id = u64::try_from(id).map_err(|_| stale("layout receipt", id))?;
    let dacs = DACS.lock();
    if !registered(&dacs, entry) {
        return Err(Error::InvalidState("DAC closed".into()));
    }
    let mut slot = entry.layout.lock();
    let (receipt, marker) = begin_binding(&mut slot, id)?;
    Ok(LayoutAttempt {
        id,
        receipt,
        marker,
    })
}

pub fn finish_layout_attempt(entry: &Arc<DacEntry>, attempt: &LayoutAttempt) {
    entry
        .dac
        .with_pcm_layout_admission(&attempt.receipt, |admission| {
            let dacs = DACS.lock();
            if !registered(&dacs, entry) {
                return;
            }
            let mut slot = entry.layout.lock();
            finish_binding(
                &mut slot,
                attempt.id,
                &attempt.marker,
                admission == PcmLayoutAdmission::Admitted,
            );
        });
}

pub fn remove_layout_exact(entry: &Arc<DacEntry>, id: u64) {
    let dacs = DACS.lock();
    if registered(&dacs, entry) {
        let mut slot = entry.layout.lock();
        remove_binding(&mut slot, id);
    }
}
/// Stream id to (owning DAC id, stream).
type StreamTable = HashMap<u64, (u64, Arc<DacStream>)>;

static STREAMS: Lazy<Mutex<StreamTable>> = Lazy::new(|| Mutex::new(HashMap::new()));
type CaptureTable = HashMap<u64, (u64, Arc<DacCaptureStream>)>;
static CAPTURES: Lazy<Mutex<CaptureTable>> = Lazy::new(|| Mutex::new(HashMap::new()));

/// Publish both directions under the owner lock. DAC close either collects
/// the complete pair or makes this fail, dropping and retiring both workers.
pub fn insert_duplex(
    dac: &Arc<DacEntry>,
    output: ReservedId,
    input: ReservedId,
    playback: DacStream,
    capture: DacCaptureStream,
) -> Result<(u64, u64), Error> {
    let dacs = DACS.lock();
    let owner = dacs
        .iter()
        .find(|(_, entry)| Arc::ptr_eq(entry, dac))
        .map(|(id, _)| *id)
        .ok_or_else(|| Error::InvalidState("DAC closed while duplex was opening".into()))?;
    let output = output.value();
    let input = input.value();
    STREAMS.lock().insert(output, (owner, Arc::new(playback)));
    CAPTURES.lock().insert(input, (owner, Arc::new(capture)));
    dac.add_stream(output);
    Ok((output, input))
}

pub fn insert_capture(
    dac: &Arc<DacEntry>,
    id: ReservedId,
    stream: DacCaptureStream,
) -> Result<u64, Error> {
    // Keep DAC removal serialized through insertion; a close racing open must
    // either collect this capture or make insertion fail and drop the stream.
    let dacs = DACS.lock();
    let owner = dacs
        .iter()
        .find(|(_, entry)| Arc::ptr_eq(entry, dac))
        .map(|(id, _)| *id)
        .ok_or_else(|| Error::InvalidState("DAC closed while capture was opening".into()))?;
    let id = id.value();
    CAPTURES.lock().insert(id, (owner, Arc::new(stream)));
    Ok(id)
}

pub fn capture(id: i64) -> Result<Arc<DacCaptureStream>, Error> {
    u64::try_from(id)
        .ok()
        .and_then(|id| CAPTURES.lock().get(&id).map(|(_, stream)| stream.clone()))
        .ok_or_else(|| stale("capture", id))
}

pub fn remove_capture(id: i64) -> Result<Arc<DacCaptureStream>, Error> {
    u64::try_from(id)
        .ok()
        .and_then(|id| CAPTURES.lock().remove(&id).map(|(_, stream)| stream))
        .ok_or_else(|| stale("capture", id))
}

/// Call after DAC removal, which prevents further capture handle insertion.
pub fn remove_dac_captures(dac_id: i64) -> Vec<Arc<DacCaptureStream>> {
    let mut table = CAPTURES.lock();
    let ids: Vec<_> = table
        .iter()
        .filter(|(_, (owner, _))| *owner == dac_id as u64)
        .map(|(id, _)| *id)
        .collect();
    ids.into_iter()
        .filter_map(|id| table.remove(&id).map(|(_, stream)| stream))
        .collect()
}

fn stale(kind: &str, id: i64) -> Error {
    Error::InvalidArgument(format!("{kind} handle {id} is not open"))
}

struct RetirementEntry {
    token: usbdac_core::UsbRetirement,
}
fn issue_reserved_retirement<T>(
    table: &mut HashMap<u64, T>,
    id: u64,
    issued: &mut bool,
    make: impl FnOnce() -> T,
) -> Result<u64, Error> {
    match table.entry(id) {
        std::collections::hash_map::Entry::Occupied(_) => Ok(id),
        std::collections::hash_map::Entry::Vacant(entry) => {
            if *issued {
                return Err(Error::InvalidState("retirement handle was released".into()));
            }
            entry.insert(make());
            *issued = true;
            Ok(id)
        }
    }
}
static RETIREMENTS: Lazy<Mutex<HashMap<u64, RetirementEntry>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));

/// Allocate at most one retirement token per live owner, atomically with lookup.
pub fn retirement_token(owner: i64) -> Result<u64, Error> {
    let owner = u64::try_from(owner).map_err(|_| stale("DAC", owner))?;
    let dacs = DACS.lock();
    let entry = dacs.get(&owner).ok_or_else(|| stale("DAC", owner as i64))?;
    let mut tokens = RETIREMENTS.lock();
    let mut issued = entry.retirement_issued.lock();
    let id = entry.retirement_id.value();
    issue_reserved_retirement(&mut tokens, id, &mut issued, || RetirementEntry {
        token: entry.dac.retirement(),
    })
}
fn retirement(token: i64) -> Result<usbdac_core::UsbRetirement, Error> {
    u64::try_from(token)
        .ok()
        .and_then(|id| RETIREMENTS.lock().get(&id).map(|entry| entry.token.clone()))
        .ok_or_else(|| stale("retirement", token))
}
pub fn await_retirement(token: i64) -> Result<bool, Error> {
    Ok(retirement(token)?.wait(std::time::Duration::from_millis(500)))
}
pub fn retirement_routing_report(
    token: i64,
) -> Result<Option<usbdac_core::routing::RoutingHandBackReport>, Error> {
    retirement(token)?.routing_hand_back_report()
}
pub fn release_retirement(token: i64) -> Result<(), Error> {
    if !retirement(token)?.wait(std::time::Duration::ZERO) {
        return Err(Error::InvalidState("USB owner has not retired".into()));
    }
    RETIREMENTS
        .lock()
        .remove(&(token as u64))
        .ok_or_else(|| stale("retirement", token))?;
    Ok(())
}

pub fn insert_dac(id: ReservedId, entry: DacEntry) -> u64 {
    let id = id.value();
    DACS.lock().insert(id, Arc::new(entry));
    id
}

pub fn dac(id: i64) -> Result<Arc<DacEntry>, Error> {
    u64::try_from(id)
        .ok()
        .and_then(|id| DACS.lock().get(&id).cloned())
        .ok_or_else(|| stale("DAC", id))
}

/// Removes a DAC and the streams opened from it; returns the entry (so the
/// caller can close it) and the streams (so they can be closed first).
pub fn remove_dac(id: i64) -> Result<(Arc<DacEntry>, Vec<Arc<DacStream>>), Error> {
    let mut dacs = DACS.lock();
    let entry = u64::try_from(id)
        .ok()
        .and_then(|id| dacs.remove(&id))
        .ok_or_else(|| stale("DAC", id))?;
    *entry.layout.lock() = None;
    *entry.dsd_layout.lock() = None;
    drop(dacs);
    let mut streams = Vec::new();
    let mut table = STREAMS.lock();
    for stream_id in entry.take_streams() {
        if let Some((_, stream)) = table.remove(&stream_id) {
            streams.push(stream);
        }
    }
    Ok((entry, streams))
}

/// Commit under the owner lock: a racing DAC close either collects this stream or rejects it.
pub fn insert_stream(dac: &Arc<DacEntry>, id: ReservedId, stream: DacStream) -> Result<u64, Error> {
    let owners = DACS.lock();
    let owner = owners
        .iter()
        .find(|(_, entry)| Arc::ptr_eq(entry, dac))
        .map(|(id, _)| *id);
    let (owner, stream) = match bind_opened(owner, stream) {
        Ok(pair) => pair,
        Err(stream) => {
            drop(owners);
            drop(stream);
            return Err(Error::InvalidState(
                "DAC closed while playback was opening".into(),
            ));
        }
    };
    let id = id.value();
    STREAMS.lock().insert(id, (owner, Arc::new(stream)));
    dac.add_stream(id);
    Ok(id)
}

fn bind_opened<T>(owner: Option<u64>, stream: T) -> Result<(u64, T), T> {
    match owner {
        Some(owner) => Ok((owner, stream)),
        None => Err(stream),
    }
}

pub fn stream(id: i64) -> Result<Arc<DacStream>, Error> {
    u64::try_from(id)
        .ok()
        .and_then(|id| STREAMS.lock().get(&id).map(|(_, stream)| stream.clone()))
        .ok_or_else(|| stale("stream", id))
}

/// Resolve only a stream registered to this exact DAC owner.
pub fn stream_for_dac(dac: &Arc<DacEntry>, id: i64) -> Result<Arc<DacStream>, Error> {
    let owners = DACS.lock();
    let owner = owners
        .iter()
        .find(|(_, entry)| Arc::ptr_eq(entry, dac))
        .map(|(id, _)| *id)
        .ok_or_else(|| Error::InvalidState("DAC closed during reconfiguration".into()))?;
    let key = u64::try_from(id).map_err(|_| stale("stream", id))?;
    STREAMS
        .lock()
        .get(&key)
        .filter(|(registered, _)| *registered == owner)
        .map(|(_, stream)| stream.clone())
        .ok_or_else(|| Error::InvalidArgument("stream is stale or belongs to another DAC".into()))
}

/// Commit replacement only while both the DAC and old registration still exist.
/// On failure the unregistered replacement drops/closes and cannot become an orphan.
pub fn replace_stream(
    dac: &Arc<DacEntry>,
    previous: i64,
    id: ReservedId,
    stream: DacStream,
) -> Result<(), Error> {
    let owners = DACS.lock();
    let owner = owners
        .iter()
        .find(|(_, entry)| Arc::ptr_eq(entry, dac))
        .map(|(id, _)| *id)
        .ok_or_else(|| Error::InvalidState("DAC closed before replacement registration".into()))?;
    let previous = u64::try_from(previous).map_err(|_| stale("stream", previous))?;
    let mut streams = STREAMS.lock();
    if streams
        .get(&previous)
        .is_none_or(|(registered, _)| *registered != owner)
    {
        return Err(Error::InvalidState(
            "old stream closed during reconfiguration".into(),
        ));
    }
    streams.remove(&previous);
    let id = id.value();
    streams.insert(id, (owner, Arc::new(stream)));
    dac.forget_stream(previous);
    dac.add_stream(id);
    Ok(())
}

pub fn remove_stream(id: i64) -> Result<Arc<DacStream>, Error> {
    let (owner, stream) = u64::try_from(id)
        .ok()
        .and_then(|id| STREAMS.lock().remove(&id))
        .ok_or_else(|| stale("stream", id))?;
    if let Some(entry) = DACS.lock().get(&owner) {
        entry.forget_stream(id as u64);
    }
    Ok(stream)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attempt_completion_is_exact_and_admission_controls_retry() {
        let mut slot = Some(LayoutBinding {
            id: 1,
            receipt: Arc::new("a"),
            attempt: None,
        });
        let (_, first) = begin_binding(&mut slot, 1).unwrap();
        assert!(matches!(begin_binding(&mut slot, 1), Err(Error::Busy)));
        finish_binding(&mut slot, 1, &first, true);
        let (_, second) = begin_binding(&mut slot, 1).unwrap();
        finish_binding(&mut slot, 1, &first, false);
        assert!(matches!(begin_binding(&mut slot, 1), Err(Error::Busy)));
        slot = Some(LayoutBinding {
            id: 2,
            receipt: Arc::new("b"),
            attempt: None,
        });
        finish_binding(&mut slot, 1, &second, false);
        remove_binding(&mut slot, 1);
        assert_eq!(slot.as_ref().unwrap().id, 2);
        let (_, marker) = begin_binding(&mut slot, 2).unwrap();
        finish_binding(&mut slot, 2, &marker, false);
        assert!(slot.is_none());
    }

    #[test]
    fn identical_errors_follow_admission_instead_of_error_name() {
        let mut slot = Some(LayoutBinding {
            id: 9,
            receipt: Arc::new(()),
            attempt: None,
        });
        let same_error = Error::InvalidState("same".into());
        let (_, pre) = begin_binding(&mut slot, 9).unwrap();
        let reported = same_error.clone();
        finish_binding(&mut slot, 9, &pre, true);
        assert_eq!(reported, same_error);
        let (_, post) = begin_binding(&mut slot, 9).unwrap();
        let reported = same_error.clone();
        finish_binding(&mut slot, 9, &post, false);
        assert_eq!(reported, same_error);
        assert!(slot.is_none());
    }

    #[test]
    fn duplicate_open_attempts_reserve_only_once() {
        let slot = Arc::new(Mutex::new(Some(LayoutBinding {
            id: 3,
            receipt: Arc::new(1),
            attempt: None,
        })));
        let barrier = Arc::new(std::sync::Barrier::new(3));
        let workers: Vec<_> = (0..2)
            .map(|_| {
                let slot = slot.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    begin_binding(&mut slot.lock(), 3).is_ok()
                })
            })
            .collect();
        barrier.wait();
        assert_eq!(
            workers
                .into_iter()
                .map(|worker| worker.join().unwrap())
                .filter(|ok| *ok)
                .count(),
            1
        );
    }

    #[test]
    fn late_open_after_owner_removal_returns_payload_for_disposal() {
        struct Payload(Arc<AtomicU64>);
        impl Drop for Payload {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }
        let drops = Arc::new(AtomicU64::new(0));
        let payload = match bind_opened(None, Payload(drops.clone())) {
            Err(payload) => payload,
            Ok(_) => panic!("closed owner accepted"),
        };
        assert_eq!(drops.load(Ordering::Relaxed), 0);
        drop(payload);
        assert_eq!(drops.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn gen1_tokens_are_owner_scoped_bounded_and_reject_invalid_handles() {
        use usbdac_core::scarlett::{Gen1Model, Gen1Readback};
        let snapshot = Gen1Readback {
            model: Gen1Model::Forte,
            controls: vec![],
            source_offsets: [0, 4, 6, 6, 6],
            matrix_sources: 7,
            output_sources: 0,
        };
        let mut owner = Gen1Snapshots::default();
        let foreign = Gen1Snapshots::default();
        let counter = AtomicU64::new(1);
        let [id] = reserve_from::<1>(&counter).unwrap();
        let token = owner.remember(id, snapshot.clone());
        assert_eq!(owner.get(token as i64).unwrap(), snapshot);
        assert!(foreign.get(token as i64).is_err());
        assert!(owner.get(-1).is_err());
        assert!(owner.get(0).is_err());
        for _ in 0..8 {
            let [id] = reserve_from::<1>(&counter).unwrap();
            owner.remember(id, snapshot.clone());
        }
        assert!(owner.get(token as i64).is_err());
        assert_eq!(owner.0.len(), 8);
        let [id] = reserve_from::<1>(&counter).unwrap();
        let fresh = owner.remember(id, snapshot.clone());
        assert_eq!(owner.get(fresh as i64).unwrap(), snapshot);
    }

    #[test]
    fn ids_are_unique_across_kinds_and_stale_ids_are_errors() {
        let counter = AtomicU64::new(1);
        let [a, b] = reserve_from::<2>(&counter).unwrap();
        let (a, b) = (a.value(), b.value());
        assert_ne!(a, b);
        assert!(matches!(dac(a as i64), Err(Error::InvalidArgument(_))));
        assert!(matches!(stream(b as i64), Err(Error::InvalidArgument(_))));
        assert!(matches!(dac(-5), Err(Error::InvalidArgument(_))));
        assert!(matches!(remove_stream(0), Err(Error::InvalidArgument(_))));
        assert!(matches!(capture(a as i64), Err(Error::InvalidArgument(_))));
        assert!(matches!(remove_capture(-1), Err(Error::InvalidArgument(_))));
        assert!(remove_dac_captures(0).is_empty());
        assert!(remove_dac(0).is_err());
        assert!(retirement_token(0).is_err());
        assert!(await_retirement(0).is_err());
        assert!(retirement_routing_report(0).is_err());
        assert!(release_retirement(0).is_err());
    }

    #[test]
    fn namespace_reservations_are_atomic_at_exhaustion() {
        let counter = AtomicU64::new(i64::MAX as u64);
        assert!(reserve_from::<2>(&counter).is_err());
        assert_eq!(counter.load(Ordering::Relaxed), i64::MAX as u64);
        assert_eq!(
            reserve_from::<1>(&counter).unwrap()[0].value(),
            i64::MAX as u64
        );
        assert!(reserve_from::<1>(&counter).is_err());
    }

    #[test]
    fn concurrent_reservations_do_not_overlap() {
        let counter = Arc::new(AtomicU64::new(1));
        let workers: Vec<_> = (0..8)
            .map(|_| {
                let counter = counter.clone();
                std::thread::spawn(move || {
                    reserve_from::<2>(&counter).unwrap().map(|id| id.value())
                })
            })
            .collect();
        let mut ids: Vec<_> = workers
            .into_iter()
            .flat_map(|worker| worker.join().unwrap())
            .collect();
        ids.sort_unstable();
        assert_eq!(ids, (1..=16).collect::<Vec<_>>());
    }

    #[test]
    fn full_set_exhaustion_never_enters_operation() {
        let counter = AtomicU64::new(i64::MAX as u64);
        let mut calls = 0;
        let result: Result<(), Error> = reserve_then_from::<2, _, _>(&counter, |_| {
            calls += 1;
            Ok(())
        });
        assert!(result.is_err());
        assert_eq!(calls, 0);
        assert_eq!(counter.load(Ordering::Relaxed), i64::MAX as u64);
        let exhausted = AtomicU64::new(i64::MAX as u64 + 1);
        for _operation in ["strict negotiation", "playback open", "capture open"] {
            let result: Result<(), Error> = reserve_then_from::<1, _, _>(&exhausted, |_| {
                calls += 1;
                Ok(())
            });
            assert!(result.is_err());
        }
        for _operation in ["DAC creation", "duplex open", "stream reconfigure"] {
            let one_left = AtomicU64::new(i64::MAX as u64);
            let result: Result<(), Error> = reserve_then_from::<2, _, _>(&one_left, |_| {
                calls += 1;
                Ok(())
            });
            assert!(result.is_err());
            assert_eq!(one_left.load(Ordering::Relaxed), i64::MAX as u64);
        }
        assert_eq!(calls, 0);
    }

    #[test]
    fn reserved_retirement_is_lazy_and_never_reissued_after_release() {
        let counter = AtomicU64::new(i64::MAX as u64 - 1);
        let [dac_id, retirement_id] = reserve_from::<2>(&counter).unwrap();
        let mut table = HashMap::new();
        let mut issued = false;
        assert!(table.is_empty());
        assert!(reserve_from::<1>(&counter).is_err());
        let id =
            issue_reserved_retirement(&mut table, retirement_id.value(), &mut issued, || "pending")
                .unwrap();
        assert_ne!(id, dac_id.value());
        assert_eq!(
            issue_reserved_retirement(&mut table, id, &mut issued, || "replacement").unwrap(),
            id
        );
        assert_eq!(table.remove(&id), Some("pending"));
        assert!(issue_reserved_retirement(&mut table, id, &mut issued, || "resurrected").is_err());
    }
}
