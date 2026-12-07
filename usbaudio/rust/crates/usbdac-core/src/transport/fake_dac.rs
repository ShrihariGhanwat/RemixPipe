//! A DAC's Feature Unit, answered in-process instead of through usbfs, for the
//! control transfers `UsbDevice::feature_unit_control` sends. Test only.

use super::*;
use crate::volume_control::normalize_volume;
use crossbeam_channel::{Receiver, Sender};
use std::collections::HashMap;

pub(crate) const INTERFACE: u8 = 0;
pub(crate) const UNIT: u8 = 5;
const MUTE_SELECTOR: u16 = 0x0100;
const VOLUME_SELECTOR: u16 = 0x0200;

#[derive(Default)]
pub(crate) struct FakeDac {
    /// Raw level per channel; index 0 is the master channel.
    pub volume: [i16; 3],
    /// Raw level of channels 3 to 6 of unit `UNIT` (index 0 is channel 3),
    /// for a stream wider than stereo.
    pub surround: [i16; 4],
    pub muted: bool,
    /// Every volume SET_CUR, in order, as (channel, raw).
    pub volume_writes: Vec<(u16, i16)>,
    pub mute_writes: Vec<bool>,
    pub reads: usize,
    /// Makes every transfer fail, as an unreachable DAC would.
    pub unreachable: bool,
    /// Accepts volume writes (and logs them) without taking them: the level
    /// reads back as it was, as a DAC that ignores SET_CUR does.
    pub ignore_volume_writes: bool,
    /// Fails every SET_CUR (volume and mute) of unit `UNIT`, as a STALL would.
    pub fail_writes: bool,
    /// Unit `UNIT` takes this many more SET_CURs, then fails every one after.
    pub writes_before_failing: Option<usize>,
    /// Fails every volume SET_CUR of this channel of unit `UNIT`, as a STALL
    /// would; the other channels take theirs.
    pub fail_volume_channel: Option<usize>,
    /// Unit `UNIT` takes every SET_CUR and then reports it failed, as a
    /// control transfer that timed out after the DAC acted on it does.
    pub writes_apply_then_fail: bool,
    /// Once unit `UNIT` has taken a SET_CUR, every read of it fails.
    pub reads_fail_after_a_write: bool,
    /// Holds the next volume SET_CUR: reports on the sender that it has
    /// arrived, then waits for the receiver before it takes effect.
    pub hold_next_volume_write: Option<(Sender<()>, Receiver<()>)>,
    /// The volume RANGE of unit `UNIT` (UAC2 GET_RANGE, UAC1 GET_MIN/MAX/RES);
    /// `None` is the range of [`control`].
    pub range: Option<RawRange>,
    /// Other Feature Units on the same interface, by unit ID.
    pub units: HashMap<u8, FakeUnit>,
    /// Every control transfer that reached the fake, answered or not, in order.
    pub requests: Vec<FakeRequest>,
    /// Unit `UNIT` has taken a SET_CUR.
    pub wrote: bool,
    /// Unit `UNIT` applies a volume SET_CUR clipped down to this lattice
    /// (steps from its range minimum), as a DAC whose RES is finer than its
    /// real step does (ALSA mixer.c:1366-1371).
    pub applies_step: Option<i16>,
    /// Added to what unit `UNIT` takes on a volume SET_CUR (after
    /// `applies_step`): the read-back differs from the write by this much.
    pub readback_offset: i16,
    /// The next this many transfers (to any unit) STALL (EPIPE) before they
    /// reach the unit, as a DAC that is not ready yet does.
    pub stall_next: usize,
    /// The next this many transfers (to any unit) time out before they reach
    /// the unit.
    pub time_out_next: usize,
    /// The next this many reads (to any unit) return one byte short.
    pub short_reads_next: usize,
}

