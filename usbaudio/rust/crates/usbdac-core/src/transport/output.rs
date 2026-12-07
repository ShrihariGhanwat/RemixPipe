use super::*;

/// Wire byte of PCM digital silence for a PLAYBACK_FIRST bootstrap.
///
/// FMT-6: Type I U8 is offset binary, so its silence is 0x80
/// (`uac2_frmts20.txt` §2.3.1.7.2; ALSA `endpoint.c:1135-1136` sets
/// `silence_value = 0x80` for SNDRV_PCM_FORMAT_U8 and fills silent packets
/// with it at `endpoint.c:309-310`). Signed PCM silence is all-zero bytes.
/// DSD never takes this path (the PLAYBACK_FIRST gate requires PCM).
pub(super) fn bootstrap_silence_byte(format_tag: u16) -> u8 {
    if format_tag == FORMAT_TAG_PCM8 {
        0x80
    } else {
        0
    }
}

/// Bootstrap the exact PLAYBACK_FIRST pair without touching application PCM,
/// playback position, loss accounting, or payload verification. Every byte is
/// `silence` ([`bootstrap_silence_byte`]).
pub(super) fn nominal_pcm_silence(
    scheduler: &mut IsoPacketScheduler,
    max_packet: usize,
    stride: usize,
    epoch: u64,
    silence: u8,
) -> Result<IsoTransferPayload, String> {
    let packet_sizes = scheduler.next_transfer_packet_bytes();
    if stride == 0
        || packet_sizes.is_empty()
        || packet_sizes
            .iter()
            .any(|&n| n == 0 || n > max_packet || n % stride != 0)
    {
        return Err("invalid PLAYBACK_FIRST nominal silence geometry".into());
    }
    let bytes = packet_sizes.iter().sum();
    Ok(IsoTransferPayload {
        packet_sizes,
        transfer_buffer: vec![silence; bytes],
        packet_samples: vec![],
        underrun: false,
        held: true,
        frame_count: 0,
        music_frames: 0,
        epoch,
        dop_span: None,
    })
}

pub(super) fn retire_bootstrap(
    slot: &mut IsoTransferSlot,
    acceptance: PacketAcceptance,
) -> Result<bool, Error> {
    retire_bootstrap_completion(slot, acceptance).map(|completion| completion.is_some())
}

pub(super) fn retire_bootstrap_completion(
    slot: &mut IsoTransferSlot,
    acceptance: PacketAcceptance,
) -> Result<Option<Instant>, Error> {
    let Some((status, completed, _)) = slot.take_completion() else {
        return Ok(None);
    };
    let Some(completed) = completed else {
        slot.mark_completed();
        return Err(Error::Transfer(
            "bootstrap callback timestamp missing".into(),
        ));
    };
    let result = if status == LIBUSB_TRANSFER_COMPLETED {
        slot.validate_packets(acceptance)
            .map_err(Error::Transfer)
            .and_then(|stats| {
                if stats == CompletionStats::default() {
                    Ok(())
                } else {
                    Err(Error::Transfer(
                        "PLAYBACK_FIRST silence was not accepted unchanged".into(),
                    ))
                }
            })
    } else if status == LIBUSB_TRANSFER_NO_DEVICE {
        Err(Error::DeviceLost)
    } else {
        Err(Error::Transfer(format!(
            "PLAYBACK_FIRST silence transfer status {status}"
        )))
    };
    slot.mark_completed();
    result.map(|()| Some(completed))
}

fn duration_us(duration: Duration) -> u64 {
    duration.as_micros().min(u128::from(u64::MAX)) as u64
}

fn worker_gap_us(total: Duration, pump: Duration, intentional: Duration) -> (u64, u64) {
    (
        duration_us(total),
        duration_us(total.saturating_sub(pump).saturating_sub(intentional)),
    )
}

fn callback_retirement_is_late(age_us: u64) -> bool {
    age_us > 10_000
}

fn worker_gap_thresholds(gap_us: u64) -> (bool, bool) {
    (gap_us > 10_000, gap_us > 50_000)
}

// This remains a conservative submission-time estimate, not a USB-frame clock.
// Inspect only the queue that survived retirement of the complete event batch;
// a fresh submission must never extend an already exhausted continuity deadline.
fn implicit_out_queue_failure(
    now: Instant,
    last_valid: Instant,
    active_slots: usize,
    pending_submissions: impl Iterator<Item = Instant>,
    geometry: &IsoQueueGeometry,
) -> Option<&'static str> {
    if active_slots == 0 {
        return Some("implicit_xrun: empty OUT bus queue");
    }
    let coverage = pending_submissions
        .map(|at| {
            (at + Duration::from_micros(geometry.transfer_us())).saturating_duration_since(now)
        })
        .max()
        .unwrap_or_default();
    if now.saturating_duration_since(last_valid) > Duration::from_micros(geometry.queued_us())
        && coverage <= Duration::from_micros(u64::from(geometry.service_interval_us))
    {
        return Some("implicit_xrun: OUT continuity deadline expired");
    }
    None
}

/// Whether this batch's implicit-feedback OUT queue check waits for the
/// implicit refill: a DoP flush rewind (`dop_phase::RewindBatch`), or, on any
/// implicit stream, a cancelling flush whose transfers are outstanding at the
/// start of the batch or still now (`flush_cancel::FlushBatch`).
pub(super) fn implicit_queue_check_deferred(
    rewind_batch: RewindBatch,
    rewind: &DopFlushRewind,
    flush_batch: FlushBatch,
    cancellations_outstanding: bool,
) -> bool {
    rewind_batch.defers_queue_check(rewind)
        || flush_batch.defers_queue_check(cancellations_outstanding)
}

/// `implicit_out_queue_failure` for one event batch: deferred while a
/// cancelling flush empties the queue by design
/// ([`implicit_queue_check_deferred`]), so the implicit refill runs first.
pub(super) fn implicit_out_queue_failure_this_batch(
    rewind_window: bool,
    now: Instant,
    last_valid: Instant,
    active_slots: usize,
    pending_submissions: impl Iterator<Item = Instant>,
    geometry: &IsoQueueGeometry,
) -> Option<&'static str> {
    if rewind_window {
        return None;
    }
    implicit_out_queue_failure(now, last_valid, active_slots, pending_submissions, geometry)
}

#[cfg(test)]
pub(super) fn prepare_iso_transfer_payload(
    scheduler: &mut IsoPacketScheduler,
    pcm_buffer: &Arc<Mutex<PcmRing>>,
    runtime_stats: &RuntimeStats,
    candidate: &IsoStreamCandidate,
    slot_bytes: usize,
    channels: usize,
    bytes_per_frame: usize,
    dsd_transport: DsdTransportMode,
    dsd_big_endian: bool,
    dsd_bit_reverse: bool,
) -> Result<Option<IsoTransferPayload>, String> {
    prepare_iso_transfer_payload_held(
        scheduler,
        pcm_buffer,
        runtime_stats,
        candidate,
        slot_bytes,
        channels,
        bytes_per_frame,
        dsd_transport,
        dsd_big_endian,
        dsd_bit_reverse,
        false,
    )
}

#[cfg(test)]
pub(super) fn prepare_implicit_refill_for_test(
    scheduler: &mut IsoPacketScheduler,
    pcm_buffer: &Arc<Mutex<PcmRing>>,
    runtime_stats: &RuntimeStats,
    candidate: &IsoStreamCandidate,
    held: bool,
) -> IsoTransferPayload {
    prepare_iso_transfer_payload_held(
        scheduler,
        pcm_buffer,
        runtime_stats,
        candidate,
        2,
        2,
        4,
        DsdTransportMode::None,
        false,
        false,
        held,
    )
    .unwrap()
    .unwrap()
}

/// Build startup lock silence through the normal transport encoder, retaining
/// application samples and the existing volume, audit and flush accounting.
fn prepare_iso_transfer_payload_held(
    scheduler: &mut IsoPacketScheduler,
    pcm_buffer: &Arc<Mutex<PcmRing>>,
    runtime_stats: &RuntimeStats,
    candidate: &IsoStreamCandidate,
    slot_bytes: usize,
    channels: usize,
    bytes_per_frame: usize,
    dsd_transport: DsdTransportMode,
    dsd_big_endian: bool,
    dsd_bit_reverse: bool,
    force_held: bool,
) -> Result<Option<IsoTransferPayload>, String> {
    let paused = runtime_stats.paused.load(Ordering::Acquire);
    let draining = runtime_stats.draining.load(Ordering::Acquire);
    let gain = runtime_stats.software_gain();
    let packet_sizes = scheduler.next_transfer_packet_bytes();
    let total_bytes: usize = packet_sizes.iter().sum();
    if total_bytes == 0 {
        return Ok(None);
    }

    if packet_sizes
        .iter()
        .any(|packet_size| *packet_size > candidate.max_packet_bytes)
    {
        return Err(format!(
            "USB packet exceeds endpoint max packet size: packets={:?}, endpoint_max={}",
            packet_sizes, candidate.max_packet_bytes
        ));
    }

    if packet_sizes
        .iter()
        .any(|packet_size| packet_size % bytes_per_frame != 0)
    {
        return Err(format!(
            "USB packet is not aligned to {}-byte transport frames: {:?}",
            bytes_per_frame, packet_sizes
        ));
    }

    let total_samples = if dsd_transport == DsdTransportMode::Native {
        total_bytes
    } else {
        total_bytes / slot_bytes
    };
    let mut packet_samples = vec![0i32; total_samples];
    // Held transfers carry wire silence but keep the iso stream (and the DAC's
    // clock lock) running. They neither consume the ring nor count as an
    // underrun, and they skip the payload audit: silence is expected there and
    // must not clear the verified state.
    let (underrun, held, music_samples, epoch, dop_span) = {
        let mut guard = pcm_buffer.lock();
        let dop_span =
            (dsd_transport == DsdTransportMode::DoP).then(|| guard.next_dop_span(total_samples));
        // After a flush, wait for the same small threshold that starts the
        // stream (never less than one whole transfer), not the deep target.
        // A draining stream plays out whatever is left, however short.
        let refill_samples = if draining {
            1
        } else {
            total_samples.max(runtime_stats.start_threshold_samples)
        };
        // ISO2-3 / FMT2-4: a DoP refill after a flush the output loop has not
        // handled yet would stamp new-position music as if the old frames it
        // is about to cancel had played. Hold it instead: held silence of the
        // new epoch is cancelled with them (`with_held_dop_transfers`) and
        // prepared again from the rewound phase, and no music is consumed.
        // Linux needs no such hold: it never cancels queued URBs and stamps
        // at fill time (references/linux/sound/usb/pcm.c:1446-1457).
        let handled_epoch = runtime_stats
            .dop_handled_flush_epoch
            .load(Ordering::Acquire);
        let flush_unhandled = dsd_transport == DsdTransportMode::DoP
            && handled_epoch != u64::MAX
            && guard.flush_epoch() != handled_epoch;
        let held = force_held || paused || flush_unhandled || guard.awaiting_refill(refill_samples);
        let (underrun, held, music_samples) = if held {
            guard.fill_wire_silence(&mut packet_samples, dsd_transport);
            (false, true, 0)
        } else {
            let pop = guard.pop_music_into_or_pad(&mut packet_samples, channels, dsd_transport);
            // After drain() the padded tail is expected, not an underrun, and a
            // transfer with no music left in it is just held silence.
            (
                pop.underrun && !draining,
                draining && pop.music_samples == 0,
                pop.music_samples,
            )
        };
        // Account the music as in flight before the ring shrinks, so a reader
        // that sees the empty ring also sees the music on the bus.
        runtime_stats
            .inflight_music_frames
            .fetch_add((music_samples / channels.max(1)) as u64, Ordering::Release);
        runtime_stats
            .buffered_samples
            .store(guard.len_samples(), Ordering::Release);
        (underrun, held, music_samples, guard.flush_epoch(), dop_span)
    };
    runtime_stats
        .last_transfer_held
        .store(held, Ordering::Release);
    runtime_stats
        .last_transfer_underrun
        .store(underrun, Ordering::Release);
    if gain != 1.0 && dsd_transport == DsdTransportMode::None && music_samples > 0 {
        apply_software_gain(&mut packet_samples[..music_samples], gain);
    }

    let mut transfer_buffer = vec![0u8; total_bytes];
    if candidate.format_tag == FORMAT_TAG_PCM8 {
        if candidate.subslot_size != 1 || candidate.bit_resolution != 8 {
            return Err("unsigned8 requires exactly one byte and eight valid bits".into());
        }
        encode_unsigned8_slots(&packet_samples, &mut transfer_buffer)?;
    } else {
        encode_usb_pcm_slots(
            &packet_samples,
            &mut transfer_buffer,
            candidate.subslot_size,
            candidate.bit_resolution,
            dsd_transport,
            candidate.channels,
            dsd_big_endian,
            dsd_bit_reverse,
        )?;
        // M-Audio big-endian alternates (encode::big_endian_pcm_alternate,
        // references/linux/sound/usb/quirks.c:1809-1831): the same sample
        // values, most-significant byte first. Every PCM write path, the
        // host's wire bytes included, reaches the wire through here, so the
        // bit-perfect path carries the swap too.
        if candidate.pcm_big_endian && dsd_transport == DsdTransportMode::None {
            swap_pcm_subslots(&mut transfer_buffer, candidate.subslot_size);
        }
    }
    if held {
        // Expected silence: leave the audit latch alone.
    } else if dsd_transport != DsdTransportMode::None {
        observe_dsd_payload_audit(audit_dsd_payload(
            &transfer_buffer,
            dsd_transport,
            candidate.subslot_size,
            candidate.channels,
        ));
    } else {
        observe_pcm_payload_audit(audit_pcm_payload(
            &transfer_buffer,
            candidate.subslot_size,
            candidate.channels,
        ));
    }

    Ok(Some(IsoTransferPayload {
        frame_count: packet_samples.len() / channels,
        packet_sizes,
        packet_samples,
        transfer_buffer,
        underrun,
        held,
        music_frames: music_samples / channels.max(1),
        epoch,
        dop_span,
    }))
}

/// Publish how much music is submitted to the bus and not yet completed, for
/// transfers filled since the last flush. Called by the output thread, which
/// owns the slots, after it has handled a batch of completions and submissions.
pub(super) fn publish_inflight_music(slots: &[IsoTransferSlot], runtime_stats: &RuntimeStats) {
    let epoch = runtime_stats.flush_epoch.load(Ordering::Acquire);
    let inflight = inflight_music_frames(
        epoch,
        slots
            .iter()
            .filter(|slot| slot.in_flight)
            .map(|slot| (slot.queued_epoch, slot.queued_music_frames as u64)),
    );
    runtime_stats
        .inflight_music_frames
        .store(inflight, Ordering::Relaxed);
}

pub(super) fn publish_transport_loss(runtime_stats: &RuntimeStats, tracker: &LossTracker) {
    runtime_stats
        .lost_frames
        .store(tracker.lost_frames(), Ordering::Relaxed);
    runtime_stats
        .short_packets
        .store(tracker.short_packets(), Ordering::Relaxed);
    runtime_stats
        .zero_packets
        .store(tracker.zero_packets(), Ordering::Relaxed);
    runtime_stats
        .data_urb_timeouts
        .store(tracker.data_urb_timeouts(), Ordering::Relaxed);
    if tracker.is_latched() {
        runtime_stats
            .transport_loss_latched
            .store(true, Ordering::Relaxed);
    }
}

/// A playback completion advances an adaptive source's USB clock only when
/// every submitted packet was accepted unchanged. Held wire silence (pause or
/// flush refill) qualifies by the same geometry as music.
pub(super) fn qualifies_implicit_feedforward_completion(
    status: i32,
    stats: &CompletionStats,
    packet_sizes: &[usize],
    bytes_per_frame: usize,
    queued_frames: u64,
) -> bool {
    status == LIBUSB_TRANSFER_COMPLETED
        && *stats == CompletionStats::default()
        && queued_frames > 0
        && bytes_per_frame > 0
        && packet_sizes.iter().any(|&bytes| bytes > 0)
        && packet_sizes
            .iter()
            .all(|bytes| bytes % bytes_per_frame == 0)
}

