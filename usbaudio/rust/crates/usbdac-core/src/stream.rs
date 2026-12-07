//! The output stream.
//!
//! The model is *push*: the library owns the ring and the USB output thread,
//! the host writes audio into the ring from its own thread. There is no render
//! thread and no callback into the host on the audio path.

use crate::dac::DacShared;
use crate::error::{Error, Result};
use crate::events::StreamState;
use crate::format::StreamFormat;
use crate::transport::session::{bit_perfect_now, current_bit_perfect_blocker, stream_verdicts};
use crate::transport::shared::StreamShared;
use crate::transport::StreamHandle;
use parking_lot::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// What stands in the way of [`DacStream::is_bit_perfect`], most significant
/// first. `None` from [`DacStream::bit_perfect_blocker`] means nothing does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum BitPerfectBlocker {
    /// The stream is closed or not running.
    NoStream,
    /// At least one frame queued to the DAC was never taken (latched for the
    /// life of the stream).
    LostFrames,
    /// The DAC runs another rate or format than the one requested
    /// (`RatePolicy::NearestSupported`), or a PCM alternate with fewer
    /// significant bits than the request, which drops the low bits.
    FormatChanged,
    /// The DAC did not confirm its sampling frequency.
    ClockUnverified,
    /// Software gain other than 1.0 is applied.
    SoftwareGain,
    /// An asynchronous endpoint without a feedback endpoint, streamed at the
    /// nominal rate because `DacConfig::allow_unsynchronized_async` is on.
    UnsynchronizedAsync,
    /// Explicit feedback has not locked yet, or stopped delivering valid rate
    /// reports. The stream keeps playing at the last valid rate (nominal
    /// before the first report) and locks again when reports return.
    FeedbackUnlocked,
    /// The wire payload audit has not seen real audio (yet), or lost it.
    PayloadUnverified,
}

impl BitPerfectBlocker {
    /// Stable identifier: `no_stream`, `lost_frames`, `format_changed`,
    /// `clock_unverified`, `software_gain`, `unsynchronized_async`,
    /// `feedback_unlocked`, `payload_unverified`.
    pub fn code(self) -> &'static str {
        match self {
            Self::NoStream => "no_stream",
            Self::LostFrames => "lost_frames",
            Self::FormatChanged => "format_changed",
            Self::ClockUnverified => "clock_unverified",
            Self::SoftwareGain => "software_gain",
            Self::UnsynchronizedAsync => "unsynchronized_async",
            Self::FeedbackUnlocked => "feedback_unlocked",
            Self::PayloadUnverified => "payload_unverified",
        }
    }

    pub(crate) fn description(self) -> &'static str {
        match self {
            Self::NoStream => "stream inactive",
            Self::LostFrames => "audio lost on the USB transport",
            Self::FormatChanged => "requested/effective format mismatch",
            Self::ClockUnverified => "clock verification reset",
            Self::SoftwareGain => "software gain active",
            Self::UnsynchronizedAsync => {
                "asynchronous endpoint without feedback, host-paced at the nominal rate"
            }
            Self::FeedbackUnlocked => {
                "feedback pacing not locked: no recent valid rate report from the DAC"
            }
            Self::PayloadUnverified => "wire payload audit failed",
        }
    }
}

