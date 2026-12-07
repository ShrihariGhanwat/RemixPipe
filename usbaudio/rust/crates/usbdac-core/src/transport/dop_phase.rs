//! DoP marker phase across a flush that cancels transfers already on the bus.
//!
//! The ring stamps the `0x05`/`0xFA` marker when a transfer is prepared, one
//! marker per frame, alternating (`PcmRing::stamp_dop_markers`, as Linux does
//! at fill time in `references/linux/sound/usb/pcm.c:1446-1457`,
//! `fill_playback_urb_dsd_dop`). Linux never cancels queued URBs of a running
//! stream, so its phase never breaks. This library does
//! (`DacConfig::cancel_in_flight_on_flush`), and the frames of a cancelled
//! transfer never reach the DAC although they consumed marker phase. If they
//! were an odd number, the next frame on the bus would repeat the marker of
//! the last one played, and a DoP decoder drops out of DSD mode.
//!
//! This module keeps the phase continuous: each DoP transfer records the
//! phase of its first frame, its frame count and its place in submission
//! order ([`DopSpan`]). While a flush's cancellations are outstanding the
//! output loop submits nothing ([`DopFlushRewind::holds_refills`]); when the
//! last one has come back, the ring's phase is set to continue from the last
//! frame that actually reached the bus ([`phase_after_flush`]). A cancelled
//! transfer counts as not played at all, even if the controller had already
//! sent part of it. The state lives here so the flush and restart path can
//! change around it.

/// The marker phase of one prepared DoP transfer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct DopSpan {
    /// Submission order: a counter the ring advances once per stamped transfer.
    pub(super) sequence: u64,
    /// The first frame carries `0xFA` (else `0x05`).
    pub(super) first_is_fa: bool,
    /// Frames stamped, each advancing the phase once.
    pub(super) frames: usize,
}

impl DopSpan {
    /// Phase of the frame that follows this transfer.
    pub(super) fn next_is_fa(self) -> bool {
        self.first_is_fa ^ (self.frames % 2 == 1)
    }
}

/// Phase of the next frame to prepare, once the fate of every transfer of a
/// flush is known. `reached` are the transfers that played or will play (those
/// that completed before their cancellation took effect, and those still on the
/// bus that the flush left alone); `cancelled` never reached the DAC. `None`
/// when nothing was cancelled: the ring's own phase is right.
pub(super) fn phase_after_flush(reached: &[DopSpan], cancelled: &[DopSpan]) -> Option<bool> {
    let first_cancelled = cancelled.iter().min_by_key(|span| span.sequence)?;
    // The bus plays transfers in submission order. Whatever played before the
    // first cancelled transfer ends where that transfer began; a transfer
    // submitted after it that still played is the last on the bus, and the
    // next frame follows the phase it was stamped with.
    Some(
        reached
            .iter()
            .filter(|span| span.sequence > first_cancelled.sequence)
            .max_by_key(|span| span.sequence)
            .map_or(first_cancelled.first_is_fa, |last| last.next_is_fa()),
    )
}

/// One flush's DoP bookkeeping in the output loop.
#[derive(Debug, Default)]
pub(super) struct DopFlushRewind {
    /// Cancellation requested, not yet handed back: `(slot index, span)`.
    pending: Vec<(usize, DopSpan)>,
    reached: Vec<DopSpan>,
    cancelled: Vec<DopSpan>,
}

impl DopFlushRewind {
    /// Starts, or extends while one is outstanding, a rewind: `targets` are the
    /// transfers whose cancellation is being requested, `kept` the DoP
    /// transfers left on the bus. Transfers without a span (not DoP) are
    /// ignored.
    pub(super) fn begin(
        &mut self,
        targets: impl IntoIterator<Item = (usize, Option<DopSpan>)>,
        kept: impl IntoIterator<Item = Option<DopSpan>>,
    ) {
        for (slot_index, span) in targets {
            let Some(span) = span else { continue };
            if self.waits_for(slot_index) {
                continue;
            }
            // A transfer an earlier flush kept may be cut by this one.
            self.reached.retain(|kept| kept.sequence != span.sequence);
            self.pending.push((slot_index, span));
        }
        // A flush that cancels nothing leaves the ring's phase right: there is
        // nothing to rewind and nothing to remember.
        if self.pending.is_empty() {
            return;
        }
        for span in kept.into_iter().flatten() {
            let known = self
                .reached
                .iter()
                .any(|known| known.sequence == span.sequence)
                || self
                    .pending
                    .iter()
                    .any(|(_, pending)| pending.sequence == span.sequence);
            if !known {
                self.reached.push(span);
            }
        }
    }