pub(super) fn update_transfer_timing_stats(
    runtime_stats: &RuntimeStats,
    turnaround_us: u64,
    submit_gap_us: u64,
    stream_started_at: Instant,
) {
    runtime_stats
        .last_transfer_turnaround_us
        .store(turnaround_us, Ordering::Relaxed);
    if turnaround_us
        > runtime_stats
            .max_transfer_turnaround_us
            .load(Ordering::Relaxed)
    {
        runtime_stats
            .max_transfer_turnaround_us
            .store(turnaround_us, Ordering::Relaxed);
    }

    runtime_stats
        .last_submit_gap_us
        .store(submit_gap_us, Ordering::Relaxed);
    if submit_gap_us > runtime_stats.max_submit_gap_us.load(Ordering::Relaxed) {
        runtime_stats
            .max_submit_gap_us
            .store(submit_gap_us, Ordering::Relaxed);
    }

    let elapsed_us = stream_started_at.elapsed().as_micros().max(1) as u64;
    let completed_frames = runtime_stats.consumer_frames.load(Ordering::Relaxed);
    let effective_consumer_rate_milli_hz = completed_frames
        .saturating_mul(1_000_000_000)
        .checked_div(elapsed_us)
        .unwrap_or(0);
    runtime_stats
        .effective_consumer_rate_milli_hz
        .store(effective_consumer_rate_milli_hz, Ordering::Relaxed);
}

pub(super) fn drain_iso_transfer_slots(context: &Context, slots: &mut [IsoTransferSlot]) {
    for slot in slots.iter_mut() {
        slot.cancel();
    }

    retire_cancelled_iso_transfer_slots(context, slots);
}

/// Retire a pool after its complete owner batch has requested cancellation.
pub(super) fn retire_cancelled_iso_transfer_slots(
    context: &Context,
    slots: &mut [IsoTransferSlot],
) {
    let mut warned = false;
    while slots.iter().any(|slot| slot.in_flight) {
        if let Err(error) = context.handle_events(Some(Duration::from_millis(10))) {
            if !warned {
                log_warn!("USB cancellation retirement pending: {}", error);
                warned = true;
            }
            thread::sleep(Duration::from_millis(10));
        }
        for slot in slots.iter_mut() {
            if slot.take_completion().is_some() {
                slot.mark_completed();
            }
        }
    }
}

pub(super) fn drain_feedback_transfer_slots(context: &Context, slots: &mut [FeedbackTransferSlot]) {
    for slot in slots.iter_mut() {
        slot.cancel();
    }
    let mut warned = false;
    while slots.iter().any(|slot| slot.in_flight) {
        if let Err(error) = context.handle_events(Some(Duration::from_millis(10))) {
            if !warned {
                log_warn!("USB feedback cancellation retirement pending: {}", error);
                warned = true;
            }
            thread::sleep(Duration::from_millis(10));
        }
        for slot in slots.iter_mut() {
            if slot.take_completion().is_some() {
                slot.mark_completed();
            }
        }
    }
}

/// Cancels `targets`, the transfers the flush left on the bus
/// (`flush_cancel_targets`, plus `with_held_dop_transfers` on DoP), and waits
/// until libusb has handed every one back. Returns how many were cancelled (0
/// when the bus holds nothing of the old position).
///
/// The cancelled slots are only flagged here: their completions are taken by
/// the output loop, which recognises them (`classify_completion`), skips loss
/// and played accounting, and refills the slot. The buffers stay alive until
/// then. The feedback transfer is not touched: it is an IN transfer that
/// carries no audio, so there is nothing of the old position in it, and its
/// reports are as good after a flush as before.
pub(super) fn cancel_stale_transfers_for_flush(
    context: &Context,
    slots: &mut [IsoTransferSlot],
    targets: &[usize],
) -> Result<usize, String> {
    if targets.is_empty() {
        return Ok(0);
    }
    for &index in targets {
        slots[index].cancel_for_flush();
    }
    let slots_ref: &[IsoTransferSlot] = slots;
    wait_for_acknowledgements(
        || {
            targets
                .iter()
                .filter(|&&index| !slots_ref[index].completion_ready())
                .count()
        },
        || {
            context
                .handle_events(Some(Duration::from_millis(10)))
                .map_err(|error| format!("libusb_handle_events failed: {}", error))
        },
        FLUSH_CANCEL_TIMEOUT,
    )?;
    Ok(targets.len())
}

/// The flush of a `FORCE_IFACE_RESET` device (`iface_reset`): cancels
/// `targets` (every OUT transfer in flight) and the explicit feedback
/// transfers, waits until libusb has handed every one back (the
/// SET_INTERFACE would otherwise end them under libusb, which reports that as
/// a gone device), then sends alternate 0 and the stream's alternate
/// (`reset_interface`). The OUT completions are retired by the output loop as
/// for any flush, after the reset; the caller restarts the feedback pipe.
pub(super) fn restart_with_interface_reset(
    context: &Context,
    claimed: &ClaimedHandle,
    slots: &mut [IsoTransferSlot],
    targets: &[usize],
    mut feedback: Option<&mut FeedbackTransfers>,
    plan: &InterfaceResetPlan,
) -> Result<ResetOutcome, String> {
    for &index in targets {
        slots[index].cancel_for_flush();
    }
    if let Some(transfers) = feedback.as_deref_mut() {
        transfers.cancel_for_restart();
    }
    let slots_ref: &[IsoTransferSlot] = slots;
    wait_for_acknowledgements(
        || {
            targets
                .iter()
                .filter(|&&index| !slots_ref[index].completion_ready())
                .count()
                + feedback
                    .as_deref_mut()
                    .map_or(0, |transfers| transfers.retire_for_restart())
        },
        || {
            context
                .handle_events(Some(Duration::from_millis(10)))
                .map_err(|error| format!("libusb_handle_events failed: {}", error))
        },
        FLUSH_CANCEL_TIMEOUT,
    )?;
    reset_interface(plan, &mut ClaimedResetBus(claimed))
}

/// The interface reset's requests on the stream's claimed handle.
struct ClaimedResetBus<'a>(&'a ClaimedHandle);

impl PitchIo for ClaimedResetBus<'_> {
    fn set_pitch(&mut self, endpoint: u8, request: PitchRequest) -> Result<(), String> {
        set_endpoint_pitch(&self.0.handle, endpoint, request)
    }
}

impl InterfaceResetBus for ClaimedResetBus<'_> {
    fn set_interface(&mut self, interface: u8, alternate: u8) -> Result<(), String> {
        self.0.set_alternate_setting(interface, alternate)
    }

    fn set_uac1_rate(&mut self, interface: u8, endpoint: u8, rate: u32) -> Result<(), String> {
        set_uac1_sampling_frequency(&self.0.handle, interface, endpoint, rate)
    }

    fn get_uac1_rate(&mut self, interface: u8, endpoint: u8) -> Result<u32, String> {
        get_uac1_sampling_frequency(&self.0.handle, interface, endpoint)
    }
}

// LIBUSB_ERROR_OTHER hides several IOKit errors. A fresh submit lets Darwin
// pick a new bus frame after a scheduling refusal. Keep this policy macOS-only
// and provisional until the native evidence identifies the actual failure.
fn retry_darwin_iso_submit(status: Option<i32>, attempt: u8) -> bool {
    attempt == 1 && status == Some(libusb1_sys::constants::LIBUSB_ERROR_OTHER)
}

fn record_iso_submit(
    stats: &RuntimeStats,
    slot: &IsoTransferSlot,
    candidate: &IsoStreamCandidate,
    generation: u64,
    attempt: u8,
    packets: usize,
    outcome: &'static str,
    lost_frames: u64,
) {
    if let Some(trace) = &stats.feedback_trace {
        trace.record_iso_submit(crate::IsoSubmitIncident {
            elapsed_us: 0,
            interface_number: candidate.interface_number,
            alt_setting: candidate.alt_setting,
            endpoint_address: candidate.endpoint_address,
            slot: slot.slot_index,
            generation,
            attempt,
            libusb_status: slot.last_submit_status,
            native_error: slot.last_native_submit_error.clone(),
            outcome,
            packets,
            service_interval_us: candidate.service_interval_us,
            queued_slots: stats.transfer_queue_depth.load(Ordering::Relaxed),
            adaptive_queue_us: stats.adaptive_queue_us.load(Ordering::Relaxed),
            max_event_pump_elapsed_us: stats.max_event_pump_elapsed_us.load(Ordering::Relaxed),
            max_worker_loop_gap_us: stats.max_worker_loop_gap_us.load(Ordering::Relaxed),
            lost_frames,
        });
    }
}

/// Fills `slot` from the ring and submits it, as the output loop does for every
/// completed slot. `Ok(false)`: the scheduler had nothing to send.
fn submit_next_transfer(
    slot: &mut IsoTransferSlot,
    handle: &DeviceHandle<Context>,
    scheduler: &mut IsoPacketScheduler,
    pcm_buffer: &Arc<Mutex<PcmRing>>,
    runtime_stats: &RuntimeStats,
    candidate: &IsoStreamCandidate,
    slot_bytes: usize,
    channels: usize,
    bytes_per_frame: usize,
    playback_format: PlaybackFormat,
    dsd_big_endian: bool,
    dsd_bit_reverse: bool,
    force_held: bool,
    logged_transfer_preview: &mut bool,
    logged_usb_encode_format: &mut bool,
    underrun_count: &mut u64,
    shared: &StreamShared,
    was_underrun: &mut bool,
    loss_tracker: &mut LossTracker,
    stream_started_at: Instant,
    stop: &AtomicBool,
) -> Result<bool, String> {
    let mut attempt = 1;
    loop {
        let payload = match prepare_iso_transfer_payload_held(
            scheduler,
            pcm_buffer,
            runtime_stats,
            candidate,
            slot_bytes,
            channels,
            bytes_per_frame,
            playback_format.dsd_transport,
            dsd_big_endian,
            dsd_bit_reverse,
            force_held,
        ) {
            Ok(Some(payload)) => payload,
            Ok(None) if attempt == 1 => return Ok(false),
            Ok(None) => return Err("USB direct transfer retry has no packet schedule".into()),
            Err(error) => {
                return Err(format!("USB direct transfer preparation failed: {}", error));
            }
        };
        record_prepared_iso_transfer(
            &payload,
            playback_format,
            candidate,
            runtime_stats,
            bytes_per_frame,
            logged_transfer_preview,
            logged_usb_encode_format,
            underrun_count,
        );
        note_underrun_edge(shared, was_underrun, payload.underrun);
        let scheduled = payload.transfer_buffer.len() / bytes_per_frame;
        let packets = payload.packet_sizes.len();
        let held = payload.held;
        let frames = payload.frame_count as u64;
        let music = payload.music_frames as u64;
        let epoch = payload.epoch;
        let generation = slot.generation.saturating_add(1);
        let Err(error) = slot.submit(handle, candidate.endpoint_address, payload) else {
            if candidate.implicit_feedback.is_some() {
                runtime_stats
                    .implicit_scheduled_frames
                    .fetch_add(scheduled as u64, Ordering::Relaxed);
            }
            if attempt == 2 {
                record_iso_submit(
                    runtime_stats,
                    slot,
                    candidate,
                    generation,
                    attempt,
                    packets,
                    "recovered",
                    0,
                );
                log_warn!(
                    target: "usbdac_core::transport::iso_submit",
                    "[USB] OUT submit recovered endpoint=0x{:02x} slot={} generation={}",
                    candidate.endpoint_address,
                    slot.slot_index,
                    generation,
                );
            }
            return Ok(true);
        };
        let retry = cfg!(target_os = "macos")
            && retry_darwin_iso_submit(slot.last_submit_status, attempt)
            && !usb_stop_requested(stop);
        log_warn!(
            target: "usbdac_core::transport::iso_submit",
            "[USB] OUT submit attempt={} retry={} code={:?} error={} rateHz={} interface={} alt={} \
             endpoint=0x{:02x} slot={} generation={} packets={} serviceUs={} queuedSlots={} adaptiveQueueUs={} \
             maxEventPumpUs={} maxWorkerLoopGapUs={}",
            attempt,
            retry,
            slot.last_submit_status,
            error,
            playback_format.sample_rate,
            candidate.interface_number,
            candidate.alt_setting,
            candidate.endpoint_address,
            slot.slot_index,
            generation,
            packets,
            candidate.service_interval_us,
            runtime_stats.transfer_queue_depth.load(Ordering::Relaxed),
            runtime_stats.adaptive_queue_us.load(Ordering::Relaxed),
            runtime_stats.max_event_pump_elapsed_us.load(Ordering::Relaxed),
            runtime_stats.max_worker_loop_gap_us.load(Ordering::Relaxed),
        );
        if !retry {
            record_iso_submit(
                runtime_stats,
                slot,
                candidate,
                generation,
                attempt,
                packets,
                "failed",
                0,
            );
            return Err(format!("USB direct transfer failed: {}", error));
        }

        // IOKit refused this slot before it reached the bus. Drop that payload
        // and fill the same slot with the next samples, so no lost sample is
        // also credited as played or replayed after already queued audio.
        let music = if epoch == runtime_stats.flush_epoch.load(Ordering::Acquire) {
            // Only this worker increases the count. A concurrent flush can
            // reduce it to zero, which a saturating decrement must preserve.
            let inflight = runtime_stats.inflight_music_frames.load(Ordering::Relaxed);
            runtime_stats
                .inflight_music_frames
                .fetch_min(inflight.saturating_sub(music), Ordering::Release);
            music
        } else {
            0
        };
        let verdict = loss_tracker.record_at(
            frames,
            UrbLoss {
                transport_failed: true,
                lost_frames: if held { frames } else { music },
                held,
                ..UrbLoss::default()
            },
            stream_started_at
                .elapsed()
                .as_millis()
                .min(u128::from(u64::MAX)) as u64,
        );
        publish_transport_loss(runtime_stats, loss_tracker);
        if music > 0 {
            shared
                .events
                .emit_stream(crate::events::DacEvent::LostFrames { frames: music });
            shared.note_bit_perfect();
        }
        log_warn!(
            target: "usbdac_core::transport::iso_submit",
            "[USB] OUT submit gap code={:?} slot={} lostFrames={} heldLostFrames={} consecutiveLossyUrbs={}",
            slot.last_submit_status,
            slot.slot_index,
            music,
            if held { frames } else { 0 },
            loss_tracker.consecutive_lossy_urbs(),
        );
        let outcome = if verdict.fatal.is_some() {
            "loss_limit"
        } else {
            "retrying"
        };
        record_iso_submit(
            runtime_stats,
            slot,
            candidate,
            generation,
            attempt,
            packets,
            outcome,
            music,
        );
        if let Some(limit) = verdict.fatal {
            return Err(format!("USB direct transfer failed: {error}; {limit}"));
        }
        if candidate.implicit_feedback.is_some() {
            let pattern = slot
                .rejected_packet_sizes
                .take()
                .ok_or("USB direct transfer retry lost the implicit packet schedule")?;
            scheduler.set_packet_pattern(pattern);
        }
        attempt += 1;
    }
}

pub(super) fn record_prepared_iso_transfer(
    payload: &IsoTransferPayload,
    playback_format: PlaybackFormat,
    candidate: &IsoStreamCandidate,
    runtime_stats: &RuntimeStats,
    bytes_per_frame: usize,
    logged_transfer_preview: &mut bool,
    logged_usb_encode_format: &mut bool,
    underrun_count: &mut u64,
) {
    if !*logged_usb_encode_format {
        log_info!(
            "[USB] PCM encoding: {}-bit (subslot {} bytes) per descriptor",
            candidate.bit_resolution,
            candidate.subslot_size,
        );
        *logged_usb_encode_format = true;
    }

    runtime_stats.frames_per_packet.store(
        payload.packet_sizes.first().copied().unwrap_or_default() / bytes_per_frame,
        Ordering::Relaxed,
    );

    if payload.underrun {
        *underrun_count = (*underrun_count).saturating_add(1);
        runtime_stats
            .underrun_count
            .store(*underrun_count, Ordering::Relaxed);
        if *underrun_count <= 4 || *underrun_count % 64 == 0 {
            log_info!(
                "[USB] underrun count={} buffer_fill={}ms frames_per_packet={} packets_per_transfer={}",
                *underrun_count,
                runtime_stats.buffer_fill_ms(),
                payload.packet_sizes.first().copied().unwrap_or_default() / bytes_per_frame,
                payload.packet_sizes.len(),
            );
        }
    }

    if !*logged_transfer_preview && payload.packet_samples.iter().any(|sample| *sample != 0) {
        log_stream_debug_preview(
            playback_format,
            candidate,
            &payload.packet_sizes,
            &payload.packet_samples,
            &payload.transfer_buffer,
        );
        *logged_transfer_preview = true;
    }
}