/// Counters of a stream. Frames are in the unit
/// [`StreamFormat::counter_rate_hz`] gives the rate of.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct StreamStats {
    pub state: StreamState,
    pub bit_perfect: bool,
    /// Why `bit_perfect` is false, if it is.
    pub bit_perfect_blocker: Option<BitPerfectBlocker>,
    pub software_gain: f32,
    /// Runs of padding because the ring ran dry (counted per transfer).
    pub underruns: u64,
    /// Frames not confirmed delivered. Failed packets are charged in full, so
    /// this may exceed actual loss when a failed request reports partial bytes.
    pub lost_frames: u64,
    pub short_packets: u64,
    pub zero_packets: u64,
    /// Isochronous transfers libusb reported as timed out.
    pub urb_timeouts: u64,
    pub completed_transfers: u64,
    /// Frames the host has written.
    pub frames_written: u64,
    /// Frames the DAC has taken, music and padding alike.
    pub frames_completed: u64,
    /// Music frames completed on the bus since the start or the last flush.
    pub played_frames: u64,
    /// Music frames between the host and the DAC: ring plus bus.
    pub latency_frames: u64,
    pub latency_ms: f64,
    /// Frames in the ring.
    pub queued_frames: u64,
    pub buffer_ms: u32,
    /// The deep ring depth (`DacConfig::buffer_target_ms`).
    pub buffer_target_ms: u32,
    /// The depth `writable_bytes()` asks for now: `buffer_target_ms`, or the
    /// shallower processing depth while software gain or host processing is on.
    pub active_target_ms: u32,
    pub buffer_capacity_ms: u32,
    /// Transfers currently submitted to the bus.
    pub transfer_queue_depth: u32,
    pub last_turnaround_us: u64,
    pub max_turnaround_us: u64,
    pub last_submit_gap_us: u64,
    pub max_submit_gap_us: u64,
    /// Checkpoint gaps excluding event-pump and synchronous flush-cancellation time.
    pub worker_gap_over_10ms: u64,
    pub worker_gap_over_50ms: u64,
    pub max_worker_gap_us: u64,
    /// Callback publication to worker retirement, not kernel completion latency.
    pub max_callback_retirement_us: u64,
    /// Retired playback callbacks older than 10 ms.
    pub callback_retirement_over_10ms: u64,
    /// Such callbacks whose transfer also reports lost audio frames.
    pub callback_retirement_loss_over_10ms: u64,
    /// Longest checkpoint-to-checkpoint interval, including the event pump.
    pub max_worker_loop_gap_us: u64,
    /// Longest time inside the event pump, including callbacks and scheduling.
    pub max_event_pump_elapsed_us: u64,
    /// Largest event-pump elapsed time beyond its requested timeout.
    pub max_event_pump_timeout_overrun_us: u64,
    pub adaptive_queue_changes: u64,
    pub adaptive_queue_slots: u64,
    pub adaptive_queue_us: u64,

    /// Rate the DAC has actually consumed frames at since the start.
    pub effective_rate_hz: f64,
    /// Live feedback is locked. Equivalent to `feedback_locked` in 0.1.1.
    pub feedback_active: bool,
    pub feedback_reports: u64,
    pub feedback_timeouts: u64,
    pub feedback_errors: u64,
    pub feedback_rejected: u64,
    /// Time since the last valid feedback report.
    pub feedback_age_ms: Option<u64>,
    /// The sample rate the last feedback report implies.
    pub feedback_rate_hz: Option<f64>,
    pub feedback_stale: bool,
    /// The selected explicit or implicit source has established usable timing.
    pub feedback_locked: bool,
    /// Empty explicit polls or empty implicit IN patterns.
    pub feedback_empty: u64,
    pub implicit_fifo_depth: u32,
    pub implicit_fifo_high_water: u32,
    pub implicit_waits: u64,
    pub implicit_empty_bus: u64,
    pub implicit_overruns: u64,
    pub implicit_in_transfers: u64,
    pub implicit_out_of_order: u64,
    pub implicit_invalid_packets: u64,
    pub implicit_measured_frames: u64,
    pub implicit_scheduled_frames: u64,

    /// The transfers have been lossless for long enough (about 256 ms) with no
    /// underrun and no lost audio. A stream that lost audio is never stable
    /// again.
    pub stable: bool,
    /// The DAC confirmed the sampling frequency (or the device quirk trusts
    /// its `SET_CUR`). False before the clock is verified and after it is lost.
    pub clock_verified: bool,
    /// The wire payload audit passes (see `is_bit_perfect`).
    pub payload_verified: bool,
    /// How long, in milliseconds, the wire payload has been failing the audit,
    /// while it does.
    pub payload_constant_for_ms: Option<u64>,
}

pub(crate) struct StreamInner {
    dac: Arc<DacShared>,
    handle: Mutex<Option<StreamHandle>>,
    pub(crate) shared: Arc<StreamShared>,
    format: StreamFormat,
    usb_handle_identity: usize,
    closed: AtomicBool,
    retirement_guard: Mutex<()>,
    layout_token: Option<Arc<()>>,
}