/// A Feature Unit other than `UNIT`.
#[derive(Debug, Clone)]
pub(crate) struct FakeUnit {
    /// Raw level per channel; index 0 is the master channel.
    pub volume: [i16; 3],
    pub muted: bool,
    pub range: RawRange,
    /// Every volume SET_CUR, in order, as (channel, raw).
    pub volume_writes: Vec<(u16, i16)>,
    pub ignore_volume_writes: bool,
    /// Fails every SET_CUR (volume and mute), as a STALL would.
    pub fail_writes: bool,
    /// Takes this many more SET_CURs, then fails every one after them.
    pub writes_before_failing: Option<usize>,
    /// STALLs UAC1 GET_RES.
    pub fail_get_res: bool,
    /// The RANGE of one channel, where it is not `range`.
    pub channel_ranges: Vec<(usize, RawRange)>,
}

impl FakeUnit {
    pub(crate) fn at(raw: i16) -> Self {
        Self {
            volume: [raw; 3],
            muted: false,
            range: default_range(),
            volume_writes: Vec::new(),
            ignore_volume_writes: false,
            fail_writes: false,
            writes_before_failing: None,
            fail_get_res: false,
            channel_ranges: Vec::new(),
        }
    }
}

/// One control transfer as the fake saw it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FakeRequest {
    pub request_type: u8,
    pub request: u8,
    pub interface: u8,
    pub unit: u8,
    pub selector: u16,
    pub channel: u8,
}

impl FakeRequest {
    pub(crate) fn is_set(&self) -> bool {
        self.request_type & USB_DIR_IN == 0
    }
}

fn default_range() -> RawRange {
    RawRange {
        min: -80 * 256,
        max: 0,
        resolution: 256,
    }
}

impl FakeDac {
    /// The raw level of `channel` of unit `UNIT`.
    pub(crate) fn level(&self, channel: usize) -> i16 {
        match channel {
            0..=2 => self.volume[channel],
            _ => self.surround[channel - 3],
        }
    }

    fn level_mut(&mut self, channel: usize) -> &mut i16 {
        match channel {
            0..=2 => &mut self.volume[channel],
            _ => &mut self.surround[channel - 3],
        }
    }

    /// Every transfer addressed to `unit`.
    pub(crate) fn requests_to(&self, unit: u8) -> Vec<FakeRequest> {
        self.requests
            .iter()
            .copied()
            .filter(|request| request.unit == unit)
            .collect()
    }
}

pub(crate) type Dac = Arc<StdMutex<FakeDac>>;
static DACS: Lazy<StdMutex<HashMap<RawFd, Dac>>> = Lazy::new(|| StdMutex::new(HashMap::new()));

pub(crate) fn install(fd: RawFd, dac: Dac) {
    DACS.lock().unwrap().insert(fd, dac);
}

pub(crate) fn remove(fd: RawFd) {
    DACS.lock().unwrap().remove(&fd);
}

/// None when no fake DAC answers on `fd`, so the real transfer goes ahead.
pub(super) fn dispatch(
    fd: RawFd,
    request_type: u8,
    request: u8,
    value: u16,
    index: u16,
    data: &mut [u8],
) -> Option<std::io::Result<usize>> {
    let dac = DACS.lock().unwrap().get(&fd).cloned()?;
    Some(answer(&dac, request_type, request, value, index, data))
}