/// One `Underrun` event per run of underrun transfers.
pub(super) fn note_underrun_edge(shared: &StreamShared, was_underrun: &mut bool, underrun: bool) {
    if underrun != *was_underrun {
        if let Some(trace) = &shared.stats.feedback_trace {
            let observed_at = Instant::now();
            let stats = &shared.stats;
            trace.record_underrun_at(
                observed_at,
                crate::UnderrunEdge {
                    elapsed_us: 0,
                    kind: if underrun {
                        crate::UnderrunEdgeKind::Started
                    } else {
                        crate::UnderrunEdgeKind::Recovered
                    },
                    underrun_transfers: stats.underrun_count.load(Ordering::Relaxed),
                    buffered_samples: stats.buffered_samples.load(Ordering::Relaxed),
                    capacity_samples: stats.buffer_capacity_samples,
                    channels: stats.channels,
                    producer_frames: stats.producer_frames.load(Ordering::Relaxed),
                    played_frames: stats.played_frames(),
                    inflight_frames: stats.inflight_music_frames.load(Ordering::Relaxed),
                    flush_epoch: stats.flush_epoch.load(Ordering::Relaxed),
                    transfer_queue_depth: stats.transfer_queue_depth.load(Ordering::Relaxed),
                },
            );
        }
        if underrun {
            shared.events.emit_stream(crate::events::DacEvent::Underrun);
        }
    }
    *was_underrun = underrun;
}

/// Copies the feedback loop's local counters into the shared statistics.
pub(super) fn publish_feedback_counters(stats: &RuntimeStats, counters: &FeedbackCounters) {
    stats
        .feedback_reports
        .store(counters.reports, Ordering::Relaxed);
    stats
        .feedback_empty
        .store(counters.empty_polls, Ordering::Relaxed);
    stats
        .feedback_timeouts
        .store(counters.timeouts, Ordering::Relaxed);
    stats
        .feedback_errors
        .store(counters.errors, Ordering::Relaxed);
    stats
        .feedback_rejected
        .store(counters.rejected, Ordering::Relaxed);
    if let Some(reported_at) = counters.last_report_at {
        let since_start = reported_at
            .saturating_duration_since(stats.started_at)
            .as_millis()
            .min(u128::from(u64::MAX - 1)) as u64;
        stats
            .feedback_last_report_ms
            .store(since_start, Ordering::Relaxed);
    }
    if let Some(rate) = counters.last_estimated_sample_rate {
        stats
            .feedback_rate_milli_hz
            .store((rate * 1_000.0).max(0.0) as u64, Ordering::Relaxed);
    }
}

fn publish_feedback_evidence(
    stats: &RuntimeStats,
    counters: &mut FeedbackCounters,
    final_snapshot: bool,
) {
    let Some(mut diagnostics) = counters.diagnostics else {
        return;
    };
    diagnostics.accepted_reports = counters.reports;
    diagnostics.empty_polls = counters.empty_polls;
    diagnostics.rejected_reports = counters.rejected;
    if final_snapshot {
        *stats.explicit_feedback_diagnostics.lock() = Some(diagnostics);
    } else if counters.diagnostics_dirty {
        if let Some(mut snapshot) = stats.explicit_feedback_diagnostics.try_lock() {
            *snapshot = Some(diagnostics);
            counters.diagnostics_dirty = false;
        }
    }
}

/// Process status only on the USB event owner, before any completed data is
/// exposed or rearmed. Preserve the original typed detach/failure for duplex.
fn poll_playback_status(
    status: &mut audio_status::AudioStatus,
    claimed: &ClaimedHandle,
    shared: &StreamShared,
) -> Result<(), Error> {
    let result = status.poll(claimed);
    // VOL-10: a Feature Unit of the volume route changed on the DAC (a knob,
    // a button); it is read again off this thread.
    let notified = status.take_control_notifications();
    if !notified.is_empty() {
        shared
            .volume_notifications
            .notify(&notified, &shared.events);
    }
    let degraded = status.is_degraded();
    if shared
        .stats
        .status_monitor_degraded
        .swap(degraded, Ordering::AcqRel)
        != degraded
    {
        if degraded {
            set_usb_stream_stable(false);
        }
        shared.note_bit_perfect();
    }
    result.map_err(|error| {
        if error != Error::DeviceLost && status.capture_fault_control().is_some() {
            error
        } else {
            invalidate_playback_status(error, shared)
        }
    })
}

fn invalidate_playback_status(error: Error, shared: &StreamShared) -> Error {
    invalidate_clock_verification();
    shared.stats.feedback_locked.store(false, Ordering::Release);
    set_usb_stream_stable(false);
    shared.note_bit_perfect();
    error
}

fn arm_playback_endpoint(
    status: &mut audio_status::AudioStatus,
    claimed: &ClaimedHandle,
    address: u8,
    shared: &StreamShared,
) -> Result<(), Error> {
    status
        .arm_endpoint(claimed, address)
        .map_err(|error| invalidate_playback_status(error, shared))
}