impl StreamInner {
    pub(crate) fn new(
        dac: Arc<DacShared>,
        handle: StreamHandle,
        format: StreamFormat,
        layout_token: Option<Arc<()>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            dac,
            shared: Arc::clone(&handle.shared),
            usb_handle_identity: handle.usb_handle_identity,
            handle: Mutex::new(Some(handle)),
            format,
            closed: AtomicBool::new(false),
            retirement_guard: Mutex::new(()),
            layout_token,
        })
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    pub(crate) fn is_layout_stream(&self) -> bool {
        self.layout_token.is_some()
    }

    /// Publishes the initial state once the listener is in place.
    pub(crate) fn start_events(&self) {
        let _scope = self.dac.context.enter();
        self.shared.refresh_state();
    }

    pub(crate) fn close(&self) -> Result<()> {
        let _guard = self.retirement_guard.lock();
        self.close_locked()
    }

    fn close_locked(&self) -> Result<()> {
        let _scope = self.dac.context.enter();
        if self.closed.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        if let Some(token) = &self.layout_token {
            self.dac.context.pcm_layout.lock().invalidate_token(token);
        }
        let mut result = match self.handle.lock().take() {
            Some(mut handle) => handle.stop().map_err(Error::Transfer),
            None => Ok(()),
        };
        if self.layout_token.is_some()
            && result.is_ok()
            && crate::transport::api::retained_usb_handle_identity()
                != Some(self.usb_handle_identity)
        {
            result = Err(Error::ReconfigureUnusable(
                "constrained PCM stream owner retirement is unresolved".into(),
            ));
        }
        self.shared.mark_closed();
        // The Closed event is queued with the listener it belongs to; the slot
        // can be cleared now.
        self.dac.events.set_stream_listener(None);
        let mut slot = self.dac.stream.lock();
        if slot
            .as_ref()
            .and_then(std::sync::Weak::upgrade)
            .is_some_and(|current| std::ptr::eq(Arc::as_ptr(&current), self))
        {
            *slot = None;
        }
        result
    }
}

/// An open output stream. Dropping it closes it.
///
/// All methods take `&self`, so a stream can be shared between the host's
/// writer thread and its control thread behind an `Arc`.
///
/// # Sample layout
///
/// [`write`](Self::write) takes **wire-layout bytes**: the bytes exactly as
/// they go into the USB packets, in whole *wire frames*
/// (`format.bytes_per_frame()` = `subslot_bytes * channels` bytes, channels
/// interleaved in the DAC's channel order). Samples are little-endian. The
/// few alternates that ALSA knows to carry big-endian PCM (M-Audio Audiophile
/// USB, Fast Track Pro and Quattro) are still written little-endian: the
/// library swaps the bytes of each 2- or 3-byte subslot on the wire, so the
/// sample values the DAC receives are the ones written.
///
/// * **PCM** — each sample is `subslot_bytes` bytes, a signed two's-complement
///   integer, *left-justified*: the sign bit is the top bit of the subslot and
///   unused low bits are zero. 16-bit audio in a 2-byte subslot is a plain
///   `i16`; 24-bit audio in a 3-byte subslot is a packed `i24`; 24-bit audio
///   in a 4-byte subslot is the `i24` shifted left by 8 (low byte zero);
///   32-bit audio is an `i32`. With the layout the DAC advertises, the bytes
///   written are the bytes on the wire (byte-swapped per subslot on the
///   big-endian M-Audio alternates above).
/// * **Unsigned 8-bit PCM** — one unsigned byte per sample, silence 0x80. Bytes are retained exactly.
/// * **IEEE float32 PCM** — one little-endian binary32 bit pattern per sample. NaN payloads,
///   signed zero, infinity and subnormals are retained without a numeric conversion. Silence is +0.
///   For these two explicit encodings, use `write`; `write_i32` and nonunity software gain refuse.
/// * **DoP** — each sample is the DoP word in the same subslot layout, the 16
///   DSD bits in the top two bytes below the marker: for a 3-byte subslot
///   `[dsd_low, dsd_high, marker]`, for a 4-byte subslot `[0, dsd_low,
///   dsd_high, marker]`. `dsd_high` holds the older 8 DSD bits (MSB first). The
///   marker byte is **ignored and overwritten**: the library owns the
///   `0x05`/`0xFA` alternation so the phase survives pause, flush and underrun.
///   DoP uses PCM framing even on UAC3; carrier capability does not prove
///   that the device decodes the markers.
/// * **Native DSD** — raw DSD bytes, MSB first (the oldest bit in bit 7),
///   interleaved one byte per channel: `[ch0, ch1, ch0, ch1, ...]` in
///   stream order. A wire frame is `subslot_bytes * channels` such bytes (one
///   wire word per channel); the library groups consecutive bytes of a channel
///   into the wire word. Standard UAC3 DSD uses 8-byte words at `bit_rate / 64`,
///   D63 oldest, emitted little-endian (LE64): each channel's eight chronological
///   input bytes are reversed on the wire. Legacy 1-, 2- and 4-byte formats
///   retain byte-order and bit-reversal quirks/config; those overrides do not
///   change the standard UAC3 layout.
///
/// [`write_i32`](Self::write_i32) takes the ring's own sample unit instead:
/// PCM as full-scale 32-bit left-justified `i32` (the encoder keeps the top
/// `valid_bits` bits), DoP as `i32` words with the DSD bits in bits 23..8 (bits
/// 31..24 are overwritten with the marker), native DSD as one DSD byte per
/// `i32` in bits 7..0.
pub struct DacStream {
    inner: Arc<StreamInner>,
}