fn answer(
    dac: &Dac,
    request_type: u8,
    request: u8,
    value: u16,
    index: u16,
    data: &mut [u8],
) -> std::io::Result<usize> {
    let (interface, unit) = ((index & 0xff) as u8, (index >> 8) as u8);
    let (selector, channel) = (value & 0xff00, usize::from(value & 0xff));
    let reading = request_type & USB_DIR_IN != 0;
    {
        let mut fake = dac.lock().unwrap();
        fake.requests.push(FakeRequest {
            request_type,
            request,
            interface,
            unit,
            selector,
            channel: channel as u8,
        });
        if fake.unreachable {
            return Err(std::io::Error::other("DAC unreachable"));
        }
        if fake.stall_next > 0 {
            fake.stall_next -= 1;
            return Err(std::io::Error::from_raw_os_error(libc::EPIPE));
        }
        if fake.time_out_next > 0 {
            fake.time_out_next -= 1;
            return Err(std::io::Error::from(std::io::ErrorKind::TimedOut));
        }
        if reading && fake.short_reads_next > 0 && !data.is_empty() {
            fake.short_reads_next -= 1;
            return Ok(data.len() - 1);
        }
        let known = interface == INTERFACE && (unit == UNIT || fake.units.contains_key(&unit));
        if !known || channel > if unit == UNIT { 6 } else { 2 } {
            return Err(std::io::Error::other(format!(
                "unexpected request 0x{request:02x} to {:?}",
                (interface, unit)
            )));
        }
    }
    if unit != UNIT {
        return answer_unit(dac, unit, request, selector, channel, reading, data);
    }
    // UAC2 GET_CUR and SET_CUR are both request 0x01; UAC1 GET_CUR is 0x81.
    match (request, selector, reading) {
        (
            UAC2_REQUEST_GET_RANGE | UAC1_REQUEST_GET_MIN..=UAC1_REQUEST_GET_RES,
            VOLUME_SELECTOR,
            true,
        ) => {
            let range = dac.lock().unwrap().range.unwrap_or_else(default_range);
            return answer_range(range, request, data);
        }
        (UAC2_REQUEST_SET_CUR | UAC1_REQUEST_GET_CUR, _, _) => {}
        _ => return Err(std::io::Error::other("unexpected request")),
    }
    if request == UAC1_REQUEST_GET_CUR && !reading {
        return Err(std::io::Error::other("GET_CUR sent as OUT"));
    }
    if reading && dac.lock().unwrap().reads_fail_after_a_write && dac.lock().unwrap().wrote {
        return Err(std::io::Error::other("GET_CUR failed"));
    }
    if !reading {
        let mut fake = dac.lock().unwrap();
        fake.wrote = true;
        match fake.writes_before_failing.as_mut() {
            Some(0) => return Err(std::io::Error::other("SET_CUR stalled")),
            Some(left) => *left -= 1,
            None => {}
        }
        if fake.fail_writes {
            return Err(std::io::Error::other("SET_CUR stalled"));
        }
        if selector == VOLUME_SELECTOR && fake.fail_volume_channel == Some(channel) {
            return Err(std::io::Error::other("SET_CUR stalled"));
        }
    }
    match (selector, reading) {
        (VOLUME_SELECTOR, true) => {
            let mut dac = dac.lock().unwrap();
            dac.reads += 1;
            data.copy_from_slice(&dac.level(channel).to_le_bytes());
        }
        (VOLUME_SELECTOR, false) => {
            let gate = dac.lock().unwrap().hold_next_volume_write.take();
            if let Some((arrived, release)) = gate {
                arrived.send(()).unwrap();
                release.recv().unwrap();
            }
            let raw = i16::from_le_bytes([data[0], data[1]]);
            let mut dac = dac.lock().unwrap();
            if !dac.ignore_volume_writes {
                let min = i32::from(dac.range.unwrap_or_else(default_range).min);
                let applied = match dac.applies_step {
                    Some(step) => {
                        let step = i32::from(step);
                        min + (i32::from(raw) - min).div_euclid(step) * step
                    }
                    None => i32::from(raw),
                } + i32::from(dac.readback_offset);
                *dac.level_mut(channel) =
                    applied.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
            }
            dac.volume_writes.push((channel as u16, raw));
        }
        (MUTE_SELECTOR, true) => {
            let mut dac = dac.lock().unwrap();
            dac.reads += 1;
            data[0] = u8::from(dac.muted);
        }
        (MUTE_SELECTOR, false) => {
            let mut dac = dac.lock().unwrap();
            dac.muted = data[0] != 0;
            let muted = dac.muted;
            dac.mute_writes.push(muted);
        }
        _ => return Err(std::io::Error::other("unknown control selector")),
    }
    if !reading && dac.lock().unwrap().writes_apply_then_fail {
        return Err(std::io::Error::from(std::io::ErrorKind::TimedOut));
    }
    Ok(data.len())
}