pub(super) fn run_usb_output_loop(
    usb_owner: StreamUsbOwner,
    candidate: IsoStreamCandidate,
    state: SessionState,
    shared: Arc<StreamShared>,
    stop: Arc<AtomicBool>,
    capture: Option<Arc<duplex::Attachment>>,
    post_alt_readback_hz: Option<u32>,
    status_targets: Vec<audio_status::StreamStatusTarget>,
    lock_delay: Option<endpoint_lock::LockDelay>,
    compatibility_admissions: CompatibilityAdmissions,
    iface_reset: Option<InterfaceResetPlan>,
) {
    let mut lock_gate = endpoint_lock::LockDelayGate::new(lock_delay);
    let pcm_buffer = Arc::clone(&shared.ring);
    let runtime_stats = Arc::clone(&shared.stats);
    let claimed_handle = usb_owner.claimed();
    let context = &claimed_handle.context;
    let handle = &claimed_handle.handle;
    let playback_format = state.playback_format.unwrap();
    USB_DSD_PAYLOAD_LATCH.lock().reset();
    USB_PCM_PAYLOAD_LATCH.lock().reset();
    LAST_BIT_PERFECT_LOGGED.store(false, Ordering::Relaxed);
    // The profile belongs to this selected stream; mutable session settings
    // must never change the interpretation of queued DSD bytes.
    let dsd_big_endian = candidate.native_dsd.is_some_and(|p| p.big_endian);
    let dsd_bit_reverse = candidate.native_dsd.is_some_and(|p| p.bit_reverse);
    let slot_bytes = candidate.subslot_size as usize;
    if slot_bytes == 0 {
        let message = "the selected alternate setting has a zero-byte subslot".to_string();
        set_last_error(Some(message.clone()));
        set_engine_state(EngineState::Error, Some(message.clone()));
        shared.fail(Error::Transfer(message));
        drop(usb_owner);
        set_stream_active(false);
        return;
    }

    if let Err(error) = validate_transport_against_playback_format(&candidate, playback_format) {
        set_last_error(Some(error.clone()));
        set_engine_state(EngineState::Error, Some(error.clone()));
        shared.fail(Error::Transfer(error));
        drop(usb_owner);
        set_stream_active(false);
        return;
    }

    // The owner predates this guard, so unwinding retires status before USB
    // alternate restoration. Start before explicit feedback or data submission.
    let mut audio_status = match audio_status::AudioStatus::start(claimed_handle, &status_targets) {
        Ok(status) => status,
        Err(error) => {
            invalidate_clock_verification();
            shared.note_bit_perfect();
            if let Some(capture) = capture.as_ref() {
                capture.finish(Some(error.clone()));
            }
            set_last_error(Some(error.to_string()));
            set_engine_state(EngineState::Error, Some(error.to_string()));
            shared.fail(error);
            set_stream_active(false);
            set_runtime_stats(None);
            set_usb_stream_stable(false);
            return;
        }
    };
    let (vendor_playback_first, programmed_vendor_rate) =
        match vendor_pcm::for_candidate(handle, &candidate) {
            Ok(profile) => (
                profile.is_some(),
                profile.as_ref().is_some_and(|profile| profile.rate_control),
            ),
            Err(message) => {
                set_last_error(Some(message.clone()));
                set_engine_state(EngineState::Error, Some(message.clone()));
                shared.fail(Error::Transfer(message));
                set_stream_active(false);
                return;
            }
        };
    let playback_first = vendor_playback_first
        || (settings().source_has(crate::Quirk::PlaybackFirst)
            && candidate.implicit_feedback.is_some()
            && playback_format.dsd_transport == DsdTransportMode::None);
    let channels = candidate.channels as usize;
    let bytes_per_frame = slot_bytes.saturating_mul(channels);
    let mut bus_config = settings().config.clone();
    if settings().has(crate::Quirk::PlaybackUrbFixup) && candidate.implicit_feedback.is_none() {
        // Deeper initial geometry, still subject to the same hard packet cap.
        bus_config.bus_queue_ms = bus_config.bus_queue_ms.max(48);
        bus_config.transfers_in_flight = bus_config.transfers_in_flight.max(12);
    }
    let mut geometry = IsoQueueGeometry::for_config(candidate.service_interval_us, &bus_config);
    // Explicit feedback, at the default geometry: one transfer per feedback
    // period as in ALSA, with the same time queued. A custom depth, period or
    // the PlaybackUrbFixup depth above is kept as configured.
    let default_geometry = bus_config.transfers_in_flight
        == crate::iso_packet_scheduler::DEFAULT_TRANSFERS_IN_FLIGHT
        && bus_config.bus_queue_ms == crate::iso_packet_scheduler::DEFAULT_BUS_QUEUE_MS
        && bus_config.transfer_period_us.is_none();
    if let Some(endpoint) = candidate.feedback_endpoint.filter(|endpoint| {
        default_geometry
            && candidate.sync_type == SyncType::Asynchronous
            && candidate.implicit_feedback.is_none()
            && endpoint.transfer_type == TransferType::Isochronous
    }) {
        geometry =
            geometry.capped_to_feedback_period(crate::iso_packet_scheduler::alsa_sync_period_us(
                candidate.usb_speed == Speed::Full,
                endpoint.refresh,
                endpoint.interval,
            ));
    }
    let mut scheduler = IsoPacketScheduler::with_geometry(
        playback_format.sample_rate,
        bytes_per_frame,
        candidate.service_interval_us,
        geometry,
    );
    scheduler = scheduler.with_verified_clock(super::session::stream_verdicts().clock_verified);
    // ISO-6 / DESC-10, SourceBacked only: a UAC1 endpoint whose EP_GENERAL
    // sets MaxPacketsOnly gets wMaxPacketSize / frame bytes audio frames in
    // every packet, as Linux's fill_max sends (endpoint.c 163-200, 1382, 1424).
    let fill_max_frames = match max_packets_only::selected(claimed_handle, &candidate) {
        Ok(set) => max_packets_only::fill_frames(
            &settings(),
            set,
            candidate.implicit_feedback.is_some(),
            candidate.max_packet_bytes,
            data_packet_prefix_bytes(),
            bytes_per_frame,
        ),
        Err(error) => {
            log_warn!("[USB] MaxPacketsOnly not read; nominal packets: {error}");
            None
        }
    };
    if let Some(frames) = fill_max_frames {
        log_info!(
            "[USB] MaxPacketsOnly: every packet carries {frames} frames (wMaxPacketSize {}), faster than the nominal rate, as Linux sends",
            candidate.max_packet_bytes
        );
        scheduler = scheduler.with_fill_max_frames(frames);
    }
    if candidate.sync_type == SyncType::Asynchronous
        && candidate.feedback_endpoint.is_some()
        && candidate.implicit_feedback.is_none()
    {
        scheduler = scheduler.with_explicit_feedback_smoothing(bus_config.feedback_smoothing);
    }
    // Implicit feedback owns a matched IN/OUT pool and must retain its geometry.
    let mut adaptive_queue = crate::iso_packet_scheduler::AdaptiveQueue::new(
        geometry,
        bus_config.adaptive_queue
            && candidate.implicit_feedback.is_none()
            && bus_config.transfers_in_flight
                == crate::iso_packet_scheduler::DEFAULT_TRANSFERS_IN_FLIGHT
            && bus_config.bus_queue_ms == crate::iso_packet_scheduler::DEFAULT_BUS_QUEUE_MS
            && bus_config.transfer_period_us.is_none(),
    );
    let transfer_slot_count = adaptive_queue.slots;
    let allocated_slot_count = adaptive_queue.max_slots;
    runtime_stats
        .adaptive_queue_slots
        .store(adaptive_queue.slots as u64, Ordering::Relaxed);
    runtime_stats
        .adaptive_queue_us
        .store(geometry.queued_us(), Ordering::Relaxed);
    // Only declared startup delays need ordered retirement. Reuse this storage
    // until the one-shot proof completes; ordinary streams allocate nothing.
    let mut lock_retirement_order = lock_gate
        .pending()
        .then(|| Vec::<usize>::with_capacity(transfer_slot_count));
    // One-shot: prove whether the sink links a feedback endpoint at all. If this
    // dump shows a FeedbackData IN endpoint that descriptor parsing missed, the
    // discovery path is wrong; if it shows none, host-side feedback is
    // impossible for this device and only bus-side cushioning can help.
    log_iso_endpoint_descriptors(handle, &candidate);
    let feedback_endpoint = candidate.feedback_endpoint;
    let mut feedback_transfers = None;
    let mut feedback_start_error = None;
    let feedback_per_service = settings().has(crate::Quirk::ExplicitFeedbackPerServiceInterval);
    if let Some(endpoint) = feedback_endpoint {
        if candidate.sync_type == SyncType::Asynchronous {
            let device = handle.device();
            let compatibility = device
                .device_descriptor()
                .map(|descriptor| {
                    FeedbackCompatibility::for_device(
                        descriptor.vendor_id(),
                        descriptor.product_id(),
                        candidate.usb_speed,
                        endpoint,
                        playback_format.sample_rate,
                        settings().config.quirk_policy,
                    )
                })
                .unwrap_or_default();
            let feedback_window_ms = if bus_config.transfer_period_us.is_some() {
                bus_config
                    .bus_queue_ms
                    .min(geometry.queued_us().div_ceil(1_000) as u32)
            } else {
                bus_config.bus_queue_ms
            };
            match FeedbackTransfers::new(
                endpoint,
                candidate.usb_speed,
                feedback_window_ms,
                compatibility,
            ) {
                Ok(transfers) => feedback_transfers = Some(transfers),
                Err(error) => {
                    feedback_start_error =
                        Some(format!("explicit feedback allocation failed: {}", error));
                }
            }
        } else {
            dev_eprintln!(
                "[USB] Ignoring feedback endpoint 0x{:02x}: data endpoint sync type is {:?}, not asynchronous",
                endpoint.address,
                candidate.sync_type
            );
        }
    } else if candidate.sync_type == SyncType::Asynchronous && candidate.implicit_feedback.is_none()
    {
        let bus_cushion_ms = geometry.queued_us() / 1000;
        log_warn!(
            "[USB] Async sink exposes no feedback endpoint; host-paced nominal timing with {} \
             queued transfers (~{}ms bus cushion). Drift beyond that cushion will still drop out.",
            transfer_slot_count,
            bus_cushion_ms,
        );
    }
    runtime_stats
        .transfer_queue_depth
        .store(transfer_slot_count, Ordering::Relaxed);
    let mut logged_transfer_preview = false;
    let mut logged_usb_encode_format = false;
    // Lossless isochronous OUT transfers: libusb COMPLETED and the DAC took every
    // submitted byte. Not reset on underrun or loss.
    let mut successful_transfers = 0usize;
    let mut logged_usb_stabilized = false;
    let mut underrun_count = 0u64;
    let mut feedback_counters = FeedbackCounters::default();
    feedback_counters.trace = runtime_stats.feedback_trace.clone();
    feedback_counters.infer_service_interval =
        post_alt_readback_hz == Some(playback_format.sample_rate);
    let mut feedback_stale_warned = false;
    let mut feedback_deadline_noted = false;
    let feedback_health = feedback_endpoint
        .filter(|_| candidate.sync_type == SyncType::Asynchronous)
        .map(|endpoint| {
            let health = ExplicitFeedbackHealth::new(
                endpoint.service_interval_us,
                candidate.is_uac1.then_some(endpoint.refresh),
            );
            // ISO-6: filled packets do not follow feedback, so even refused
            // reports are a diagnostic there, as on Linux.
            if fill_max_frames.is_some() {
                health.diagnostic_only()
            } else {
                health
            }
        });
    feedback_counters.refusal_window = feedback_health.map(|health| health.warning);
    let mut feedback_route = feedback_endpoint
        .filter(|_| {
            feedback_health.is_some()
                && !feedback_per_service
                && feedback_counters.infer_service_interval
                && candidate.usb_speed == Speed::High
                && candidate.service_interval_us > 125
        })
        .map(|endpoint| FeedbackTimebaseRoute::new(&candidate, endpoint));
    if let Some(route) = feedback_route {
        feedback_counters.cached_service_interval = state
            .service_interval_feedback_routes
            .lock()
            .contains(&route);
    }
    if let Some(endpoint) = feedback_endpoint.filter(|_| feedback_health.is_some()) {
        if let Some(trace) = &feedback_counters.trace {
            trace.record(crate::FeedbackTraceEvent::ExplicitFeedbackPolicy {
                smoothing: scheduler.explicit_feedback_smoothing(),
            });
        }
        feedback_counters.diagnostics = Some(crate::ExplicitFeedbackDiagnostics {
            endpoint: endpoint.address,
            transfer_type: transfer_type_label(endpoint.transfer_type),
            link_speed: match candidate.usb_speed {
                Speed::Low => "low",
                Speed::Full => "full",
                Speed::High => "high",
                Speed::Super => "super",
                Speed::SuperPlus => "super_plus",
                _ => "unknown",
            },
            interface_number: candidate.interface_number,
            alt_setting: candidate.alt_setting,
            out_endpoint: candidate.endpoint_address,
            nominal_rate_hz: playback_format.sample_rate,
            post_alt_readback_hz,
            out_service_interval_us: candidate.service_interval_us,
            out_max_packet_bytes: candidate.max_packet_bytes,
            out_bytes_per_frame: bytes_per_frame,
            feedback_interval: endpoint.interval,
            feedback_refresh: endpoint.refresh,
            feedback_service_interval_us: endpoint.service_interval_us,
            feedback_max_packet_bytes: endpoint.max_packet_bytes,
            transfer_slots: feedback_transfers
                .as_ref()
                .map_or(0, |transfers| transfers.slots.len()),
            requested_packet_bytes: feedback_transfers
                .as_ref()
                .map_or(0, |transfers| transfers.slots[0].packet_bytes),
            packets_per_transfer: feedback_transfers
                .as_ref()
                .map_or(0, |transfers| transfers.slots[0].packet_count),
            transfer_timeout_ms: feedback_transfers
                .as_ref()
                .map_or(0, |transfers| transfers.slots[0].timeout_ms),
            per_service_interval_quirk: feedback_per_service,
            ..Default::default()
        });
        feedback_counters.diagnostics_dirty = true;
        publish_feedback_evidence(&runtime_stats, &mut feedback_counters, false);
    }
    let mut min_active_slots = transfer_slot_count;
    // The flush epoch the bus was last checked against (see the cancel below).
    let mut handled_flush_epoch = runtime_stats.flush_epoch.load(Ordering::Acquire);
    let acceptance = PacketAcceptance::new(
        playback_format.sample_rate,
        candidate.service_interval_us,
        bytes_per_frame,
    )
    .with_packet_prefix(data_packet_prefix_bytes());
    let acceptance = match fill_max_frames {
        Some(frames) => acceptance.with_fill_max(frames * bytes_per_frame),
        None => acceptance,
    };
    // Lost audio is counted in the unit `consumer_frames` uses, which for native
    // DSD is one byte per channel rather than a transport frame.
    let ring_frame_bytes = ring_bytes_per_frame(
        playback_format.dsd_transport == DsdTransportMode::Native,
        channels,
        bytes_per_frame,
    );
    let mut loss_tracker = LossTracker::new(LossLimits {
        max_consecutive_lossy_urbs: geometry.max_consecutive_lossy_urbs(),
        max_lost_frames: lost_frame_budget(runtime_stats.sample_rate, USB_MAX_LOST_AUDIO_MS),
    });
    // Separate gates so benign repacketisation cannot use up the budget for
    // lines that report real loss.
    let mut played_music = PlayedMusicCounter::default();
    let mut loss_log_gate = LossLogGate::new(USB_LOSS_LOG_BURST, USB_LOSS_LOG_MIN_INTERVAL_MS);
    let mut repacketised_log_gate =
        LossLogGate::new(USB_LOSS_LOG_BURST, USB_LOSS_LOG_MIN_INTERVAL_MS);
    let mut discarded_music_log_gate =
        LossLogGate::new(USB_LOSS_LOG_BURST, USB_LOSS_LOG_MIN_INTERVAL_MS);
    let transfer_buffer_capacity = scheduler.packets_per_transfer().saturating_mul(
        candidate
            .max_packet_bytes
            .max(1)
            .saturating_add(data_packet_prefix_bytes()),
    );
    let mut slots = Vec::with_capacity(allocated_slot_count);
    let mut active_slots = 0usize;
    let mut explicit_feedback_fault = feedback_start_error.is_some();
    let mut out_flush_deadline: Option<Instant> = None;
    // DoP marker phase across a flush that cancels transfers (`dop_phase`).
    let dop_stream = playback_format.dsd_transport == DsdTransportMode::DoP;
    let mut dop_rewind = DopFlushRewind::default();
    let mut fatal_error: Option<String> = feedback_start_error;
    let mut implicit_feedback_fault = false;
    let mut capture_failure: Option<Error> = None;
    let mut device_lost = false;
    let mut was_underrun = false;
    // A FORCE_IFACE_RESET device resets its interface when a flush stops the
    // OUT endpoint (`iface_reset`). Only a stream this loop can restart in
    // place is stopped; another one keeps the bus running.
    // The plan exists exactly when the row applies with its reset; a reset
    // tier without one never stops the endpoint unreset.
    let reset_tier = match (iface_reset.is_some(), settings().interface_reset_tier()) {
        (true, _) => InterfaceResetTier::Reset,
        (false, InterfaceResetTier::Off) => InterfaceResetTier::Off,
        (false, InterfaceResetTier::PlayOut | InterfaceResetTier::Reset) => {
            InterfaceResetTier::PlayOut
        }
    };
    let flush_mode = flush_restart(
        bus_config.cancel_in_flight_on_flush,
        reset_tier,
        capture.is_none() && candidate.implicit_feedback.is_none() && !playback_first,
    );
    let mut logged_play_out_without_reset = false;
    // Only a flush that cancels the bus breaks the DoP phase (`dop_phase`).
    let dop_holds_unhandled_flush = dop_stream
        && matches!(
            flush_mode,
            FlushRestart::CancelStale | FlushRestart::ResetInterface
        );
    if dop_holds_unhandled_flush {
        runtime_stats
            .dop_handled_flush_epoch
            .store(handled_flush_epoch, Ordering::Release);
    }

    let priming_target = runtime_stats.start_threshold_samples;
    log_info!(
        "[USB] Isochronous queue: serviceIntervalUs={} packetsPerTransfer={} slots={} stableTransfers={} \
         packetsInFlight={} transferMs={:.3} busQueueMs={:.3} (target {}ms, slot limit {}, period us {:?}) \
         maxConsecutiveLossyUrbs={}",
        candidate.service_interval_us,
        geometry.packets_per_transfer,
        geometry.transfer_slots,
        geometry.stable_transfers,
        geometry.packets_in_flight(),
        geometry.transfer_us() as f64 / 1000.0,
        geometry.queued_us() as f64 / 1000.0,
        bus_config.bus_queue_ms,
        bus_config.transfers_in_flight,
        bus_config.transfer_period_us,
        geometry.max_consecutive_lossy_urbs(),
    );
    log_info!(
        "[USB] Waiting for stream prime: buffered_samples must reach start_threshold_samples={} before isochronous submit (the ring fills on to its {}-sample target while playing)",
        priming_target,
        runtime_stats.buffer_target_samples,
    );
    while fatal_error.is_none() && !usb_stop_requested(&stop) {
        if audio_status.is_active() {
            if let Err(error) = context.handle_events(Some(Duration::from_millis(2))) {
                device_lost = error == rusb::Error::NoDevice;
                fatal_error = Some(format!("status prime event pump: {error}"));
                break;
            }
            if usb_stop_requested(&stop) {
                break;
            }
            if let Err(error) = poll_playback_status(&mut audio_status, claimed_handle, &shared) {
                device_lost = error == Error::DeviceLost;
                fatal_error = Some(error.to_string());
                capture_failure = Some(error);
                break;
            }
        }
        let buffered = runtime_stats.buffered_samples.load(Ordering::Acquire);
        // drain() with a short tail: play it rather than wait for the threshold.
        if buffered >= priming_target
            || (buffered > 0 && runtime_stats.draining.load(Ordering::Acquire))
        {
            log_info!(
                "[USB] USB stream primed: {} samples buffered (target={})",
                buffered,
                priming_target,
            );
            break;
        }
        if !audio_status.is_active() {
            thread::sleep(Duration::from_millis(2));
        }
    }

    for slot_index in 0..allocated_slot_count {
        if fatal_error.is_some() || usb_stop_requested(&stop) {
            break;
        }
        match IsoTransferSlot::new(
            slot_index,
            scheduler.packets_per_transfer(),
            transfer_buffer_capacity,
        ) {
            Ok(mut slot) => {
                slot.retain_owner(claimed_handle.transfer_owner());
                slots.push(slot);
            }
            Err(error) => {
                fatal_error = Some(format!(
                    "USB direct failed to allocate transfer slot: {}",
                    error
                ));
                break;
            }
        }
    }

    // Only this exact validated vendor pair needs OUT service before IN.
    // Reuse normal slots and the nominal scheduler; callbacks stay on this owner.
    let mut bootstrap = vec![false; slots.len()];
    if playback_first && fatal_error.is_none() && !usb_stop_requested(&stop) {
        for (index, slot) in slots.iter_mut().enumerate() {
            let result = nominal_pcm_silence(
                &mut scheduler,
                candidate.max_packet_bytes,
                bytes_per_frame,
                runtime_stats.flush_epoch.load(Ordering::Acquire),
                bootstrap_silence_byte(candidate.format_tag),
            )
            .and_then(|payload| slot.submit(handle, candidate.endpoint_address, payload));
            match result {
                Ok(()) => {
                    bootstrap[index] = true;
                    active_slots += 1;
                }
                Err(error) => {
                    device_lost = matches!(
                        classify_stream_failure(Some(&error), false, None),
                        Some(Error::DeviceLost)
                    );
                    implicit_feedback_fault = true;
                    fatal_error = Some(error);
                    break;
                }
            }
        }
    }

    let stream_started_at = Instant::now();
    // The explicit feedback lease's epoch: the stream start, or the last
    // restart of the pipe by an interface reset.
    let mut feedback_started_at = stream_started_at;
    let mut capture_pool = None;
    if let Some(attachment) = capture
        .as_ref()
        .filter(|a| !a.shared_implicit && fatal_error.is_none() && !usb_stop_requested(&stop))
    {
        match duplex::InputPool::new(Arc::clone(attachment)) {
            Ok(mut pool) => {
                let start = arm_playback_endpoint(
                    &mut audio_status,
                    claimed_handle,
                    attachment.endpoint.address,
                    &shared,
                )
                .and_then(|()| pool.start(claimed_handle, &stop));
                if let Err(error) = start {
                    device_lost = error == Error::DeviceLost;
                    fatal_error = Some(error.to_string());
                    capture_failure = Some(error);
                }
                capture_pool = Some(pool);
            }
            Err(error) => fatal_error = Some(error),
        }
    }
    let capture_uses_implicit_feedforward = capture_pool
        .as_ref()
        .is_some_and(|pool| pool.uses_implicit_feedforward());
    // Duplex readiness requires a completed, fully valid adaptive-source
    // feedforward send and, for no-control UAC1 capture, measured IN cadence
    // after the declared lock delay, under this same USB event owner.
    while fatal_error.is_none()
        && !usb_stop_requested(&stop)
        && capture_pool.as_ref().is_some_and(|pool| !pool.primed())
    {
        if let Err(error) = context.handle_events(Some(Duration::from_millis(1))) {
            let failure = if error == rusb::Error::NoDevice {
                Error::DeviceLost
            } else {
                Error::Transfer(format!("duplex feedforward event pump: {error}"))
            };
            device_lost = failure == Error::DeviceLost;
            fatal_error = Some(failure.to_string());
            capture_failure = Some(failure);
            break;
        }
        if usb_stop_requested(&stop) {
            break;
        }
        if let Err(error) = poll_playback_status(&mut audio_status, claimed_handle, &shared) {
            device_lost = error == Error::DeviceLost;
            fatal_error = Some(error.to_string());
            capture_failure = Some(error);
            break;
        }
        if let Some(pool) = capture_pool.as_mut() {
            if let Err(error) = pool.pump(handle, &stop) {
                device_lost = error == Error::DeviceLost;
                fatal_error = Some(error.to_string());
                capture_failure = Some(error);
                break;
            }
        }
    }
    let mut implicit = None;
    if fatal_error.is_none() && !usb_stop_requested(&stop) {
        if let Some(source) = candidate.implicit_feedback {
            if let Some(trace) = &runtime_stats.feedback_trace {
                trace.record(crate::FeedbackTraceEvent::ImplicitSource {
                    interface_number: source.interface_number,
                    alt_setting: source.alt_setting,
                    endpoint: source.address,
                    service_interval_us: source.service_interval_us,
                    max_packet_bytes: source.max_packet_bytes,
                    bytes_per_frame: source.bytes_per_frame,
                });
            }
            match ImplicitFeedback::new(
                source,
                geometry,
                bytes_per_frame,
                candidate.max_packet_bytes,
                playback_format.sample_rate,
            ) {
                Ok(mut engine) => {
                    if programmed_vendor_rate {
                        engine.require_vendor_rate_proof();
                    }
                    if !playback_first {
                        engine.attach_capture(
                            capture.as_ref().filter(|a| a.shared_implicit).cloned(),
                        );
                    }
                    log_info!("[USB] Implicit feedback source interface={} alt={} endpoint=0x{:02x} inStride={} outStride={} service={}us packetCapacity={}",
                        source.interface_number, source.alt_setting, source.address, source.bytes_per_frame, bytes_per_frame,
                        source.service_interval_us, source.max_packet_bytes);
                    if let Err(error) = arm_playback_endpoint(
                        &mut audio_status,
                        claimed_handle,
                        source.address,
                        &shared,
                    ) {
                        device_lost = error == Error::DeviceLost;
                        fatal_error = Some(error.to_string());
                        capture_failure = Some(error);
                    } else if let Err(error) = engine.start(claimed_handle, &runtime_stats, &stop) {
                        implicit_feedback_fault = true;
                        fatal_error = Some(error);
                    }
                    while fatal_error.is_none() && !usb_stop_requested(&stop) && !engine.primed() {
                        if let Err(error) = context.handle_events(Some(Duration::from_micros(
                            u64::from(candidate.service_interval_us).min(1000),
                        ))) {
                            device_lost = error == rusb::Error::NoDevice;
                            implicit_feedback_fault = true;
                            fatal_error = Some(format!("implicit event pump failed: {}", error));
                            break;
                        }
                        if usb_stop_requested(&stop) {
                            break;
                        }
                        if let Err(error) =
                            poll_playback_status(&mut audio_status, claimed_handle, &shared)
                        {
                            device_lost = error == Error::DeviceLost;
                            fatal_error = Some(error.to_string());
                            capture_failure = Some(error);
                            break;
                        }
                        if let Some(pool) = capture_pool.as_mut() {
                            if let Err(error) = pool.pump(handle, &stop) {
                                device_lost = error == Error::DeviceLost;
                                fatal_error = Some(error.to_string());
                                capture_failure = Some(error);
                                break;
                            }
                        }
                        if playback_first && !usb_stop_requested(&stop) {
                            for (index, slot) in slots.iter_mut().enumerate() {
                                match retire_bootstrap(slot, acceptance) {
                                    Ok(true) => {
                                        active_slots = active_slots.saturating_sub(1);
                                        bootstrap[index] = false;
                                        let result = nominal_pcm_silence(
                                            &mut scheduler,
                                            candidate.max_packet_bytes,
                                            bytes_per_frame,
                                            runtime_stats.flush_epoch.load(Ordering::Acquire),
                                            bootstrap_silence_byte(candidate.format_tag),
                                        )
                                        .and_then(|payload| {
                                            slot.submit(handle, candidate.endpoint_address, payload)
                                        });
                                        match result {
                                            Ok(()) => {
                                                active_slots += 1;
                                                bootstrap[index] = true;
                                            }
                                            Err(error) => {
                                                device_lost = matches!(
                                                    classify_stream_failure(
                                                        Some(&error),
                                                        false,
                                                        None
                                                    ),
                                                    Some(Error::DeviceLost)
                                                );
                                                implicit_feedback_fault = true;
                                                fatal_error = Some(error);
                                                break;
                                            }
                                        }
                                    }
                                    Ok(false) => (),
                                    Err(error) => {
                                        device_lost = error == Error::DeviceLost;
                                        implicit_feedback_fault = true;
                                        fatal_error = Some(error.to_string());
                                        break;
                                    }
                                }
                            }
                        }
                        if fatal_error.is_none() && !usb_stop_requested(&stop) {
                            if let Err(error) = engine.pump(handle, &runtime_stats, &stop) {
                                implicit_feedback_fault = true;
                                device_lost = error == implicit::ImplicitFault::Removed;
                                fatal_error = Some(error.to_string());
                            }
                        }
                    }
                    if fatal_error.is_none() && !usb_stop_requested(&stop) && engine.primed() {
                        if programmed_vendor_rate {
                            engine.promote_vendor_rate_proof();
                            // The write ACK is not readback. Readiness requires
                            // both contiguous cadence proof and a fresh FIFO prime.
                            set_clock_verification(true, true, true, None);
                        }
                        if playback_first {
                            engine.attach_capture(
                                capture.as_ref().filter(|a| a.shared_implicit).cloned(),
                            );
                        }
                    }
                    implicit = Some(engine);
                }
                Err(error) => {
                    implicit_feedback_fault = true;
                    fatal_error = Some(error);
                }
            }
        }
    }
    if let Some(transfers) = feedback_transfers
        .as_mut()
        .filter(|_| fatal_error.is_none() && !usb_stop_requested(&stop))
    {
        match transfers.start(claimed_handle, &mut feedback_counters) {
            Ok(()) => {
                let slot = &transfers.slots[0];
                let endpoint = slot.endpoint;
                log_info!(
                    "[USB] Feedback endpoint 0x{:02x} {} interval={} service={}us maxPacket={} pollSlots={} pollPackets={} timeout={}ms (asynchronous, nonblocking)",
                    endpoint.address,
                    transfer_type_label(endpoint.transfer_type),
                    endpoint.interval,
                    endpoint.service_interval_us,
                    endpoint.max_packet_bytes,
                    transfers.slots.len(),
                    slot.packet_count,
                    slot.timeout_ms,
                );
            }
            Err(FeedbackFault::DeviceLost) => {
                explicit_feedback_fault = true;
                device_lost = true;
                fatal_error =
                    Some("explicit feedback device disconnected during initial submit".into());
            }
            Err(FeedbackFault::Transfer(error)) => {
                explicit_feedback_fault = true;
                fatal_error = Some(error);
            }
        }
    }

    if fatal_error.is_none() && !usb_stop_requested(&stop) {
        if let Err(error) = arm_playback_endpoint(
            &mut audio_status,
            claimed_handle,
            candidate.endpoint_address,
            &shared,
        ) {
            device_lost = error == Error::DeviceLost;
            fatal_error = Some(error.to_string());
            capture_failure = Some(error);
        }
    }
    if fatal_error.is_none() {
        for slot in slots.iter_mut().take(transfer_slot_count) {
            if slot.in_flight {
                continue;
            }
            if usb_stop_requested(&stop) {
                break;
            }
            if let Some(engine) = implicit.as_mut() {
                engine.running = true;
                if let Err(error) = engine.pump(handle, &runtime_stats, &stop) {
                    device_lost = error == implicit::ImplicitFault::Removed;
                    implicit_feedback_fault = true;
                    fatal_error = Some(error.to_string());
                    break;
                }
                let Some(pattern) = engine.take_pattern(&runtime_stats) else {
                    implicit_feedback_fault = true;
                    fatal_error = Some("implicit prime lost its complete pattern".into());
                    break;
                };
                scheduler.set_packet_pattern(pattern);
            }
            match submit_next_transfer(
                slot,
                handle,
                &mut scheduler,
                &pcm_buffer,
                &runtime_stats,
                &candidate,
                slot_bytes,
                channels,
                bytes_per_frame,
                playback_format,
                dsd_big_endian,
                dsd_bit_reverse,
                lock_gate.pending()
                    || implicit
                        .as_ref()
                        .is_some_and(|engine| engine.pattern_is_silence()),
                &mut logged_transfer_preview,
                &mut logged_usb_encode_format,
                &mut underrun_count,
                &shared,
                &mut was_underrun,
                &mut loss_tracker,
                stream_started_at,
                &stop,
            ) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(error) => {
                    fatal_error = Some(error);
                    break;
                }
            }
            if active_slots == 0 {
                if let Some(pool) = capture_pool.as_mut() {
                    pool.note_playback_submitted(
                        slot.submitted_at
                            .expect("successful OUT submit records its timestamp"),
                        Duration::from_micros(geometry.transfer_us()),
                    );
                }
            }
            active_slots = active_slots.saturating_add(1);
        }
    }
    min_active_slots = min_active_slots.min(active_slots);
    publish_inflight_music(&slots, &runtime_stats);
    compatibility_admissions.publish(
        fatal_error.is_none() && !usb_stop_requested(&stop) && active_slots > 0,
        &shared.events,
        runtime_stats.feedback_trace.as_deref(),
    );
    if active_slots > 0 {
        runtime_stats.started.store(true, Ordering::Release);
        shared.note_bit_perfect();
        shared.refresh_state();
    }

    if fatal_error.is_none()
        && !usb_stop_requested(&stop)
        && capture_uses_implicit_feedforward
        && active_slots == 0
    {
        let error =
            Error::Transfer("implicit feedforward started with an empty OUT bus queue".into());
        fatal_error = Some(error.to_string());
        capture_failure = Some(error);
    }
    if let Some(engine) = implicit.as_mut() {
        engine.running = active_slots > 0;
    }
    let mut previous_worker_at = Instant::now();
    let nominal_guarded = candidate.is_uac1
        && candidate.usb_speed == Speed::Full
        && candidate.sync_type == SyncType::Asynchronous
        && candidate.feedback_endpoint.is_none()
        && candidate.implicit_feedback.is_none();
    let mut nominal_starvation = crate::iso_packet_scheduler::NominalStarvation::default();
    while fatal_error.is_none() && !usb_stop_requested(&stop) {
        if active_slots == 0 && implicit.is_none() {
            break;
        }
        // Retire and refill the whole event batch with the startup decision
        // taken once, so lock proof cannot start application data mid-batch.
        let batch_lock_pending = lock_gate.pending();

        let event_timeout = if audio_status.is_revalidating() {
            Duration::from_millis(1)
        } else if implicit.is_some() {
            Duration::from_micros(u64::from(candidate.service_interval_us).min(1000))
        } else {
            Duration::from_millis(50)
        };
        let mut intentional_wait = Duration::ZERO;
        let event_wait_started = Instant::now();
        let event_result = context.handle_events(Some(event_timeout));
        let event_wait_duration = event_wait_started.elapsed();
        runtime_stats
            .max_event_pump_elapsed_us
            .fetch_max(duration_us(event_wait_duration), Ordering::Relaxed);
        runtime_stats.max_event_pump_timeout_overrun_us.fetch_max(
            duration_us(event_wait_duration.saturating_sub(event_timeout)),
            Ordering::Relaxed,
        );
        if let Err(error) = event_result {
            device_lost = error == rusb::Error::NoDevice;
            fatal_error = Some(format!("libusb_handle_events failed: {}", error));
            break;
        }
        if usb_stop_requested(&stop) {
            break;
        }
        if let Err(error) = poll_playback_status(&mut audio_status, claimed_handle, &shared) {
            let isolated = audio_status
                .capture_fault_control()
                .and_then(|control| {
                    capture_pool.as_mut().map(|pool| {
                        if pool.isolate_status_failure(control, error.clone()) {
                            audio_status.disable_capture_control(control);
                            true
                        } else {
                            false
                        }
                    })
                })
                .unwrap_or(false);
            if !isolated {
                device_lost = error == Error::DeviceLost;
                invalidate_playback_status(error.clone(), &shared);
                fatal_error = Some(error.to_string());
                capture_failure = Some(error);
                break;
            }
        }
        // A flush since the last look: cut what is still queued of the old
        // position. Only transfers filled before the flush are touched (and,
        // on DoP, held silence filled after it, `with_held_dop_transfers`);
        // their completions come back below as `CancelledByFlush`. On a
        // FORCE_IFACE_RESET device everything on the bus is cancelled and the
        // interface is reset before anything is resubmitted (`iface_reset`).
        let flush_epoch = runtime_stats.flush_epoch.load(Ordering::Acquire);
        if flush_epoch != handled_flush_epoch {
            handled_flush_epoch = flush_epoch;
            if dop_holds_unhandled_flush {
                // Refills from here on see the flush handled: this pass
                // cancels and the rewind holds them until the phase is known.
                runtime_stats
                    .dop_handled_flush_epoch
                    .store(flush_epoch, Ordering::Release);
            }
            if flush_mode == FlushRestart::PlayOutWithoutReset && !logged_play_out_without_reset {
                logged_play_out_without_reset = true;
                if reset_tier == InterfaceResetTier::PlayOut {
                    log_info!(
                        "[USB] flush: FORCE_IFACE_RESET device under the default quirk policy; the interface reset needs QuirkPolicy::SourceBacked, so the transfers on the bus play out"
                    );
                } else {
                    log_info!(
                        "[USB] flush: FORCE_IFACE_RESET device; this stream cannot restart its interface in place, so the transfers on the bus play out"
                    );
                }
            }
            if matches!(
                flush_mode,
                FlushRestart::CancelStale | FlushRestart::ResetInterface
            ) {
                let started = Instant::now();
                let slot_state = |slots: &[IsoTransferSlot]| {
                    slots
                        .iter()
                        .map(|slot| (slot.in_flight, slot.queued_epoch, slot.queued_music_frames))
                        .collect::<Vec<_>>()
                };
                let mut targets = flush_cancel_targets(flush_epoch, slot_state(&slots));
                // Nothing of the old position to cut: nothing stops, so there
                // is nothing to reset either.
                let reset_plan = iface_reset
                    .filter(|_| flush_mode == FlushRestart::ResetInterface && !targets.is_empty());
                if reset_plan.is_some() {
                    targets = reset_targets(&targets, slots.iter().map(|slot| slot.in_flight));
                } else if dop_stream {
                    targets = with_held_dop_transfers(targets, flush_epoch, slot_state(&slots));
                }
                // usbfs cancels one URB at a time while the controller plays
                // the rest: newest first, what plays stays a prefix of the
                // queue (flush_cancel::newest_first, FMT-1).
                let targets =
                    crate::flush_cancel::newest_first(targets, |index| slots[index].submitted_at);
                if dop_stream {
                    // Record the marker phase of everything on the bus before
                    // any of it comes back; refills wait until it all has. A
                    // reset cancels everything, so it keeps nothing.
                    dop_rewind.begin(
                        targets
                            .iter()
                            .map(|&index| (slots[index].slot_index, slots[index].queued_dop_span)),
                        slots
                            .iter()
                            .enumerate()
                            .filter(|(index, slot)| slot.in_flight && !targets.contains(index))
                            .map(|(_, slot)| slot.queued_dop_span),
                    );
                }
                let cancel_result = if let Some(plan) = reset_plan.as_ref() {
                    let result = restart_with_interface_reset(
                        context,
                        claimed_handle,
                        &mut slots,
                        &targets,
                        feedback_transfers.as_mut(),
                        plan,
                    );
                    match result {
                        Ok(outcome) => {
                            let admitted = if let ResetOutcome::RateUnverified(proof) = &outcome {
                                // Honest reporting: the rate the open proved
                                // is no longer proven.
                                invalidate_clock_verification();
                                shared.note_bit_perfect();
                                admit_unverified_after_reset(
                                    proof,
                                    playback_format.sample_rate,
                                    playback_format.dsd_transport != DsdTransportMode::None,
                                )
                                .inspect(|()| {
                                    log_warn!(
                                        "[USB] flush: {}; the stream continues rate-unverified",
                                        proof.reason
                                    )
                                })
                            } else {
                                Ok(())
                            };
                            log_info!(
                                "[USB] flush: FORCE_IFACE_RESET interface {} reset to alt 0 and back to alt {} after cancelling {} transfer(s), in {} us",
                                plan.interface,
                                plan.alternate,
                                targets.len(),
                                started.elapsed().as_micros(),
                            );
                            // The feedback pipe restarts as at stream start,
                            // with a fresh lease (`restart_lease`).
                            if let Err(error) = admitted {
                                Err(error)
                            } else if let Some(transfers) = feedback_transfers.as_mut() {
                                feedback_counters.restart_lease();
                                feedback_started_at = Instant::now();
                                match transfers.start(claimed_handle, &mut feedback_counters) {
                                    Ok(()) => Ok(targets.len()),
                                    Err(FeedbackFault::DeviceLost) => {
                                        explicit_feedback_fault = true;
                                        device_lost = true;
                                        Err("explicit feedback device disconnected after an interface reset".into())
                                    }
                                    Err(FeedbackFault::Transfer(error)) => {
                                        explicit_feedback_fault = true;
                                        Err(error)
                                    }
                                }
                            } else {
                                Ok(targets.len())
                            }
                        }
                        Err(error) => {
                            device_lost = crate::error::is_device_gone(&error);
                            Err(error)
                        }
                    }
                } else if implicit.is_some()
                    || feedback_transfers.is_some()
                    || capture_uses_implicit_feedforward
                {
                    for &index in &targets {
                        slots[index].cancel_for_flush();
                    }
                    if !targets.is_empty() {
                        out_flush_deadline.get_or_insert(started + FLUSH_CANCEL_TIMEOUT);
                    }
                    Ok(targets.len())
                } else {
                    cancel_stale_transfers_for_flush(context, &mut slots, &targets)
                };
                intentional_wait += started.elapsed();
                // Synchronous flush retirement can pump another event batch.
                if usb_stop_requested(&stop) {
                    break;
                }
                if let Err(error) = poll_playback_status(&mut audio_status, claimed_handle, &shared)
                {
                    device_lost = error == Error::DeviceLost;
                    fatal_error = Some(error.to_string());
                    capture_failure = Some(error);
                    break;
                }
                match cancel_result {
                    Ok(0) => {}
                    Ok(asked) => {
                        log_info!(
                            "[USB] flush: requested cancellation of {} in-flight transfer(s) in {} us \
                             (cancelled so far: {})",
                            asked,
                            started.elapsed().as_micros(),
                            runtime_stats.flush_cancelled_transfers.load(Ordering::Relaxed),
                        );
                    }
                    Err(error) => {
                        fatal_error = Some(error);
                        break;
                    }
                }
            }
        }

        // Adaptive implicit feedforward must see this event batch's validated
        // OUT completions before it decides whether capture timing is stale.
        // Preserve the established order for explicit and ordinary capture.
        if let Some(pool) = capture_pool
            .as_mut()
            .filter(|pool| !pool.uses_implicit_feedforward())
        {
            let result = if pool.is_retiring() {
                pool.poll_retirement()
            } else {
                pool.pump(handle, &stop)
            };
            if let Err(error) = result {
                if !pool.is_retiring() && pool.isolate_failure(error.clone()) {
                    audio_status.disable_capture_control(pool.capture_control());
                    log_warn!("[USB] Independent capture failed; retiring its transfers while playback continues: {}", error);
                } else {
                    device_lost = error == Error::DeviceLost;
                    fatal_error = Some(error.to_string());
                    capture_failure = Some(error);
                    break;
                }
            }
        }
        if let Some(engine) = implicit.as_mut() {
            if let Err(error) = engine.pump(handle, &runtime_stats, &stop) {
                device_lost = error == implicit::ImplicitFault::Removed;
                implicit_feedback_fault = true;
                fatal_error = Some(error.to_string());
                break;
            }
            shared.note_bit_perfect();
        }
        if let Some(transfers) = feedback_transfers.as_mut() {
            let result = pump_feedback_transfers(
                handle,
                transfers,
                &mut scheduler,
                candidate.service_interval_us,
                candidate.usb_speed,
                candidate.max_packet_bytes / bytes_per_frame.max(1),
                feedback_per_service,
                &mut feedback_counters,
                &stop,
            );
            // Commit the hint only once live timing has accepted a timely
            // report. A conforming report removes an older alternate hint.
            if feedback_counters.reports != 0 {
                if let Some(route) = feedback_route.take() {
                    let mut routes = state.service_interval_feedback_routes.lock();
                    if feedback_counters.selected_service_interval() {
                        routes.insert(route);
                    } else {
                        routes.remove(&route);
                    }
                }
            }
            publish_feedback_counters(&runtime_stats, &feedback_counters);
            publish_feedback_evidence(&runtime_stats, &mut feedback_counters, false);
            if let Err(error) = result {
                explicit_feedback_fault = true;
                match error {
                    FeedbackFault::DeviceLost => {
                        device_lost = true;
                        fatal_error = Some("explicit feedback device disconnected".into());
                    }
                    FeedbackFault::Transfer(error) => {
                        fatal_error = Some(error);
                    }
                }
                break;
            }
            if let Some(health) = feedback_health {
                let (locked, stale, terminal) =
                    health.counters_state(Instant::now(), feedback_started_at, &feedback_counters);
                let old_lock = runtime_stats.feedback_locked.swap(locked, Ordering::AcqRel);
                let old_stale = runtime_stats.feedback_stale.swap(stale, Ordering::AcqRel);
                if old_lock != locked || old_stale != stale {
                    if let Some(trace) = &runtime_stats.feedback_trace {
                        trace.record(crate::FeedbackTraceEvent::Lock { locked, stale });
                    }
                }
                if !locked {
                    set_usb_stream_stable(false);
                }
                if stale && !feedback_stale_warned {
                    shared
                        .events
                        .emit_stream(crate::events::DacEvent::FeedbackStale);
                }
                feedback_stale_warned = stale;
                shared.note_bit_perfect();
                if health.ends_stream(terminal, Instant::now(), &feedback_counters) {
                    explicit_feedback_fault = true;
                    fatal_error = Some(
                        "explicit feedback kept arriving outside the plausible rate window; the DAC is not running at the requested rate".into(),
                    );
                    break;
                }
                if terminal && !feedback_deadline_noted {
                    // Silent feedback: Linux keeps its last rate when
                    // feedback stops (endpoint.c:1871-1873); so does this
                    // stream. The verdict stays withheld until a report
                    // returns.
                    log_warn!(
                        "[USB] Explicit feedback lost: no valid rate report within the deadline; playing on at the last valid rate (nominal before the first report), bit-perfect withheld until feedback returns"
                    );
                }
                feedback_deadline_noted = terminal;
            }
        }

        let now = Instant::now();
        let (loop_gap_us, gap_us) = worker_gap_us(
            now.saturating_duration_since(previous_worker_at),
            event_wait_duration,
            intentional_wait,
        );
        previous_worker_at = now;
        runtime_stats
            .max_worker_loop_gap_us
            .fetch_max(loop_gap_us, Ordering::Relaxed);
        runtime_stats
            .max_worker_gap_us
            .fetch_max(gap_us, Ordering::Relaxed);
        let (over_10ms, over_50ms) = worker_gap_thresholds(gap_us);
        if over_10ms {
            runtime_stats
                .worker_gap_over_10ms
                .fetch_add(1, Ordering::Relaxed);
        }
        if over_50ms {
            runtime_stats
                .worker_gap_over_50ms
                .fetch_add(1, Ordering::Relaxed);
        }
        // Ring occupancy describes the producer, not the DAC FIFO. A full
        // ring is normal and must never terminate nominal playback.
        if nominal_guarded {
            if let Some(empty_ms) = nominal_starvation.observe(
                stream_started_at
                    .elapsed()
                    .as_millis()
                    .min(u128::from(u64::MAX)) as u64,
                runtime_stats.buffered_samples.load(Ordering::Acquire),
                !runtime_stats.paused.load(Ordering::Acquire)
                    && !runtime_stats.draining.load(Ordering::Acquire),
            ) {
                log_warn!("[USB] Nominal asynchronous host ring empty for {} ms; DAC FIFO drift is unobservable", empty_ms);
                shared
                    .events
                    .emit_stream(crate::events::DacEvent::NominalAsyncHostStarvation { empty_ms });
            }
        }
        let mut batch_lossy_completions = 0u32;
        let mut latest_playback_completion = None;
        let retirement_count = if batch_lock_pending {
            let order = lock_retirement_order
                .as_mut()
                .expect("pending lock has retirement storage");
            order.clear();
            order.extend(
                slots
                    .iter()
                    .enumerate()
                    .filter(|(_, slot)| slot.in_flight)
                    .map(|(index, _)| index),
            );
            order.sort_unstable_by_key(|&index| slots[index].submitted_at);
            order.len()
        } else {
            slots.len()
        };
        // Taken after the flush handling: a rewind or flush cancellation
        // outstanding now, or settled by this batch's completions, defers the
        // implicit empty-queue check.
        let rewind_batch = dop_rewind.batch_window();
        let flush_batch = FlushBatch::taken(flush_cancellations_outstanding(
            slots
                .iter()
                .map(|slot| (slot.in_flight, slot.cancelled_for_flush)),
        ));
        for position in 0..retirement_count {
            let index = if batch_lock_pending {
                lock_retirement_order
                    .as_ref()
                    .expect("pending lock has retirement storage")[position]
            } else {
                position
            };
            let slot = &mut slots[index];
            // Do not prove contiguous startup silence beyond an older URB
            // whose outcome is still unknown, including a possible loss.
            if batch_lock_pending && !slot.completion_ready() {
                break;
            }
            if bootstrap[slot.slot_index] {
                match retire_bootstrap(slot, acceptance) {
                    Ok(true) => {
                        // Preserve the bootstrap marker until promotion succeeds.
                        // Refill only after every completion in this batch retires.
                        active_slots = active_slots.saturating_sub(1);
                    }
                    Ok(false) => (),
                    Err(error) => {
                        device_lost = error == Error::DeviceLost;
                        implicit_feedback_fault = true;
                        fatal_error = Some(error.to_string());
                        break;
                    }
                }
                continue;
            }
            let Some((status, completed_at, _actual_length)) = slot.take_completion() else {
                continue;
            };

            let Some(completed_at) = completed_at else {
                slot.mark_completed();
                fatal_error = Some("OUT callback timestamp missing".into());
                break;
            };

            if slot.cancelled_for_flush
                && out_flush_deadline.is_some_and(|deadline| completed_at >= deadline)
            {
                fatal_error =
                    Some("OUT flush cancellation acknowledgement deadline expired".into());
            }

            // DoP: once the last transfer of a cancelling flush is back, the
            // marker phase continues from the last frame that reached the bus
            // (`dop_phase`). Until then nothing is refilled.
            if dop_rewind.waits_for(slot.slot_index) {
                let reached_bus = classify_completion(status, slot.cancelled_for_flush)
                    != Completion::CancelledByFlush;
                if let Some(next_is_fa) = dop_rewind.resolve(slot.slot_index, reached_bus) {
                    pcm_buffer.lock().set_dop_marker_phase(next_is_fa);
                }
            }

            // Cancelled because the stream was flushed: the audio was never
            // played, so it is neither lost nor an underrun nor counted as
            // played, and it must not touch the loss or stability bounds. The
            // slot is free again; refill it (wire silence until the ring has
            // refilled) like any other.
            if classify_completion(status, slot.cancelled_for_flush) == Completion::CancelledByFlush
            {
                if lock_gate.pending() {
                    lock_gate.observe(false, 0, 0);
                }
                runtime_stats
                    .flush_cancelled_transfers
                    .fetch_add(1, Ordering::Relaxed);
                // Only an interface reset cancels music of the new position.
                let discarded = note_discarded_new_position_music(
                    &runtime_stats,
                    runtime_stats.flush_epoch.load(Ordering::Acquire),
                    slot.queued_epoch,
                    slot.queued_music_frames,
                );
                if discarded > 0
                    && discarded_music_log_gate.admit(
                        stream_started_at
                            .elapsed()
                            .as_millis()
                            .min(u128::from(u64::MAX)) as u64,
                    )
                {
                    log_warn!(
                        "[USB] flush: FORCE_IFACE_RESET cancelled {} music frame(s) of the new position before they played (total {}); not counted as lost",
                        discarded,
                        runtime_stats
                            .flush_discarded_new_music_frames
                            .load(Ordering::Relaxed),
                    );
                }
                slot.mark_completed();
                active_slots = active_slots.saturating_sub(1);
                if fatal_error.is_none()
                    && !usb_stop_requested(&stop)
                    && implicit.is_none()
                    && !dop_rewind.holds_refills()
                {
                    match submit_next_transfer(
                        slot,
                        handle,
                        &mut scheduler,
                        &pcm_buffer,
                        &runtime_stats,
                        &candidate,
                        slot_bytes,
                        channels,
                        bytes_per_frame,
                        playback_format,
                        dsd_big_endian,
                        dsd_bit_reverse,
                        batch_lock_pending,
                        &mut logged_transfer_preview,
                        &mut logged_usb_encode_format,
                        &mut underrun_count,
                        &shared,
                        &mut was_underrun,
                        &mut loss_tracker,
                        stream_started_at,
                        &stop,
                    ) {
                        Ok(true) => active_slots = active_slots.saturating_add(1),
                        Ok(false) => {}
                        Err(error) => {
                            fatal_error = Some(error);
                            break;
                        }
                    }
                }
                runtime_stats
                    .transfer_queue_depth
                    .store(active_slots, Ordering::Relaxed);
                continue;
            }

            active_slots = active_slots.saturating_sub(1);
            min_active_slots = min_active_slots.min(active_slots);
            runtime_stats
                .transfer_queue_depth
                .store(active_slots, Ordering::Relaxed);
            // This timestamp is set in the libusb callback, not by the kernel.
            let callback_age_us = duration_us(completed_at.elapsed());
            runtime_stats
                .max_callback_retirement_us
                .fetch_max(callback_age_us, Ordering::Relaxed);
            if callback_retirement_is_late(callback_age_us) {
                runtime_stats
                    .callback_retirement_over_10ms
                    .fetch_add(1, Ordering::Relaxed);
            }

            let turnaround_us = slot.turnaround_us(completed_at).unwrap_or_default();
            let queued_frame_count = slot.queued_frame_count as u64;
            let completed_underrun = slot.queued_underrun;
            let completed_held = slot.queued_held;
            let completed_music_frames = slot.queued_music_frames as u64;
            let completed_epoch = slot.queued_epoch;
            // A single timed-out isochronous URB is a lost slot, not a broken
            // device, so the stream keeps going. Unconfirmed audio is charged
            // without crediting it as consumed, and the stream is bounded by
            // `loss_tracker` below.
            let timed_out = status == LIBUSB_TRANSFER_TIMED_OUT;
            let transfer_failed = matches!(
                status,
                LIBUSB_TRANSFER_ERROR | LIBUSB_TRANSFER_OVERFLOW | LIBUSB_TRANSFER_STALL
            );
            let transfer_result = match status {
                LIBUSB_TRANSFER_COMPLETED => slot.validate_packets(acceptance),
                LIBUSB_TRANSFER_TIMED_OUT => slot.account_timeout(acceptance),
                LIBUSB_TRANSFER_ERROR | LIBUSB_TRANSFER_OVERFLOW | LIBUSB_TRANSFER_STALL => {
                    slot.account_failed(acceptance)
                }
                LIBUSB_TRANSFER_NO_DEVICE => {
                    device_lost = true;
                    Err("USB DAC disconnected".to_string())
                }
                LIBUSB_TRANSFER_CANCELLED => Err("isochronous transfer cancelled".to_string()),
                other => Err(format!(
                    "isochronous transfer returned status {} ({})",
                    other,
                    iso_transfer_status_label(other)
                )),
            };
            slot.mark_completed();

            let completion_stats = match transfer_result {
                Ok(stats) => stats,
                Err(error) => {
                    fatal_error = Some(format!(
                        "USB direct transfer failed: {}; sample_rate={} channels={} \
                         subslot_bytes={} bit_resolution={} service_interval_us={} interface={} \
                         alt={} endpoint=0x{:02x} speed={:?} sync={}",
                        error,
                        playback_format.sample_rate,
                        channels,
                        slot_bytes,
                        candidate.bit_resolution,
                        candidate.service_interval_us,
                        candidate.interface_number,
                        candidate.alt_setting,
                        candidate.endpoint_address,
                        candidate.usb_speed,
                        sync_type_label(candidate.sync_type),
                    ));
                    break;
                }
            };

            if lock_gate.pending() {
                let accepted = completed_held
                    && status == LIBUSB_TRANSFER_COMPLETED
                    && completion_stats == CompletionStats::default()
                    && !slot.packet_sizes.is_empty()
                    && slot.packet_sizes.iter().any(|&bytes| bytes > 0)
                    && slot
                        .packet_sizes
                        .iter()
                        .all(|bytes| bytes % bytes_per_frame == 0);
                let service_us = (slot.packet_sizes.len() as u64)
                    .saturating_mul(u64::from(candidate.service_interval_us));
                let sample_frames = slot
                    .packet_sizes
                    .iter()
                    .map(|bytes| (bytes / bytes_per_frame) as u64)
                    .sum();
                lock_gate.observe(accepted, service_us, sample_frames);
            }

            if capture_uses_implicit_feedforward
                && qualifies_implicit_feedforward_completion(
                    status,
                    &completion_stats,
                    &slot.packet_sizes,
                    bytes_per_frame,
                    queued_frame_count,
                )
            {
                // Slot iteration is not callback order. Publish the freshest
                // accepted timestamp once, without substituting wall time.
                latest_playback_completion = Some(
                    latest_playback_completion
                        .map_or(completed_at, |previous: Instant| previous.max(completed_at)),
                );
            }

            let urb_loss = UrbLoss::from_completion(&completion_stats, timed_out, ring_frame_bytes)
                .with_held(completed_held)
                .with_transport_failure(transfer_failed);
            if urb_loss.lost_frames > 0 && callback_retirement_is_late(callback_age_us) {
                runtime_stats
                    .callback_retirement_loss_over_10ms
                    .fetch_add(1, Ordering::Relaxed);
            }
            if urb_loss.lost_frames > 0 {
                batch_lossy_completions = batch_lossy_completions.saturating_add(1);
            }
            let verdict = loss_tracker.record_at(
                queued_frame_count,
                urb_loss,
                stream_started_at
                    .elapsed()
                    .as_millis()
                    .min(u128::from(u64::MAX)) as u64,
            );
            if verdict.lossy || urb_loss.short_packets > 0 || urb_loss.zero_packets > 0 {
                publish_transport_loss(&runtime_stats, &loss_tracker);
            }
            if urb_loss.lost_frames > 0 {
                shared
                    .events
                    .emit_stream(crate::events::DacEvent::LostFrames {
                        frames: urb_loss.lost_frames,
                    });
                shared.note_bit_perfect();
            }

            let now_ms = stream_started_at
                .elapsed()
                .as_millis()
                .min(u128::from(u64::MAX)) as u64;
            if timed_out {
                log_warn!(
                    "[USB] ISO transfer timed out; its {} is lost and not re-sent \
                     (consecutiveLossyUrbs={}, dataUrbTimeouts={}, queueDepth={}, \
                     urbLostFrames={}/{}, lostFrames={}, heldLostFrames={})",
                    if completed_held {
                        "held silence"
                    } else {
                        "audio"
                    },
                    loss_tracker.consecutive_lossy_urbs(),
                    loss_tracker.data_urb_timeouts(),
                    active_slots,
                    urb_loss.lost_frames,
                    queued_frame_count,
                    loss_tracker.lost_frames(),
                    loss_tracker.held_lost_frames(),
                );
            } else if urb_loss.short_packets > 0 || urb_loss.zero_packets > 0 {
                // First occurrences plus a bounded periodic summary; neither
                // kind of line may kill the stream on its own.
                if verdict.lossy {
                    if loss_log_gate.admit(now_ms) {
                        log_warn!(
                            "[USB] ISO transfer lost {}: urbLostFrames={}/{} lostFrames={} \
                             shortPackets={} zeroPackets={} consecutiveLossyUrbs={} \
                             lastShort={} lastZero={} descriptorRewrites={} legal={}/{} bytes \
                             frame={}B",
                            if completed_held {
                                "held silence"
                            } else {
                                "audio"
                            },
                            urb_loss.lost_frames,
                            queued_frame_count,
                            loss_tracker.lost_frames(),
                            loss_tracker.short_packets(),
                            loss_tracker.zero_packets(),
                            loss_tracker.consecutive_lossy_urbs(),
                            completion_stats.short_packets,
                            completion_stats.zero_packets,
                            completion_stats.descriptor_rewrites,
                            acceptance.legal_sizes()[0],
                            acceptance.legal_sizes()[1],
                            acceptance.bytes_per_frame(),
                        );
                    }
                } else if repacketised_log_gate.admit(now_ms) {
                    log_warn!(
                        "[USB] ISO packets repacketised without loss: shortPackets={} \
                         lastShort={} descriptorRewrites={} legal={}/{} bytes frame={}B",
                        loss_tracker.short_packets(),
                        completion_stats.short_packets,
                        completion_stats.descriptor_rewrites,
                        acceptance.legal_sizes()[0],
                        acceptance.legal_sizes()[1],
                        acceptance.bytes_per_frame(),
                    );
                }
            }

            if verdict.counts_as_successful_transfer() {
                successful_transfers = successful_transfers.saturating_add(1);
            }

            let completed_transfers = runtime_stats
                .completed_transfers
                .fetch_add(1, Ordering::Relaxed)
                .saturating_add(1);
            runtime_stats
                .consumer_frames
                .fetch_add(verdict.consumed_frames, Ordering::Relaxed);
            // Music the DAC took from this transfer. A transfer that carried
            // held silence has no music, padding and lost frames are not
            // counted, and one filled before a flush belongs to the old epoch.
            // The slot is resubmitted with a fresh payload, so a timed-out
            // transfer is counted here once and never again.
            account_completed_transfer(
                &runtime_stats,
                &mut played_music,
                completed_epoch,
                queued_frame_count,
                completed_music_frames,
                urb_loss.lost_frames,
            );

            if let Some(limit) = verdict.fatal {
                fatal_error = Some(format!(
                    "USB direct transfer failed: {}; lost_frames={} short_packets={} \
                     zero_packets={} data_urb_timeouts={}; sample_rate={} channels={} \
                     subslot_bytes={} bit_resolution={} service_interval_us={} interface={} \
                     alt={} endpoint=0x{:02x} speed={:?} sync={}",
                    limit,
                    loss_tracker.lost_frames(),
                    loss_tracker.short_packets(),
                    loss_tracker.zero_packets(),
                    loss_tracker.data_urb_timeouts(),
                    playback_format.sample_rate,
                    channels,
                    slot_bytes,
                    candidate.bit_resolution,
                    candidate.service_interval_us,
                    candidate.interface_number,
                    candidate.alt_setting,
                    candidate.endpoint_address,
                    candidate.usb_speed,
                    sync_type_label(candidate.sync_type),
                ));
                break;
            }

            let mut submit_gap_us = 0u64;
            if fatal_error.is_none()
                && !usb_stop_requested(&stop)
                && implicit.is_none()
                && !dop_rewind.holds_refills()
                && active_slots < adaptive_queue.slots
            {
                match submit_next_transfer(
                    slot,
                    handle,
                    &mut scheduler,
                    &pcm_buffer,
                    &runtime_stats,
                    &candidate,
                    slot_bytes,
                    channels,
                    bytes_per_frame,
                    playback_format,
                    dsd_big_endian,
                    dsd_bit_reverse,
                    batch_lock_pending,
                    &mut logged_transfer_preview,
                    &mut logged_usb_encode_format,
                    &mut underrun_count,
                    &shared,
                    &mut was_underrun,
                    &mut loss_tracker,
                    stream_started_at,
                    &stop,
                ) {
                    Ok(true) => {
                        submit_gap_us =
                            completed_at.elapsed().as_micros().min(u128::from(u64::MAX)) as u64;
                        active_slots = active_slots.saturating_add(1);
                        runtime_stats
                            .transfer_queue_depth
                            .store(active_slots, Ordering::Relaxed);
                    }
                    Ok(false) => {}
                    Err(error) => {
                        fatal_error = Some(error);
                        break;
                    }
                }
            }

            update_transfer_timing_stats(
                &runtime_stats,
                turnaround_us,
                submit_gap_us,
                stream_started_at,
            );

            if completed_transfers % USB_TIMING_LOG_INTERVAL == 0 {
                let effective_consumer_rate_hz = runtime_stats
                    .effective_consumer_rate_milli_hz
                    .load(Ordering::Relaxed)
                    as f64
                    / 1_000.0;
                let last_feedback_ms = runtime_stats
                    .feedback_last_report_ms
                    .load(Ordering::Relaxed);
                let feedback_age_ms = if last_feedback_ms == u64::MAX {
                    -1
                } else {
                    (runtime_stats.started_at.elapsed().as_millis() as u64)
                        .saturating_sub(last_feedback_ms) as i64
                };
                let feedback_rate_hz =
                    runtime_stats.feedback_rate_milli_hz.load(Ordering::Relaxed) as f64 / 1000.0;
                dev_eprintln!(
                    "[USB-TIMING] completed={} queueDepth={} minQueueDepth={} configuredQueueDepth={} effectiveRateHz={:.3} lastTurnaroundUs={} maxTurnaroundUs={} lastSubmitGapUs={} maxSubmitGapUs={} feedbackActive={} reports={} timeouts={} errors={} rejected={} feedbackAgeMs={} feedbackRateHz={:.2} lostFrames={} shortPackets={} zeroPackets={} dataUrbTimeouts={} transportLoss={} playedMusicFrames={} outputLatencyMs={:.1}",
                    completed_transfers,
                    runtime_stats.transfer_queue_depth.load(Ordering::Relaxed),
                    min_active_slots,
                    transfer_slot_count,
                    effective_consumer_rate_hz,
                    runtime_stats.last_transfer_turnaround_us.load(Ordering::Relaxed),
                    runtime_stats.max_transfer_turnaround_us.load(Ordering::Relaxed),
                    runtime_stats.last_submit_gap_us.load(Ordering::Relaxed),
                    runtime_stats.max_submit_gap_us.load(Ordering::Relaxed),
                    runtime_stats.feedback_locked.load(Ordering::Acquire),
                    runtime_stats.feedback_reports.load(Ordering::Relaxed),
                    runtime_stats.feedback_timeouts.load(Ordering::Relaxed),
                    runtime_stats.feedback_errors.load(Ordering::Relaxed),
                    runtime_stats.feedback_rejected.load(Ordering::Relaxed),
                    feedback_age_ms,
                    feedback_rate_hz,
                    runtime_stats.lost_frames.load(Ordering::Relaxed),
                    runtime_stats.short_packets.load(Ordering::Relaxed),
                    runtime_stats.zero_packets.load(Ordering::Relaxed),
                    runtime_stats.data_urb_timeouts.load(Ordering::Relaxed),
                    runtime_stats.transport_loss_latched(),
                    runtime_stats.played_music_frames.load(Ordering::Relaxed),
                    runtime_stats.output_latency_ms(),
                );
            }

            if successful_transfers >= geometry.stable_transfers {
                // A stream that has lost audio never asserts stability again.
                if !batch_lock_pending
                    && !lock_gate.pending()
                    && !completed_underrun
                    && !loss_tracker.is_latched()
                    && ((implicit.is_none() && feedback_transfers.is_none())
                        || runtime_stats.feedback_locked.load(Ordering::Acquire))
                {
                    set_usb_stream_stable(true);
                    if !logged_usb_stabilized {
                        if feedback_transfers.is_none() && implicit.is_none() {
                            scheduler.lock_to_nominal_packet_timing();
                            log_info!(
                                "[USB] USB stream stabilized after {} isochronous transfers (nominal packet timing locked)",
                                successful_transfers
                            );
                        } else {
                            log_info!(
                                "[USB] USB stream stabilized after {} transfers (feedback-driven packet timing active, reports={}, timeouts={})",
                                successful_transfers,
                                runtime_stats.feedback_reports.load(Ordering::Relaxed),
                                runtime_stats.feedback_timeouts.load(Ordering::Relaxed),
                            );
                        }
                        logged_usb_stabilized = true;
                    }
                } else {
                    set_usb_stream_stable(false);
                }
            } else {
                set_usb_stream_stable(false);
            }
        }
        if adaptive_queue.observe(
            stream_started_at.elapsed().as_millis() as u64,
            batch_lossy_completions,
        ) {
            runtime_stats
                .adaptive_queue_changes
                .fetch_add(1, Ordering::Relaxed);
            runtime_stats
                .adaptive_queue_slots
                .store(adaptive_queue.slots as u64, Ordering::Relaxed);
            runtime_stats.adaptive_queue_us.store(
                adaptive_queue.slots as u64 * geometry.transfer_us(),
                Ordering::Relaxed,
            );
            log_info!(
                "[USB] Adaptive queue: {} active slots, {} us coverage (packet cap {})",
                adaptive_queue.slots,
                adaptive_queue.slots as u64 * geometry.transfer_us(),
                crate::iso_packet_scheduler::PACKET_FLIGHT_LIMIT - 1
            );
        }
        if implicit.is_none()
            && fatal_error.is_none()
            && !usb_stop_requested(&stop)
            && !dop_rewind.holds_refills()
        {
            for slot in slots.iter_mut().filter(|slot| !slot.in_flight) {
                if active_slots >= adaptive_queue.slots {
                    break;
                }
                match submit_next_transfer(
                    slot,
                    handle,
                    &mut scheduler,
                    &pcm_buffer,
                    &runtime_stats,
                    &candidate,
                    slot_bytes,
                    channels,
                    bytes_per_frame,
                    playback_format,
                    dsd_big_endian,
                    dsd_bit_reverse,
                    batch_lock_pending,
                    &mut logged_transfer_preview,
                    &mut logged_usb_encode_format,
                    &mut underrun_count,
                    &shared,
                    &mut was_underrun,
                    &mut loss_tracker,
                    stream_started_at,
                    &stop,
                ) {
                    Ok(true) => active_slots += 1,
                    Ok(false) => (),
                    Err(error) => {
                        fatal_error = Some(error);
                        break;
                    }
                }
            }
            runtime_stats
                .transfer_queue_depth
                .store(active_slots, Ordering::Relaxed);
        }
        if let Some(deadline) = out_flush_deadline {
            if !slots
                .iter()
                .any(|slot| slot.in_flight && slot.cancelled_for_flush)
            {
                out_flush_deadline = None;
            } else if Instant::now() >= deadline {
                fatal_error =
                    Some("OUT flush cancellation acknowledgement deadline expired".into());
            }
        }
        if fatal_error.is_none() && !usb_stop_requested(&stop) {
            if let Some(engine) = implicit.as_mut() {
                let now = Instant::now();
                let deferred = implicit_queue_check_deferred(
                    rewind_batch,
                    &dop_rewind,
                    flush_batch,
                    flush_cancellations_outstanding(
                        slots
                            .iter()
                            .map(|slot| (slot.in_flight, slot.cancelled_for_flush)),
                    ),
                );
                if let Some(error) = implicit_out_queue_failure_this_batch(
                    deferred,
                    now,
                    engine.last_valid,
                    active_slots,
                    slots
                        .iter()
                        .filter(|slot| slot.in_flight)
                        .filter_map(|slot| slot.submitted_at),
                    &geometry,
                ) {
                    runtime_stats
                        .implicit_empty_bus
                        .fetch_add(1, Ordering::Relaxed);
                    implicit_feedback_fault = true;
                    fatal_error = Some(error.into());
                    break;
                }
                // DoP flush rewind outstanding: no marker phase to stamp yet.
                let refill_held = dop_rewind.holds_refills();
                for slot in slots
                    .iter_mut()
                    .filter(|slot| !slot.in_flight && !refill_held)
                {
                    if usb_stop_requested(&stop) {
                        break;
                    }
                    let promoting_bootstrap = bootstrap[slot.slot_index];
                    let Some(pattern) = engine.take_pattern(&runtime_stats) else {
                        if promoting_bootstrap {
                            implicit_feedback_fault = true;
                            fatal_error =
                                Some("PLAYBACK_FIRST promotion lost measured timing".into());
                        } else {
                            runtime_stats.implicit_waits.fetch_add(1, Ordering::Relaxed);
                        }
                        break;
                    };
                    scheduler.set_packet_pattern(pattern);
                    match submit_next_transfer(
                        slot,
                        handle,
                        &mut scheduler,
                        &pcm_buffer,
                        &runtime_stats,
                        &candidate,
                        slot_bytes,
                        channels,
                        bytes_per_frame,
                        playback_format,
                        dsd_big_endian,
                        dsd_bit_reverse,
                        batch_lock_pending || engine.pattern_is_silence(),
                        &mut logged_transfer_preview,
                        &mut logged_usb_encode_format,
                        &mut underrun_count,
                        &shared,
                        &mut was_underrun,
                        &mut loss_tracker,
                        stream_started_at,
                        &stop,
                    ) {
                        Ok(true) => {
                            active_slots += 1;
                            bootstrap[slot.slot_index] = false;
                        }
                        Ok(false) => {
                            if promoting_bootstrap {
                                implicit_feedback_fault = true;
                                fatal_error = Some("empty PLAYBACK_FIRST promotion".into());
                                break;
                            }
                        }
                        Err(error) => {
                            if promoting_bootstrap {
                                device_lost = matches!(
                                    classify_stream_failure(Some(&error), false, None),
                                    Some(Error::DeviceLost)
                                );
                                implicit_feedback_fault = true;
                            }
                            fatal_error = Some(error);
                            break;
                        }
                    }
                }
                runtime_stats
                    .transfer_queue_depth
                    .store(active_slots, Ordering::Relaxed);
            }
        }
        if fatal_error.is_none() && !usb_stop_requested(&stop) {
            if let Some(pool) = capture_pool
                .as_mut()
                .filter(|pool| pool.uses_implicit_feedforward())
            {
                // An absent OUT queue cannot clock an adaptive IN endpoint.
                // Fail the shared owner before pumping any further capture.
                let result = if active_slots == 0 {
                    Err(Error::Transfer(
                        "implicit feedforward observed an empty OUT bus queue".into(),
                    ))
                } else {
                    latest_playback_completion
                        .map_or(Ok(()), |at| pool.note_playback_completed(at))
                        .and_then(|()| pool.pump(handle, &stop))
                };
                if let Err(error) = result {
                    device_lost = error == Error::DeviceLost;
                    fatal_error = Some(error.to_string());
                    capture_failure = Some(error);
                }
            }
        }
        publish_inflight_music(&slots, &runtime_stats);
        shared.refresh_state();
        shared.note_bit_perfect();
    }

    publish_feedback_evidence(&runtime_stats, &mut feedback_counters, true);
    // Preserve diagnostic context in the shared duplex failure as well as the
    // output error log. Classify only after the final evidence is attached.
    if explicit_feedback_fault && !device_lost {
        if let (Some(error), Some(diagnostics)) = (
            fatal_error.as_mut(),
            *runtime_stats.explicit_feedback_diagnostics.lock(),
        ) {
            error.push_str(&format!(" | {diagnostics}"));
        }
    }
    let failure = classify_stream_failure(
        fatal_error.as_deref(),
        device_lost,
        capture_failure.or_else(|| capture.as_ref().and_then(|attachment| attachment.failure())),
    );
    device_lost = matches!(&failure, Some(Error::DeviceLost));
    if let Some(attachment) = capture.as_ref() {
        attachment.finish(failure.clone());
    }
    if let Some(error) = fatal_error {
        let was_locked = runtime_stats.feedback_locked.swap(false, Ordering::AcqRel);
        if feedback_health.is_some() {
            publish_feedback_counters(&runtime_stats, &feedback_counters);
        }
        if (explicit_feedback_fault || implicit_feedback_fault) && !device_lost {
            let was_stale = runtime_stats.feedback_stale.swap(true, Ordering::AcqRel);
            if was_locked || !was_stale {
                if let Some(trace) = &runtime_stats.feedback_trace {
                    trace.record(crate::FeedbackTraceEvent::Lock {
                        locked: false,
                        stale: true,
                    });
                }
            }
            if !feedback_stale_warned {
                shared
                    .events
                    .emit_stream(crate::events::DacEvent::FeedbackStale);
            }
            shared.note_bit_perfect();
        }
        if implicit_feedback_fault && !device_lost {
            if programmed_vendor_rate {
                set_clock_verification(true, true, false, None);
            }
            runtime_stats
                .feedback_errors
                .fetch_add(1, Ordering::Relaxed);
        }
        if let Some(trace) = &runtime_stats.feedback_trace {
            trace.fail(&error);
        }
        set_usb_stream_stable(false);
        set_last_error(Some(error.clone()));
        set_engine_state(EngineState::Error, Some(error.clone()));
        log_error!("{}", error);
        shared.fail(failure.expect("fatal output error has a shared failure classification"));
    }

    runtime_stats
        .feedback_locked
        .store(false, Ordering::Release);
    shared.note_bit_perfect();
    for slot in &mut slots {
        slot.cancel();
    }
    if let Some(pool) = capture_pool.as_mut() {
        pool.cancel();
    }
    if let Some(engine) = implicit.as_mut() {
        for slot in &mut engine.slots {
            slot.cancel();
        }
    }
    if let Some(transfers) = feedback_transfers.as_mut() {
        for slot in &mut transfers.slots {
            slot.cancel();
        }
    }
    drain_iso_transfer_slots(context, &mut slots);
    if let Some(pool) = capture_pool.as_mut() {
        pool.drain(context);
    }
    if let Some(engine) = implicit.as_mut() {
        drain_iso_transfer_slots(context, &mut engine.slots);
    }
    if let Some(transfers) = feedback_transfers.as_mut() {
        drain_feedback_transfer_slots(context, &mut transfers.slots);
    }
    runtime_stats
        .feedback_locked
        .store(false, Ordering::Release);

    drop(audio_status);
    drop(usb_owner);
    set_stream_active(false);
    set_runtime_stats(None);
    set_usb_stream_stable(false);
    if usb_stop_requested(&stop) {
        set_engine_state(EngineState::Idle, None);
    }
}