impl std::fmt::Debug for DacStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DacStream")
            .field("format", &self.inner.format)
            .finish_non_exhaustive()
    }
}

impl DacStream {
    pub(crate) fn from_inner(inner: Arc<StreamInner>) -> Self {
        Self { inner }
    }

    fn shared(&self) -> &StreamShared {
        &self.inner.shared
    }

    fn ensure_open(&self) -> Result<()> {
        if self.inner.is_closed() {
            return Err(Error::InvalidState("the stream is closed".to_string()));
        }
        Ok(())
    }

    pub(crate) fn reconfigure_identity(&self, owner: &Arc<DacShared>) -> Result<usize> {
        self.ensure_open()?;
        if !Arc::ptr_eq(owner, &self.inner.dac) {
            return Err(Error::InvalidArgument(
                "stream belongs to another DAC session".into(),
            ));
        }
        if self
            .inner
            .handle
            .lock()
            .as_ref()
            .is_some_and(|handle| handle.capture.is_some())
        {
            return Err(Error::Unsupported { reason: "reconfigure the duplex pair explicitly; playback-only reconfiguration is refused".into(), offered: vec![] });
        }
        Ok(self.inner.usb_handle_identity)
    }

    pub(crate) fn is_current(&self, owner: &Arc<DacShared>) -> bool {
        owner
            .stream
            .lock()
            .as_ref()
            .and_then(std::sync::Weak::upgrade)
            .is_some_and(|stream| Arc::ptr_eq(&stream, &self.inner))
    }