/// UAC2 GET_RANGE (the two-byte count first, then the whole block) or one of
/// UAC1 GET_MIN, GET_MAX and GET_RES.
fn answer_range(range: RawRange, request: u8, data: &mut [u8]) -> std::io::Result<usize> {
    let mut block = vec![1u8, 0];
    for value in [range.min, range.max, range.resolution] {
        block.extend_from_slice(&value.to_le_bytes());
    }
    let bytes: &[u8] = match request {
        UAC2_REQUEST_GET_RANGE => &block,
        UAC1_REQUEST_GET_MIN => &block[2..4],
        UAC1_REQUEST_GET_MAX => &block[4..6],
        _ => &block[6..8],
    };
    let length = data.len().min(bytes.len());
    data[..length].copy_from_slice(&bytes[..length]);
    Ok(length)
}

fn answer_unit(
    dac: &Dac,
    unit: u8,
    request: u8,
    selector: u16,
    channel: usize,
    reading: bool,
    data: &mut [u8],
) -> std::io::Result<usize> {
    let mut dac = dac.lock().unwrap();
    let state = dac.units.get_mut(&unit).expect("checked above");
    if !reading {
        match state.writes_before_failing.as_mut() {
            Some(0) => return Err(std::io::Error::other("SET_CUR stalled")),
            Some(left) => *left -= 1,
            None => {}
        }
    }
    if !reading && state.fail_writes {
        return Err(std::io::Error::other("SET_CUR stalled"));
    }
    match (request, selector, reading) {
        (
            UAC2_REQUEST_GET_RANGE | UAC1_REQUEST_GET_MIN..=UAC1_REQUEST_GET_RES,
            VOLUME_SELECTOR,
            true,
        ) => {
            if request == UAC1_REQUEST_GET_RES && state.fail_get_res {
                return Err(std::io::Error::other("GET_RES stalled"));
            }
            let range = state
                .channel_ranges
                .iter()
                .find(|(at, _)| *at == channel)
                .map_or(state.range, |(_, range)| *range);
            return answer_range(range, request, data);
        }
        (UAC2_REQUEST_GET_CUR | UAC1_REQUEST_GET_CUR, VOLUME_SELECTOR, true) => {
            data.copy_from_slice(&state.volume[channel].to_le_bytes());
        }
        (UAC2_REQUEST_SET_CUR, VOLUME_SELECTOR, false) => {
            let raw = i16::from_le_bytes([data[0], data[1]]);
            if !state.ignore_volume_writes {
                state.volume[channel] = raw;
            }
            state.volume_writes.push((channel as u16, raw));
        }
        (UAC2_REQUEST_GET_CUR | UAC1_REQUEST_GET_CUR, MUTE_SELECTOR, true) => {
            data[0] = u8::from(state.muted);
        }
        (UAC2_REQUEST_SET_CUR, MUTE_SELECTOR, false) => state.muted = data[0] != 0,
        _ => return Err(std::io::Error::other("unexpected request")),
    }
    Ok(data.len())
}

pub(crate) const FD: RawFd = -9_001;
pub(crate) const START_RAW: i16 = -64 * 256;
pub(crate) const ORIGINAL_RAW: i16 = -20 * 256;

pub(super) fn control() -> HardwareVolumeControl {
    HardwareVolumeControl {
        interface_number: INTERFACE,
        feature_unit_id: UNIT,
        protocol: AudioControlProtocol::Uac2,
        volume_channels: vec![1, 2],
        ranges: vec![default_range()],
        mute_channel: Some(0),
        min_volume_raw: -80 * 256,
        max_volume_raw: 0,
        resolution_raw: 256,
        curve_override: None,
        device_ranges: None,
    }
}

pub(crate) fn device() -> UsbDevice {
    UsbDevice {
        fd: DeviceKey::Usbfs(FD),
        #[cfg(target_os = "macos")]
        darwin: None,
        _fd_owner: Some(Arc::new(OwnedUsbFd(FD))),
        claimed_interfaces: Arc::from(vec![INTERFACE]),
        vendor_id: 0x1234,
        product_id: 0x5678,
        product_name: "test DAC".to_string(),
        device_name: Some("/dev/bus/usb/001/002".to_string()),
    }
}