pub(super) fn log_stream_debug_preview(
    playback_format: PlaybackFormat,
    candidate: &IsoStreamCandidate,
    packet_bytes: &[usize],
    packet_samples: &[i32],
    transfer_buffer: &[u8],
) {
    let frames_per_packet: Vec<usize> = packet_bytes
        .iter()
        .map(|packet| packet / (candidate.subslot_size as usize * candidate.channels as usize))
        .collect();
    let sample_preview: Vec<i32> = packet_samples.iter().take(10).copied().collect();
    let byte_decoded_preview: Vec<i64> = transfer_buffer
        .chunks_exact(candidate.subslot_size as usize)
        .take(10)
        .map(|chunk| {
            let mut bytes = [0u8; 8];
            for (index, byte) in chunk.iter().take(bytes.len()).enumerate() {
                bytes[index] = *byte;
            }
            if candidate.subslot_size < 8 && chunk.last().copied().unwrap_or_default() & 0x80 != 0 {
                for byte in bytes.iter_mut().skip(candidate.subslot_size as usize) {
                    *byte = 0xff;
                }
            }
            i64::from_le_bytes(bytes)
        })
        .collect();
    let first_bytes_preview: Vec<String> = transfer_buffer
        .iter()
        .take(32)
        .map(|byte| format!("{:02x}", byte))
        .collect();

    dev_eprintln!(
        "[USB] Stream start engineOutput=f32@{}Hz transport={} {}-bit {}ch {}-byte-subslot interface={} alt={} endpoint=0x{:02x} sync={} usage={} refresh={} synchAddress=0x{:02x} endpointMaxPacket={} feedback={} packetSizes={:?} framesPerPacket={:?}",
        playback_format.sample_rate,
        format_tag_label(candidate.format_tag),
        candidate.bit_resolution,
        candidate.channels,
        candidate.subslot_size,
        candidate.interface_number,
        candidate.alt_setting,
        candidate.endpoint_address,
        sync_type_label(candidate.sync_type),
        usage_type_label(candidate.usage_type),
        candidate.refresh,
        candidate.synch_address,
        candidate.max_packet_bytes,
        candidate
            .feedback_endpoint
            .map(|feedback| format!(
                "0x{:02x}/{}@interval{}",
                feedback.address,
                transfer_type_label(feedback.transfer_type),
                feedback.interval,
            ))
            .unwrap_or_else(|| "none".to_string()),
        packet_bytes,
        frames_per_packet,
    );
    dev_eprintln!("[USB] PCM sample preview (i32): {:?}", sample_preview);
    dev_eprintln!(
        "[USB] byte-decoded preview (i32 from LE bytes): {:?}",
        byte_decoded_preview
    );
    dev_eprintln!("[USB] first 32 transfer bytes: {:?}", first_bytes_preview);
}