    /// Spans held for the current rewind (outstanding and settled).
    #[cfg(test)]
    pub(super) fn tracked_spans(&self) -> usize {
        self.pending.len() + self.reached.len() + self.cancelled.len()
    }

    /// Taken once per event batch, after the flush handling and before the
    /// batch's completions are retired.
    pub(super) fn batch_window(&self) -> RewindBatch {
        RewindBatch {
            held_at_start: self.holds_refills(),
        }
    }

    /// No transfer may be prepared: its marker phase is not known yet.
    pub(super) fn holds_refills(&self) -> bool {
        !self.pending.is_empty()
    }

    /// Whether the transfer in `slot_index` is one this rewind waits for.
    pub(super) fn waits_for(&self, slot_index: usize) -> bool {
        self.pending.iter().any(|(index, _)| *index == slot_index)
    }

    /// The transfer in `slot_index` came back; `reached_bus` is false only
    /// for a completion classified `CancelledByFlush`. When it was the last
    /// one outstanding, returns the phase the ring must continue from.
    pub(super) fn resolve(&mut self, slot_index: usize, reached_bus: bool) -> Option<bool> {
        let position = self
            .pending
            .iter()
            .position(|(index, _)| *index == slot_index)?;
        let (_, span) = self.pending.swap_remove(position);
        if reached_bus {
            self.reached.push(span);
        } else {
            self.cancelled.push(span);
        }
        if !self.pending.is_empty() {
            return None;
        }
        let phase = phase_after_flush(&self.reached, &self.cancelled);
        self.reached.clear();
        self.cancelled.clear();
        phase
    }
}

/// One event batch's view of a rewind, for the implicit-feedback OUT queue
/// check. While a rewind holds refills, and in the batch that brings its last
/// cancelled transfer back, the OUT queue can be empty by design: every
/// transfer was cancelled and none was refilled yet. The check is then
/// deferred until the batch's implicit refill has run; a cancellation that
/// never returns still ends the stream through `FLUSH_CANCEL_TIMEOUT`, and
/// the next batch outside the rewind checks as before.
#[derive(Debug, Clone, Copy)]
pub(super) struct RewindBatch {
    held_at_start: bool,
}

impl RewindBatch {
    pub(super) fn defers_queue_check(self, rewind: &DopFlushRewind) -> bool {
        self.held_at_start || rewind.holds_refills()
    }
}

/// The transfers a DoP stream's flush cancels: `targets`, the shared rule
/// (`flush_cancel_targets`), plus, when that cancels anything, every in-flight
/// transfer filled after the flush that carries no music. Those carry held
/// silence stamped as if the cancelled frames would play; cancelled too, they
/// are prepared again with the rewound phase, and nothing audible is lost.
/// The output loop never fills new-epoch music before it has handled the
/// flush (`RuntimeStats::dop_handled_flush_epoch`, ISO2-3 / FMT2-4), so every
/// new-epoch transfer still on the bus here is held silence; one carrying
/// music would be left alone, and the phase would continue from it. Each
/// item is `(in_flight, epoch, music frames)`, as for `flush_cancel_targets`.
pub(super) fn with_held_dop_transfers(
    mut targets: Vec<usize>,
    current_epoch: u64,
    slots: impl IntoIterator<Item = (bool, u64, usize)>,
) -> Vec<usize> {
    if targets.is_empty() {
        return targets;
    }
    for (index, (in_flight, epoch, music_frames)) in slots.into_iter().enumerate() {
        if in_flight && epoch == current_epoch && music_frames == 0 && !targets.contains(&index) {
            targets.push(index);
        }
    }
    targets
}