    pub(crate) fn lock_retirement(&self) -> parking_lot::MutexGuard<'_, ()> {
        self.inner.retirement_guard.lock()
    }

    pub(crate) fn retire_for_reconfigure_locked(&self) -> Result<()> {
        self.inner.close_locked()
    }

    pub(crate) fn retire_for_reconfigure(&self) -> Result<()> {
        self.inner.close()
    }

    /// The wire format this stream runs.
    pub fn format(&self) -> &StreamFormat {
        &self.inner.format
    }

    /// Appends wire-layout bytes (see the type-level documentation). Never
    /// blocks. Returns the number of bytes taken: a whole number of wire frames,
    /// as many as fit in the ring; a partial or zero count means the ring is
    /// full, so retry with the remainder later. Input shorter than one wire
    /// frame is not taken.
    ///
    /// [`Error::InvalidState`] after [`drain`](Self::drain) (until
    /// [`flush`](Self::flush)), or once the stream has closed or failed.
    pub fn write(&self, data: &[u8]) -> Result<usize> {
        let _scope = self.inner.dac.enter()?;
        self.ensure_open()?;
        self.shared().write_bytes(data)
    }

    /// Like [`write`](Self::write) for the ring's native `i32` samples. Counts
    /// and returns samples (a whole number of wire frames: multiples of
    /// `channels`, or of `subslot_bytes * channels` for native DSD).
    pub fn write_i32(&self, samples: &[i32]) -> Result<usize> {
        let _scope = self.inner.dac.enter()?;
        self.ensure_open()?;
        self.shared().write_samples(samples)
    }

    /// How many bytes the host should write now to bring the ring to its
    /// target depth ([`DacConfig::buffer_target_ms`], or the shallower
    /// `processing_buffer_target_ms` while software gain is on). A whole number
    /// of wire frames. `write` still accepts more, up to the ring's capacity.
    ///
    /// [`DacConfig::buffer_target_ms`]: crate::DacConfig::buffer_target_ms
    pub fn writable_bytes(&self) -> usize {
        if self.inner.is_closed() {
            return 0;
        }
        self.shared().writable_bytes()
    }

    /// Resumes after [`pause`](Self::pause). A new stream plays by itself once
    /// the ring holds the start threshold; this is only needed after a pause.
    pub fn play(&self) -> Result<()> {
        let _retirement = self.inner.retirement_guard.lock();
        let _scope = self.inner.dac.enter()?;
        self.ensure_open()?;
        self.shared().set_paused(false);
        Ok(())
    }

    /// Holds the stream: wire-correct silence goes out (zero for PCM, the
    /// idle pattern for DSD, DoP markers keep alternating) so the DAC stays
    /// locked, and the ring is not consumed. Audio already submitted to the bus
    /// (about [`DacConfig::bus_queue_ms`](crate::DacConfig::bus_queue_ms), 16 ms
    /// by default, at every service interval) still plays out first; the ring
    /// resumes exactly where it was.
    pub fn pause(&self) -> Result<()> {
        let _retirement = self.inner.retirement_guard.lock();
        let _scope = self.inner.dac.enter()?;
        self.ensure_open()?;
        self.shared().set_paused(true);
        Ok(())
    }

    /// Drops everything queued in the ring and resets
    /// [`played_frames`](Self::played_frames) to 0. The stream holds wire
    /// silence until the ring holds the start threshold again. Also clears
    /// [`drain`](Self::drain), so the stream can be reused.
    ///
    /// Returns at once. With
    /// [`DacConfig::cancel_in_flight_on_flush`](crate::DacConfig::cancel_in_flight_on_flush)
    /// (the default) the output thread then cancels the transfers already on
    /// the bus, within about one transfer (2 ms), waits for every one to be
    /// handed back and refills the slots with silence; those transfers are not
    /// lost audio, not underruns and not counted as played. Off, or when only
    /// silence is queued (a flush while paused), the queue plays out
    /// ([`DacConfig::bus_queue_ms`](crate::DacConfig::bus_queue_ms), 16 ms by
    /// default) and is not counted as played.
    pub fn flush(&self) -> Result<()> {
        let _retirement = self.inner.retirement_guard.lock();
        let _scope = self.inner.dac.enter()?;
        self.ensure_open()?;
        self.shared().flush();
        Ok(())
    }

    /// Declares that no more audio will be written: the ring plays out, even a
    /// tail shorter than the start threshold, and the stream then reports
    /// [`is_drained`](Self::is_drained) and the `Drained` state. The padded
    /// tail is not an underrun. Further writes fail until
    /// [`flush`](Self::flush).
    pub fn drain(&self) -> Result<()> {
        let _retirement = self.inner.retirement_guard.lock();
        let _scope = self.inner.dac.enter()?;
        self.ensure_open()?;
        self.shared().drain();
        Ok(())
    }

    /// `drain()` was called and everything written has been played.
    pub fn is_drained(&self) -> bool {
        self.shared().is_drained()
    }

    /// Closes the stream and waits for the output thread. The DAC stays open.
    pub fn close(self) -> Result<()> {
        self.inner.close()
    }

    pub fn state(&self) -> StreamState {
        self.shared().current_state()
    }

    /// Music frames the DAC has completed on the bus since the stream started
    /// or the last [`flush`](Self::flush). Padding, held silence and lost
    /// frames are not counted. The unit is `format().counter_rate_hz()`.
    pub fn played_frames(&self) -> u64 {
        self.shared().stats.played_frames()
    }

    /// Music frames between the host and the DAC: in the ring plus on the bus.
    /// What the audible position lags the written position by.
    pub fn latency_frames(&self) -> u64 {
        self.shared().stats.output_latency_frames()
    }

    /// Frames waiting in the ring, in the unit of
    /// [`StreamFormat::counter_rate_hz`]. Cheaper than [`stats`](Self::stats)
    /// (`StreamStats::queued_frames`), for a host that wants to know how full the
    /// ring is on every cycle of its writer loop.
    pub fn queued_frames(&self) -> u64 {
        if self.inner.is_closed() {
            return 0;
        }
        self.shared().stats.queued_frames()
    }

    /// Bit-perfect means: no software gain, a verified clock at the requested
    /// rate, no frame lost on the bus, and the wire payload is real audio.
    /// False as soon as any of that stops being true, and for good after a lost
    /// frame.
    pub fn is_bit_perfect(&self) -> bool {
        let _scope = self.inner.dac.context.enter();
        !self.inner.is_closed() && self.shared().note_bit_perfect()
    }

    /// Why [`is_bit_perfect`](Self::is_bit_perfect) is false: `None` when it is
    /// true, otherwise the first condition that fails.
    pub fn bit_perfect_blocker(&self) -> Option<BitPerfectBlocker> {
        let _scope = self.inner.dac.context.enter();
        if self.inner.is_closed() {
            return Some(BitPerfectBlocker::NoStream);
        }
        current_bit_perfect_blocker()
    }

    /// Scales PCM samples by `gain` (0.0 to 16.0) as each transfer is prepared,
    /// so it takes effect within the bus latency rather than the ring depth.
    /// Rounds to nearest and saturates; no dither. Any value other than 1.0
    /// ends bit-perfect output. Refused for DoP and native DSD (it would corrupt
    /// the bitstream).
    pub fn set_software_gain(&self, gain: f32) -> Result<()> {
        let _scope = self.inner.dac.enter()?;
        self.ensure_open()?;
        self.shared().set_software_gain(gain)
    }

    pub fn software_gain(&self) -> f32 {
        self.shared().stats.software_gain()
    }

    /// Tells the stream that the host processes the audio (EQ, DSP, crossfade,
    /// pitch) before it writes it. A change the host makes is then heard after
    /// the ring's fill, so [`writable_bytes`](Self::writable_bytes) asks for the
    /// shallow `processing_buffer_target_ms` instead of the deep target, as it
    /// does for software gain. Nothing is flushed when the depth changes (see
    /// `writable_bytes`).
    ///
    /// It is only a hint about buffering. It does not change a sample, and the
    /// library cannot see what the host did to the audio, so it does not touch
    /// [`is_bit_perfect`](Self::is_bit_perfect): a host that processes audio is
    /// responsible for not claiming bit-perfect output. It has no effect for DoP
    /// and native DSD, which are never processed.
    pub fn set_host_processing(&self, processing: bool) {
        self.shared()
            .stats
            .host_processing
            .store(processing, std::sync::atomic::Ordering::Relaxed);
    }

    /// Whether [`set_host_processing`](Self::set_host_processing) is on.
    pub fn host_processing(&self) -> bool {
        self.shared()
            .stats
            .host_processing
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// A bounded snapshot of the explicit USB feedback path for this stream.
    ///
    /// Available after the worker has selected the endpoint, including after
    /// a feedback failure. Other pacing modes return `None`.
    pub fn explicit_feedback_diagnostics(&self) -> Option<crate::ExplicitFeedbackDiagnostics> {
        *self.shared().stats.explicit_feedback_diagnostics.lock()
    }

    pub fn stats(&self) -> StreamStats {
        let _scope = self.inner.dac.context.enter();
        use std::sync::atomic::Ordering::Relaxed;
        let shared = self.shared();
        let stats = &shared.stats;
        let feedback_last = stats.feedback_last_report_ms.load(Relaxed);
        let elapsed_ms = stats
            .started_at
            .elapsed()
            .as_millis()
            .min(u128::from(u64::MAX)) as u64;
        let verdicts = if self.inner.is_closed() {
            Default::default()
        } else {
            stream_verdicts()
        };
        StreamStats {
            state: shared.current_state(),
            bit_perfect: !self.inner.is_closed() && bit_perfect_now(),
            bit_perfect_blocker: self.bit_perfect_blocker(),
            software_gain: stats.software_gain(),
            underruns: stats.underrun_count.load(Relaxed),
            lost_frames: stats.lost_frames.load(Relaxed),
            short_packets: stats.short_packets.load(Relaxed),
            zero_packets: stats.zero_packets.load(Relaxed),
            urb_timeouts: stats.data_urb_timeouts.load(Relaxed),
            completed_transfers: stats.completed_transfers.load(Relaxed),
            frames_written: stats.producer_frames.load(Relaxed),
            frames_completed: stats.consumer_frames.load(Relaxed),
            played_frames: stats.played_frames(),
            latency_frames: stats.output_latency_frames(),
            latency_ms: stats.output_latency_ms(),
            queued_frames: stats.queued_frames(),
            buffer_ms: stats.buffer_fill_ms(),
            buffer_target_ms: stats.buffer_target_ms(),
            active_target_ms: stats.active_target_ms(),
            buffer_capacity_ms: stats.buffer_capacity_ms(),
            transfer_queue_depth: stats.transfer_queue_depth.load(Relaxed) as u32,
            last_turnaround_us: stats.last_transfer_turnaround_us.load(Relaxed),
            max_turnaround_us: stats.max_transfer_turnaround_us.load(Relaxed),
            last_submit_gap_us: stats.last_submit_gap_us.load(Relaxed),
            max_submit_gap_us: stats.max_submit_gap_us.load(Relaxed),
            worker_gap_over_10ms: stats.worker_gap_over_10ms.load(Relaxed),
            worker_gap_over_50ms: stats.worker_gap_over_50ms.load(Relaxed),
            max_worker_gap_us: stats.max_worker_gap_us.load(Relaxed),
            max_callback_retirement_us: stats.max_callback_retirement_us.load(Relaxed),
            callback_retirement_over_10ms: stats.callback_retirement_over_10ms.load(Relaxed),
            callback_retirement_loss_over_10ms: stats
                .callback_retirement_loss_over_10ms
                .load(Relaxed),
            max_worker_loop_gap_us: stats.max_worker_loop_gap_us.load(Relaxed),
            max_event_pump_elapsed_us: stats.max_event_pump_elapsed_us.load(Relaxed),
            max_event_pump_timeout_overrun_us: stats
                .max_event_pump_timeout_overrun_us
                .load(Relaxed),
            adaptive_queue_changes: stats.adaptive_queue_changes.load(Relaxed),
            adaptive_queue_slots: stats.adaptive_queue_slots.load(Relaxed),
            adaptive_queue_us: stats.adaptive_queue_us.load(Relaxed),

            effective_rate_hz: stats.effective_consumer_rate_milli_hz.load(Relaxed) as f64
                / 1_000.0,
            feedback_active: stats.feedback_locked.load(Relaxed),
            feedback_reports: stats.feedback_reports.load(Relaxed),
            feedback_timeouts: stats.feedback_timeouts.load(Relaxed),
            feedback_errors: stats.feedback_errors.load(Relaxed),
            feedback_rejected: stats.feedback_rejected.load(Relaxed),
            feedback_age_ms: (feedback_last != u64::MAX)
                .then(|| elapsed_ms.saturating_sub(feedback_last)),
            feedback_rate_hz: (stats.feedback_reports.load(Relaxed) > 0)
                .then(|| stats.feedback_rate_milli_hz.load(Relaxed) as f64 / 1_000.0),
            feedback_stale: stats.feedback_stale.load(Relaxed),
            feedback_locked: stats.feedback_locked.load(Relaxed),
            feedback_empty: stats.feedback_empty.load(Relaxed),
            implicit_fifo_depth: stats.implicit_fifo_depth.load(Relaxed) as u32,
            implicit_fifo_high_water: stats.implicit_fifo_high_water.load(Relaxed) as u32,
            implicit_waits: stats.implicit_waits.load(Relaxed),
            implicit_empty_bus: stats.implicit_empty_bus.load(Relaxed),
            implicit_overruns: stats.implicit_overruns.load(Relaxed),
            implicit_in_transfers: stats.implicit_in_transfers.load(Relaxed),
            implicit_out_of_order: stats.implicit_out_of_order.load(Relaxed),
            implicit_invalid_packets: stats.implicit_invalid_packets.load(Relaxed),
            implicit_measured_frames: stats.implicit_measured_frames.load(Relaxed),
            implicit_scheduled_frames: stats.implicit_scheduled_frames.load(Relaxed),

            stable: verdicts.stable,
            clock_verified: verdicts.clock_verified,
            payload_verified: verdicts.payload_verified,
            payload_constant_for_ms: verdicts.payload_constant_for_ms,
        }
    }
}

impl Drop for DacStream {
    fn drop(&mut self) {
        let _ = self.inner.close();
    }
}