pub(super) fn panic_payload_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_string()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "unknown panic".to_string()
    }
}

/// Classify once before notifying either direction of the shared worker.
fn classify_stream_failure(
    message: Option<&str>,
    device_lost: bool,
    capture: Option<Error>,
) -> Option<Error> {
    if device_lost
        || message.is_some_and(|message| message.contains("disconnected"))
        || matches!(&capture, Some(Error::DeviceLost))
    {
        Some(Error::DeviceLost)
    } else {
        capture.or_else(|| message.map(|message| Error::Transfer(message.to_owned())))
    }
}

#[cfg(test)]
mod duplex_failure_tests {
    use super::*;
    #[test]
    fn darwin_submit_retries_other_once_and_never_retries_disconnect() {
        use libusb1_sys::constants::{LIBUSB_ERROR_NO_DEVICE, LIBUSB_ERROR_OTHER};

        assert!(retry_darwin_iso_submit(Some(LIBUSB_ERROR_OTHER), 1));
        assert!(!retry_darwin_iso_submit(Some(LIBUSB_ERROR_OTHER), 2));
        assert!(!retry_darwin_iso_submit(Some(LIBUSB_ERROR_NO_DEVICE), 1));
        assert!(!retry_darwin_iso_submit(None, 1));
    }

    #[test]
    fn classify_disconnect_before_notifying_playback_and_capture() {
        let failure = classify_stream_failure(
            Some("USB DAC disconnected (implicit feedback)"),
            false,
            None,
        );
        assert_eq!(failure, Some(Error::DeviceLost));
        let typed = Error::Transfer("capture packet geometry changed".into());
        assert_eq!(
            classify_stream_failure(Some(&typed.to_string()), false, Some(typed.clone())),
            Some(typed)
        );
        assert_eq!(
            classify_stream_failure(
                Some("capture completion failed"),
                false,
                Some(Error::DeviceLost)
            ),
            Some(Error::DeviceLost)
        );
        assert_eq!(classify_stream_failure(None, false, None), None);
    }
}