pub(super) fn state(stream_active: bool, control: Option<HardwareVolumeControl>) -> SessionState {
    let mut state = test_state(None);
    state.device = device();
    state.stream_active = stream_active;
    state.hardware_volume_state = control.as_ref().map(|control| crate::volume::VolumeState {
        db: crate::volume::raw_to_db(START_RAW),
        fraction: normalize_volume(START_RAW, &control.ranges),
        muted: Some(false),
    });
    state.hardware_volume_control = control.map(Into::into);
    state.hardware_volume_generation = HARDWARE_VOLUME_GENERATION.fetch_add(1, Ordering::Relaxed);
    state
}

/// One registered fake DAC for one test. Serialised: the registration, the
/// original-level record and the fake transport are process-wide.
pub(crate) struct Registered {
    _serial: std::sync::MutexGuard<'static, ()>,
    pub dac: Dac,
}

impl Registered {
    pub(crate) fn new(stream_active: bool, with_control: bool) -> Self {
        let serial = PAYLOAD_LATCH_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        reset_globals();
        let dac = Arc::new(StdMutex::new(FakeDac {
            volume: [START_RAW; 3],
            ..FakeDac::default()
        }));
        install(FD, dac.clone());
        *SESSION_STATE.lock() = Some(state(stream_active, with_control.then(control)));
        Self {
            _serial: serial,
            dac,
        }
    }

    /// Installs the settings a session opened with `config` would have.
    pub(crate) fn configure(&self, config: crate::config::DacConfig) {
        crate::settings::install(crate::settings::Settings::for_device(
            config,
            &crate::capabilities::DeviceInfo::new(0x1234, 0x5678, "test DAC"),
        ));
    }

    /// Caches a capability model of these playback alternates, from a complete
    /// descriptor snapshot, as the open's scan does (`session.rs`
    /// `set_capability_model`).
    pub(crate) fn cache_capability_model(
        &self,
        alt_settings: Vec<crate::capabilities::AltSetting>,
    ) {
        let mut supported_sample_rates: Vec<u32> = alt_settings
            .iter()
            .flat_map(|alt| alt.sample_rates.iter().copied())
            .collect();
        supported_sample_rates.sort_unstable();
        supported_sample_rates.dedup();
        SESSION_STATE.lock().as_mut().unwrap().capability_model = Some(CapabilityModel {
            exclusion_snapshot_complete: true,
            supported_sample_rates,
            alt_settings,
            ..CapabilityModel::default()
        });
    }

    /// Sets the stereo channels' levels (raw) and forgets the writes so far.
    pub(crate) fn set_levels(&self, left: i16, right: i16) {
        let mut dac = self.dac.lock().unwrap();
        dac.volume = [left, left, right];
        dac.volume_writes.clear();
    }

    pub(crate) fn generation(&self) -> u64 {
        SESSION_STATE
            .lock()
            .as_ref()
            .unwrap()
            .hardware_volume_generation
    }

    /// What the stream stopping does while the idle lock holds the DAC. The
    /// lock itself needs a live libusb handle, so its presence is stated.
    pub(crate) fn stop_stream_holding_the_dac(&self) {
        SESSION_STATE
            .lock()
            .as_mut()
            .unwrap()
            .set_stream_active(false, true);
    }

    /// Whether the level the DAC had before the library first changed it is on
    /// record for the fake device.
    pub(crate) fn original_recorded(&self) -> bool {
        ORIGINAL_HARDWARE_VOLUME
            .lock()
            .is_recorded(&original_volume_device_key(&device()))
    }

    /// Records what the fake DAC reads now as the level it had before the
    /// library touched it, as the discovery of the first stream does.
    pub(crate) fn record_original(&self) {
        let _hold = HARDWARE_VOLUME_MUTEX.lock();
        note_original_hardware_volume(&device(), &control());
    }

    /// The raw level of the stereo channels.
    pub(crate) fn raw(&self) -> Vec<i16> {
        self.dac.lock().unwrap().volume[1..].to_vec()
    }
}

impl Drop for Registered {
    fn drop(&mut self) {
        remove(FD);
        reset_globals();
    }
}

fn reset_globals() {
    crate::settings::reset();
    *SESSION_STATE.lock() = None;
    ORIGINAL_HARDWARE_VOLUME.lock().forget();
    ORIGINAL_VOLUME_ACTION.store(ORIGINAL_VOLUME_KEEP, Ordering::SeqCst);
}