#[cfg(test)]
mod implicit_out_coverage_tests {
    use super::*;

    #[test]
    fn worker_timing_includes_pump_once_and_saturates() {
        assert_eq!(
            worker_gap_us(
                Duration::from_millis(70),
                Duration::from_millis(50),
                Duration::ZERO
            ),
            (70_000, 20_000)
        );
        assert_eq!(
            worker_gap_us(
                Duration::from_millis(10),
                Duration::from_millis(50),
                Duration::ZERO
            ),
            (10_000, 0)
        );
        assert_eq!(duration_us(Duration::from_secs(u64::MAX)), u64::MAX);
        assert_eq!(
            worker_gap_us(
                Duration::from_millis(1100),
                Duration::from_millis(50),
                Duration::from_millis(1000)
            ),
            (1_100_000, 50_000)
        );
        assert!(!callback_retirement_is_late(10_000));
        assert!(callback_retirement_is_late(10_001));
        assert_eq!(worker_gap_thresholds(10_000), (false, false));
        assert_eq!(worker_gap_thresholds(10_001), (true, false));
        assert_eq!(worker_gap_thresholds(50_000), (true, false));
        assert_eq!(worker_gap_thresholds(50_001), (true, true));
        assert_eq!(
            duration_us(Duration::from_millis(51).saturating_sub(Duration::from_millis(50))),
            1_000
        );
        assert_eq!(
            duration_us(Duration::from_millis(49).saturating_sub(Duration::from_millis(50))),
            0
        );
    }

    #[test]
    fn expired_existing_coverage_blocks_a_potential_new_submission() {
        let geometry = IsoQueueGeometry::for_stream(125, 8, 4);
        let now = Instant::now();
        let last_valid = now - Duration::from_micros(geometry.queued_us() + 1);
        let existing_submission = now - Duration::from_micros(geometry.transfer_us());
        let failure = implicit_out_queue_failure(
            now,
            last_valid,
            1,
            [existing_submission].into_iter(),
            &geometry,
        );
        assert_eq!(
            failure,
            Some("implicit_xrun: OUT continuity deadline expired")
        );
        // The old post-refill check would see this fresh timestamp and miss it.
        assert_eq!(
            implicit_out_queue_failure(
                now,
                last_valid,
                2,
                [existing_submission, now].into_iter(),
                &geometry
            ),
            None
        );
    }

    #[test]
    fn observed_empty_queue_fails_even_with_fresh_feedback_and_promotable_slots() {
        let geometry = IsoQueueGeometry::for_stream(125, 8, 4);
        let now = Instant::now();
        assert_eq!(
            implicit_out_queue_failure(now, now, 0, std::iter::empty(), &geometry),
            Some("implicit_xrun: empty OUT bus queue")
        );
    }

    #[test]
    fn healthy_existing_coverage_allows_refill_or_fifo_wait() {
        let geometry = IsoQueueGeometry::for_stream(125, 8, 4);
        let now = Instant::now();
        let stale = now - Duration::from_micros(geometry.queued_us() + 1);
        // Stale feedback alone does not fail while existing OUT coverage remains.
        assert_eq!(
            implicit_out_queue_failure(now, stale, 1, [now].into_iter(), &geometry),
            None
        );
        // The age threshold is strict; at its boundary the FIFO can still wait.
        let boundary = now - Duration::from_micros(geometry.queued_us());
        let exhausted = now - Duration::from_micros(geometry.transfer_us());
        assert_eq!(
            implicit_out_queue_failure(now, boundary, 1, [exhausted].into_iter(), &geometry),
            None
        );
    }

    #[test]
    fn stale_feedback_fails_at_one_service_interval_of_existing_coverage() {
        let geometry = IsoQueueGeometry::for_stream(125, 8, 4);
        let now = Instant::now();
        let stale = now - Duration::from_micros(geometry.queued_us() + 1);
        let submission = now - Duration::from_micros(geometry.transfer_us() - 125);
        assert!(
            implicit_out_queue_failure(now, stale, 1, [submission].into_iter(), &geometry)
                .is_some()
        );
        let submission = submission + Duration::from_micros(1);
        assert_eq!(
            implicit_out_queue_failure(now, stale, 1, [submission].into_iter(), &geometry),
            None
        );
    }
}

#[cfg(test)]
mod implicit_feedforward_completion_tests {
    use super::*;

    #[test]
    fn accepts_complete_integral_cadence_including_requested_empty_intervals() {
        // A low-rate cadence may deliberately request an empty service interval.
        assert!(qualifies_implicit_feedforward_completion(
            LIBUSB_TRANSFER_COMPLETED,
            &CompletionStats::default(),
            &[0, 4, 0, 4],
            4,
            2,
        ));
        assert!(!qualifies_implicit_feedforward_completion(
            LIBUSB_TRANSFER_COMPLETED,
            &CompletionStats::default(),
            &[0, 0],
            4,
            0,
        ));
        assert!(!qualifies_implicit_feedforward_completion(
            LIBUSB_TRANSFER_COMPLETED,
            &CompletionStats::default(),
            &[5, 3],
            4,
            2,
        ));
        assert!(!qualifies_implicit_feedforward_completion(
            LIBUSB_TRANSFER_COMPLETED,
            &CompletionStats::default(),
            &[4],
            0,
            1,
        ));
    }

    #[test]
    fn rejects_every_noncompleted_status_even_with_full_packet_accounting() {
        for status in [
            LIBUSB_TRANSFER_TIMED_OUT,
            LIBUSB_TRANSFER_CANCELLED,
            LIBUSB_TRANSFER_ERROR,
            LIBUSB_TRANSFER_NO_DEVICE,
            LIBUSB_TRANSFER_STALL,
            LIBUSB_TRANSFER_OVERFLOW,
        ] {
            assert!(!qualifies_implicit_feedforward_completion(
                status,
                &CompletionStats::default(),
                &[24, 24],
                4,
                12,
            ));
        }
    }

    #[test]
    fn rejects_loss_short_packets_and_lossless_repacketization() {
        for stats in [
            CompletionStats {
                short_packets: 1,
                ..CompletionStats::default()
            },
            CompletionStats {
                zero_packets: 1,
                ..CompletionStats::default()
            },
            CompletionStats {
                descriptor_rewrites: 1,
                ..CompletionStats::default()
            },
            CompletionStats {
                shortfall_frames: 1,
                ..CompletionStats::default()
            },
            CompletionStats {
                lost_bytes: 1,
                ..CompletionStats::default()
            },
        ] {
            assert!(!qualifies_implicit_feedforward_completion(
                LIBUSB_TRANSFER_COMPLETED,
                &stats,
                &[24, 24],
                4,
                12,
            ));
        }
    }
}

#[cfg(test)]
mod playback_first_tests {
    use super::*;
    #[test]
    fn nominal_bootstrap_is_wire_silence_without_application_accounting() {
        let geometry = IsoQueueGeometry::for_stream(125, 8, 4);
        let mut scheduler = IsoPacketScheduler::with_geometry(48_000, 24, 125, geometry);
        let payload = nominal_pcm_silence(&mut scheduler, 168, 24, 17, 0).unwrap();
        assert!(payload.packet_sizes.iter().all(|&n| n == 144));
        assert_eq!(
            payload.transfer_buffer.len(),
            payload.packet_sizes.iter().sum::<usize>()
        );
        assert!(payload.transfer_buffer.iter().all(|&byte| byte == 0));
        assert!(payload.packet_samples.is_empty());
        assert!(payload.held);
        assert!(!payload.underrun);
        assert_eq!(
            (payload.frame_count, payload.music_frames, payload.epoch),
            (0, 0, 17)
        );
    }
    #[test]
    fn unsigned8_bootstrap_is_the_encoders_0x80_silence() {
        // FMT-6: endpoint.c:1135-1136 sets silence_value 0x80 for U8 and
        // fills every silent packet with it (endpoint.c:309-310).
        let geometry = IsoQueueGeometry::for_stream(1_000, 8, 4);
        let mut scheduler = IsoPacketScheduler::with_geometry(48_000, 2, 1_000, geometry);
        let silence = bootstrap_silence_byte(FORMAT_TAG_PCM8);
        let payload = nominal_pcm_silence(&mut scheduler, 98, 2, 0, silence).unwrap();
        assert!(!payload.transfer_buffer.is_empty());
        assert!(payload.transfer_buffer.iter().all(|&byte| byte == 0x80));
        // The same byte the music encoder emits for a silent ring sample.
        let mut encoded = [0u8; 1];
        encode_unsigned8_slots(&[wire_silence_sample(DsdTransportMode::None)], &mut encoded)
            .unwrap();
        assert_eq!(encoded, [silence]);
        // Signed PCM keeps all-zero bytes.
        assert_eq!(bootstrap_silence_byte(FORMAT_TAG_PCM), 0);
    }
    #[test]
    fn roland_nominal_silence_preserves_44100_fractional_frame_cadence() {
        let geometry = IsoQueueGeometry::for_stream(125, 8, 4);
        for channels in [4, 10] {
            let stride = channels * 4;
            let mut scheduler = IsoPacketScheduler::with_geometry(44_100, stride, 125, geometry);
            // 8000 microframes represent exactly one second, independent of URB boundaries.
            let mut sizes = Vec::new();
            for _ in 0..8000 / geometry.packets_per_transfer {
                let payload =
                    nominal_pcm_silence(&mut scheduler, 7 * stride, stride, 0, 0).unwrap();
                assert!(payload.transfer_buffer.iter().all(|&byte| byte == 0));
                assert_eq!((payload.frame_count, payload.music_frames), (0, 0));
                sizes.extend(payload.packet_sizes);
            }
            assert!(sizes
                .iter()
                .all(|&size| size == 5 * stride || size == 6 * stride));
            assert_eq!(sizes.iter().sum::<usize>() / stride, 44_100);
        }
    }
    #[test]
    fn nominal_bootstrap_rejects_capacity_or_frame_mismatch() {
        let geometry = IsoQueueGeometry::for_stream(125, 8, 4);
        let mut scheduler = IsoPacketScheduler::with_geometry(48_000, 24, 125, geometry);
        assert!(nominal_pcm_silence(&mut scheduler, 143, 24, 0, 0).is_err());
        assert!(nominal_pcm_silence(&mut scheduler, 168, 25, 0, 0).is_err());
        assert!(nominal_pcm_silence(&mut scheduler, 168, 0, 0, 0).is_err());
    }
}
