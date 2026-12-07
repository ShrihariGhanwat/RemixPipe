//! `QUIRK_FLAG_FORCE_IFACE_RESET`: alternate 0 and back around an OUT stop
//! and restart inside a stream.
//!
//! Linux documents the flag as "Force an interface reset whenever stopping &
//! restarting a stream (e.g. after xrun)" (`references/linux/sound/usb/usbaudio.h:215-217`).
//! When a flagged device's OUT endpoint stops, `snd_usb_endpoint_stop` marks
//! the interface for setup (`endpoint.c:1714-1719`), and the next prepare
//! deselects the alternate and selects it again before the URBs are
//! resubmitted (`snd_usb_endpoint_prepare`, `endpoint.c:1501-1533`), with
//! `QUIRK_FLAG_IFACE_DELAY`'s 50 ms after each SET_INTERFACE
//! (`endpoint_set_interface`, `endpoint.c:950-951`).
//!
//! Here the only stop and restart inside a stream is a flush that cancels the
//! transfers on the bus (`DacConfig::cancel_in_flight_on_flush`, the default
//! on seek and track change): a pause and an underrun keep the endpoint
//! running with silence, and every stream open already selects alternate 0
//! before the stream's alternate. On a flagged device such a flush cancels
//! every OUT transfer (the SET_INTERFACE would end them anyway) and the
//! explicit feedback IN transfers, waits until libusb has handed all of them
//! back, sends alternate 0 then the stream's alternate (each through the
//! common helper, so with the -EPROTO retry and `InterfaceDelayMs`, and, as at
//! open, a Valid Alternate Settings read before the stream's alternate where
//! the device advertises it, which Linux does not send), and only then
//! resubmits. Music of the new position already on the bus is cancelled too
//! and counted apart from loss ([`note_discarded_new_position_music`]).
//!
//! The clock is kept. Linux re-programs a UAC2/UAC3 clock only when its rate
//! changes (`init_sample_rate`, `endpoint.c:1439-1463`: `clock->need_setup` is
//! not set by the flag), so no clock request is sent. A UAC1 rate is a
//! property of the endpoint, which Linux sets again at every endpoint
//! configuration (`endpoint.c:1487-1491`, after the alternate at
//! `endpoint.c:1510-1517` for UAC1); the stream open here sets it after the
//! alternate too, so the reset repeats that SET_CUR, and its read-back when the
//! open proved the rate by one ([`Uac1RateReplay`]). An endpoint Pitch
//! Control the open enabled is enabled again first ([`PitchReplay`]), as
//! `snd_usb_endpoint_prepare` calls `snd_usb_init_pitch` at every endpoint
//! setup (`endpoint.c:1521`, CLK-8).
//!
//! The reset is applied only under `QuirkPolicy::SourceBacked`. Under the
//! default policy a flagged row keeps the bus running at every flush instead
//! (LIFE2-1, `Settings::interface_reset_tier`): the endpoint never stops, so
//! no restart goes without the reset Linux sends, and no request is added.
//!
//! A stream that cannot be restarted in place this way keeps the bus running
//! on a flagged device instead of stopping it: implicit feedback (the OUT
//! pacing comes from IN transfers the reset would end), a duplex capture, a
//! playback-first bootstrap and a vendor PCM profile, which have their own
//! activation sequences. Then nothing stops, so there is nothing to reset;
//! the old position plays out, as with `cancel_in_flight_on_flush = false`.

pub(super) use super::endpoint_pitch::{PitchIo, PitchRequest};
use super::stream_open::{rate_gate, ClockEvidence, ClockGate};
use super::RuntimeStats;
pub(crate) use crate::settings::InterfaceResetTier;
use log::warn as log_warn;

/// What the output thread does with the transfers on the bus at a flush.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FlushRestart {
    /// `cancel_in_flight_on_flush` is off: the queue plays out.
    PlayOut,
    /// Cancel the transfers of the old position; the interface is untouched.
    CancelStale,
    /// Flagged device: cancel everything on the bus, reset the interface,
    /// then resubmit.
    ResetInterface,
    /// Flagged device whose stream cannot restart in place: the queue plays
    /// out rather than stopping without the reset.
    PlayOutWithoutReset,
}

/// Decided once per stream. `tier`: how the device's `FORCE_IFACE_RESET` row
/// applies; `restartable`: the stream can be restarted in place (see the
/// module).
pub(super) fn flush_restart(
    cancel_on_flush: bool,
    tier: InterfaceResetTier,
    restartable: bool,
) -> FlushRestart {
    match (cancel_on_flush, tier, restartable) {
        (false, _, _) => FlushRestart::PlayOut,
        (true, InterfaceResetTier::Off, _) => FlushRestart::CancelStale,
        // LIFE2-1: the default tier of a flagged row never stops the endpoint
        // (`Settings::interface_reset_tier`).
        (true, InterfaceResetTier::PlayOut, _) => FlushRestart::PlayOutWithoutReset,
        (true, InterfaceResetTier::Reset, true) => FlushRestart::ResetInterface,
        (true, InterfaceResetTier::Reset, false) => FlushRestart::PlayOutWithoutReset,
    }
}

/// The transfers an interface-reset flush cancels: none when the shared rule
/// (`flush_cancel_targets`) finds nothing of the old position to cut (then
/// nothing stops), otherwise every transfer in flight. `in_flight` is one
/// item per slot.
pub(super) fn reset_targets(
    stale: &[usize],
    in_flight: impl IntoIterator<Item = bool>,
) -> Vec<usize> {
    if stale.is_empty() {
        return Vec::new();
    }
    in_flight
        .into_iter()
        .enumerate()
        .filter(|(_, in_flight)| *in_flight)
        .map(|(index, _)| index)
        .collect()
}

/// Records a transfer the flush cancelled (`CancelledByFlush`): when it was
/// filled after the flush (`queued_epoch` is the current flush epoch), its
/// music belonged to the new position and never played. Only the interface
/// reset cancels such a transfer ([`reset_targets`]); the ordinary flush
/// leaves the new epoch alone. Its music frames go to the diagnostic
/// `flush_discarded_new_music_frames`, never to the lost-frame or underrun
/// counters (it is not transport loss and must not latch stability or
/// bit-perfect). Returns the frames added.
pub(super) fn note_discarded_new_position_music(
    stats: &RuntimeStats,
    current_epoch: u64,
    queued_epoch: u64,
    music_frames: usize,
) -> u64 {
    if queued_epoch != current_epoch || music_frames == 0 {
        return 0;
    }
    let frames = music_frames as u64;
    stats
        .flush_discarded_new_music_frames
        .fetch_add(frames, std::sync::atomic::Ordering::Relaxed);
    frames
}

/// A UAC1 endpoint rate the stream open set after the alternate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Uac1RateReplay {
    pub(super) endpoint: u8,
    pub(super) rate: u32,
    /// The open proved the rate by an exact read-back: read it again.
    pub(super) read_back: bool,
}

/// An endpoint Pitch Control the stream open enabled (CLK-8).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct PitchReplay {
    pub(super) endpoint: u8,
    pub(super) request: PitchRequest,
}

/// What the reset sends, fixed when the stream opens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct InterfaceResetPlan {
    pub(super) interface: u8,
    pub(super) alternate: u8,
    pub(super) uac1_rate: Option<Uac1RateReplay>,
    pub(super) pitch: Option<PitchReplay>,
}

/// The requests of a reset, apart from libusb so the host tests can record
/// them. [`PitchIo`] sends the Pitch Control request.
pub(super) trait InterfaceResetBus: PitchIo {
    /// SET_INTERFACE through the common helper (retry, interface delay).
    fn set_interface(&mut self, interface: u8, alternate: u8) -> Result<(), String>;
    /// UAC1 endpoint SAMPLING_FREQ_CONTROL SET_CUR.
    fn set_uac1_rate(&mut self, interface: u8, endpoint: u8, rate: u32) -> Result<(), String>;
    /// UAC1 endpoint SAMPLING_FREQ_CONTROL GET_CUR.
    fn get_uac1_rate(&mut self, interface: u8, endpoint: u8) -> Result<u32, String>;
}

/// How a reset ended when it did not fail.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum ResetOutcome {
    /// The interface is back on the stream's alternate, any rate as before.
    Restored,
    /// Back on the alternate, but the UAC1 rate the open proved could not be
    /// read again ([`admit_unverified_after_reset`] decides whether the
    /// stream may continue unverified).
    RateUnverified(LostRateProof),
}

/// The UAC1 rate evidence a reset left: what the open's clock gate sees.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct LostRateProof {
    pub(super) reason: String,
    /// The replayed SET_CUR was acknowledged.
    pub(super) set_succeeded: bool,
    /// The read-back: `None` when it failed, `Some(0)` for a zero rate.
    pub(super) reported: Option<u32>,
}

/// Alternate 0, the stream's alternate, then a UAC1 rate replay. A failed
/// SET_INTERFACE, a gone device, and a UAC1 read-back of another positive
/// rate end the stream.
pub(super) fn reset_interface(
    plan: &InterfaceResetPlan,
    bus: &mut impl InterfaceResetBus,
) -> Result<ResetOutcome, String> {
    bus.set_interface(plan.interface, 0).map_err(|error| {
        format!(
            "interface reset: alt 0 on interface {}: {error}",
            plan.interface
        )
    })?;
    bus.set_interface(plan.interface, plan.alternate)
        .map_err(|error| {
            format!(
                "interface reset: alt {} on interface {}: {error}",
                plan.alternate, plan.interface
            )
        })?;
    if let Some(pitch) = plan.pitch {
        // As at open: a refused UAC1 request fails the reset, as Linux fails
        // the prepare (endpoint.c:1521-1523); a refused UAC2 one is logged.
        super::endpoint_pitch::enable(bus, pitch.endpoint, pitch.request).map_err(|error| {
            match error {
                crate::error::Error::DeviceLost => format!(
                    "interface reset: Pitch Control on endpoint 0x{:02x}: no device",
                    pitch.endpoint
                ),
                other => format!("interface reset: {}", other.message()),
            }
        })?;
    }
    let Some(replay) = plan.uac1_rate else {
        return Ok(ResetOutcome::Restored);
    };
    // As at open, a stalled SET is not fatal by itself: the read-back says
    // whether the endpoint runs the rate.
    let set_result = bus.set_uac1_rate(plan.interface, replay.endpoint, replay.rate);
    if let Err(error) = &set_result {
        if crate::error::is_device_gone(error) {
            return Err(format!("interface reset: UAC1 rate: {error}"));
        }
        log_warn!(
            "[USB] interface reset: UAC1 endpoint 0x{:02x} SET_CUR {} Hz failed: {error}",
            replay.endpoint,
            replay.rate
        );
    }
    let set_succeeded = set_result.is_ok();
    if !replay.read_back {
        // The open admitted this rate on an acknowledged SET alone, so a
        // failed replay leaves no rate evidence. Linux fails the prepare on
        // it (references/linux/sound/usb/clock.c:485-492); hand it to the
        // open's gate, which refuses a failed SET with no proof (LIFE2-2).
        if let Err(error) = set_result {
            return Ok(ResetOutcome::RateUnverified(LostRateProof {
                reason: format!(
                    "UAC1 rate SET_CUR failed after the interface reset and the open had no read-back proof: {error}"
                ),
                set_succeeded: false,
                reported: None,
            }));
        }
        return Ok(ResetOutcome::Restored);
    }
    match bus.get_uac1_rate(plan.interface, replay.endpoint) {
        Ok(rate) if rate == replay.rate => Ok(ResetOutcome::Restored),
        Ok(rate) if rate > 0 => Err(format!(
            "interface reset: UAC1 endpoint 0x{:02x} reads back {rate} Hz, not {} Hz",
            replay.endpoint, replay.rate
        )),
        Ok(rate) => Ok(ResetOutcome::RateUnverified(LostRateProof {
            reason: "UAC1 rate read back as 0 Hz after the interface reset".into(),
            set_succeeded,
            reported: Some(rate),
        })),
        Err(error) if crate::error::is_device_gone(&error) => {
            Err(format!("interface reset: UAC1 rate: {error}"))
        }
        Err(error) => Ok(ResetOutcome::RateUnverified(LostRateProof {
            reason: format!("UAC1 rate read-back failed after the interface reset: {error}"),
            set_succeeded,
            reported: None,
        })),
    }
}

/// A reset whose UAC1 rate can no longer be read back may continue only in
/// the unverified-rate tier the open would admit it to: the same gate
/// (`stream_open::rate_gate`) decides, on the evidence the replay left. It
/// refuses DSD and DoP, a failed SET with no proof, and every stream of a
/// device with `Quirk::RequireVerifiedRate`. Under
/// `DacConfig::require_verified_rate` (the default) it admits an acknowledged
/// SET only where `Settings::allow_unusable_clock_readback` does:
/// `Quirk::SkipClockValidation`, `ClockReadbackPolicy::AllowUnusableAfterSuccessfulSet`
/// or the UAC1 `GET_SAMPLE_RATE` rule (`Quirk::SkipSampleRateReadback`); with
/// it off, every acknowledged PCM SET.
pub(super) fn admit_unverified_after_reset(
    proof: &LostRateProof,
    requested: u32,
    dsd: bool,
) -> Result<(), String> {
    let evidence = ClockEvidence {
        is_uac1: true,
        clock_present: false,
        attempted: true,
        succeeded: proof.set_succeeded,
        verified: false,
        reported: proof.reported,
        requested,
        post_alt_mismatch: false,
        multiplied: false,
        pass_through: false,
        dsd,
    };
    match rate_gate(&evidence, false) {
        ClockGate::Refused => Err(format!(
            "{}; the open's clock gate refuses this stream without rate proof",
            proof.reason
        )),
        ClockGate::Unverified | ClockGate::Verified => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Request {
        SetInterface(u8, u8),
        SetRate(u8, u32),
        GetRate(u8),
        Pitch(u8, PitchRequest),
    }

    /// A fake device recording the reset's requests.
    #[derive(Default)]
    struct FakeDevice {
        requests: Vec<Request>,
        /// SET_INTERFACE to this alternate fails.
        fail_alternate: Option<u8>,
        set_rate_error: Option<String>,
        /// The UAC1 GET_CUR reply; `None` answers the rate last set.
        reported_rate: Option<Result<u32, String>>,
        rate: u32,
        pitch_error: Option<String>,
    }

    impl PitchIo for FakeDevice {
        fn set_pitch(&mut self, endpoint: u8, request: PitchRequest) -> Result<(), String> {
            self.requests.push(Request::Pitch(endpoint, request));
            self.pitch_error.clone().map_or(Ok(()), Err)
        }
    }

    impl InterfaceResetBus for FakeDevice {
        fn set_interface(&mut self, interface: u8, alternate: u8) -> Result<(), String> {
            self.requests
                .push(Request::SetInterface(interface, alternate));
            if self.fail_alternate == Some(alternate) {
                return Err("No such device (os error 19)".into());
            }
            Ok(())
        }

        fn set_uac1_rate(&mut self, _interface: u8, endpoint: u8, rate: u32) -> Result<(), String> {
            self.requests.push(Request::SetRate(endpoint, rate));
            if let Some(error) = self.set_rate_error.clone() {
                return Err(error);
            }
            self.rate = rate;
            Ok(())
        }

        fn get_uac1_rate(&mut self, _interface: u8, endpoint: u8) -> Result<u32, String> {
            self.requests.push(Request::GetRate(endpoint));
            self.reported_rate.clone().unwrap_or(Ok(self.rate))
        }
    }

    fn uac2_plan() -> InterfaceResetPlan {
        InterfaceResetPlan {
            interface: 1,
            alternate: 2,
            uac1_rate: None,
            pitch: None,
        }
    }

    fn uac1_plan(read_back: bool) -> InterfaceResetPlan {
        InterfaceResetPlan {
            interface: 1,
            alternate: 1,
            uac1_rate: Some(Uac1RateReplay {
                endpoint: 0x01,
                rate: 48_000,
                read_back,
            }),
            pitch: None,
        }
    }

    // CLK-8: snd_usb_endpoint_prepare enables pitch at every endpoint setup
    // (endpoint.c:1521), after a UAC1 alternate and before its rate.
    #[test]
    fn an_enabled_pitch_control_is_enabled_again_after_the_alternate() {
        let mut device = FakeDevice::default();
        let plan = InterfaceResetPlan {
            pitch: Some(PitchReplay {
                endpoint: 0x01,
                request: PitchRequest::Uac1,
            }),
            ..uac1_plan(true)
        };
        assert_eq!(
            reset_interface(&plan, &mut device),
            Ok(ResetOutcome::Restored)
        );
        assert_eq!(
            device.requests,
            [
                Request::SetInterface(1, 0),
                Request::SetInterface(1, 1),
                Request::Pitch(0x01, PitchRequest::Uac1),
                Request::SetRate(0x01, 48_000),
                Request::GetRate(0x01),
            ]
        );
        // A refused UAC1 request fails the reset, as at open.
        let mut refused = FakeDevice {
            pitch_error: Some("pitch SET_CUR: Pipe error".into()),
            ..Default::default()
        };
        let error = reset_interface(&plan, &mut refused).unwrap_err();
        assert!(error.contains("Pitch Control"), "{error}");
        assert!(!crate::error::is_device_gone(&error));
        assert_eq!(
            refused.requests.last(),
            Some(&Request::Pitch(0x01, PitchRequest::Uac1))
        );
        // A refused UAC2 request is logged and the reset continues.
        let mut stalled = FakeDevice {
            pitch_error: Some("pitch SET_CUR: Pipe error".into()),
            ..Default::default()
        };
        let uac2 = InterfaceResetPlan {
            pitch: Some(PitchReplay {
                endpoint: 0x02,
                request: PitchRequest::Uac2,
            }),
            ..uac2_plan()
        };
        assert_eq!(
            reset_interface(&uac2, &mut stalled),
            Ok(ResetOutcome::Restored)
        );
        assert_eq!(
            stalled.requests.last(),
            Some(&Request::Pitch(0x02, PitchRequest::Uac2))
        );
        // A gone device ends the stream.
        let mut gone = FakeDevice {
            pitch_error: Some("pitch SET_CUR: no device".into()),
            ..Default::default()
        };
        assert!(crate::error::is_device_gone(
            &reset_interface(&uac2, &mut gone).unwrap_err()
        ));
    }

    /// The requests one flush sends, as the output loop decides them.
    fn flush(
        cancel_on_flush: bool,
        flagged: bool,
        restartable: bool,
    ) -> (FlushRestart, Vec<Request>) {
        let tier = if flagged {
            InterfaceResetTier::Reset
        } else {
            InterfaceResetTier::Off
        };
        flush_at(cancel_on_flush, tier, restartable)
    }

    fn flush_at(
        cancel_on_flush: bool,
        tier: InterfaceResetTier,
        restartable: bool,
    ) -> (FlushRestart, Vec<Request>) {
        let mut device = FakeDevice::default();
        let restart = flush_restart(cancel_on_flush, tier, restartable);
        if restart == FlushRestart::ResetInterface {
            assert_eq!(
                reset_interface(&uac2_plan(), &mut device),
                Ok(ResetOutcome::Restored)
            );
        }
        (restart, device.requests)
    }

    // endpoint.c:1714-1719 then 1501-1533: stop marks the OUT interface for
    // setup; the restart sends alt 0, then alt N, and no clock request.
    #[test]
    fn a_flush_on_a_flagged_device_sends_alt_zero_then_the_stream_alternate() {
        assert_eq!(
            flush(true, true, true),
            (
                FlushRestart::ResetInterface,
                vec![Request::SetInterface(1, 0), Request::SetInterface(1, 2)]
            )
        );
    }

    #[test]
    fn an_unflagged_device_keeps_its_interface_across_a_flush() {
        assert_eq!(
            flush(true, false, true),
            (FlushRestart::CancelStale, vec![])
        );
        assert_eq!(
            flush(true, false, false),
            (FlushRestart::CancelStale, vec![])
        );
    }

    #[test]
    fn without_cancelling_nothing_stops_so_nothing_is_reset() {
        for (flagged, restartable) in [(true, true), (true, false), (false, true)] {
            assert_eq!(
                flush(false, flagged, restartable),
                (FlushRestart::PlayOut, vec![])
            );
        }
    }

    // LIFE2-1: under the default policy a FORCE_IFACE_RESET row never stops
    // the OUT endpoint at a flush, restartable or not, so no stop goes
    // unreset (usbaudio.h:215-217, endpoint.c:1714-1719) and no request is
    // sent. Without cancelling, nothing changes.
    #[test]
    fn a_default_tier_flagged_device_plays_its_queue_out_and_sends_nothing() {
        for restartable in [true, false] {
            assert_eq!(
                flush_at(true, InterfaceResetTier::PlayOut, restartable),
                (FlushRestart::PlayOutWithoutReset, vec![])
            );
            assert_eq!(
                flush_at(false, InterfaceResetTier::PlayOut, restartable),
                (FlushRestart::PlayOut, vec![])
            );
        }
    }

    #[test]
    fn a_flagged_stream_that_cannot_restart_in_place_is_never_stopped() {
        assert_eq!(
            flush(true, true, false),
            (FlushRestart::PlayOutWithoutReset, vec![])
        );
    }

    #[test]
    fn the_reset_stops_everything_on_the_bus_but_only_when_the_flush_cuts_something() {
        // (in flight) per slot: old music, old silence, idle, new silence, new music.
        let in_flight = [true, true, false, true, true];
        assert_eq!(reset_targets(&[0, 1], in_flight), vec![0, 1, 3, 4]);
        assert!(reset_targets(&[], in_flight).is_empty());
    }

    // UAC1: the rate is per endpoint, set after the alternate at every
    // configuration (endpoint.c:1487-1491, 1510-1517), as the open does.
    #[test]
    fn a_uac1_endpoint_rate_is_set_again_after_the_alternate() {
        let mut device = FakeDevice::default();
        assert_eq!(
            reset_interface(&uac1_plan(true), &mut device),
            Ok(ResetOutcome::Restored)
        );
        assert_eq!(
            device.requests,
            vec![
                Request::SetInterface(1, 0),
                Request::SetInterface(1, 1),
                Request::SetRate(0x01, 48_000),
                Request::GetRate(0x01),
            ]
        );
        let mut device = FakeDevice::default();
        reset_interface(&uac1_plan(false), &mut device).unwrap();
        assert_eq!(
            device.requests.last(),
            Some(&Request::SetRate(0x01, 48_000))
        );
    }

    #[test]
    fn a_uac1_rate_that_reads_back_differently_ends_the_stream() {
        let mut device = FakeDevice {
            reported_rate: Some(Ok(44_100)),
            ..Default::default()
        };
        assert!(reset_interface(&uac1_plan(true), &mut device).is_err());
    }

    #[test]
    fn a_uac1_rate_that_cannot_be_read_again_is_no_longer_verified() {
        for reply in [Err("Broken pipe (os error 32)".to_string()), Ok(0)] {
            let mut device = FakeDevice {
                reported_rate: Some(reply.clone()),
                ..Default::default()
            };
            assert!(
                matches!(
                    reset_interface(&uac1_plan(true), &mut device),
                    Ok(ResetOutcome::RateUnverified(_))
                ),
                "{reply:?}"
            );
        }
        // A stalled SET is reported by the read-back, as at open.
        let mut device = FakeDevice {
            set_rate_error: Some("Broken pipe (os error 32)".into()),
            reported_rate: Some(Ok(48_000)),
            ..Default::default()
        };
        assert_eq!(
            reset_interface(&uac1_plan(true), &mut device),
            Ok(ResetOutcome::Restored)
        );
    }

    // LIFE2-2: with no read-back proof from the open, a failed replayed SET
    // leaves no rate evidence at all. Linux fails the prepare on it
    // (references/linux/sound/usb/clock.c:485-492); the open's gate refuses
    // the same evidence (`attempted && !succeeded`), so the reset must hand
    // it to that gate instead of reporting the rate restored.
    #[test]
    fn a_failed_uac1_set_without_read_back_proof_is_not_restored() {
        let mut device = FakeDevice {
            set_rate_error: Some("Broken pipe (os error 32)".into()),
            ..Default::default()
        };
        let outcome = reset_interface(&uac1_plan(false), &mut device);
        let Ok(ResetOutcome::RateUnverified(proof)) = outcome else {
            panic!("a failed SET without proof was reported {outcome:?}");
        };
        assert!(!proof.set_succeeded && proof.reported.is_none());
        // No GET is sent: the open never had a read-back to repeat.
        assert_eq!(
            device.requests.last(),
            Some(&Request::SetRate(0x01, 48_000))
        );
        let relaxed = crate::DacConfig {
            require_verified_rate: false,
            ..crate::DacConfig::default()
        };
        with_config(relaxed, || {
            assert!(admit_unverified_after_reset(&proof, 48_000, false).is_err());
        });
        // An acknowledged SET without proof is restored as before.
        let mut device = FakeDevice::default();
        assert_eq!(
            reset_interface(&uac1_plan(false), &mut device),
            Ok(ResetOutcome::Restored)
        );
    }

    #[test]
    fn a_failed_set_interface_or_gone_device_ends_the_stream() {
        for alternate in [0, 2] {
            let mut device = FakeDevice {
                fail_alternate: Some(alternate),
                ..Default::default()
            };
            assert!(reset_interface(&uac2_plan(), &mut device).is_err());
        }
        let mut device = FakeDevice {
            set_rate_error: Some("No such device (os error 19)".into()),
            ..Default::default()
        };
        assert!(reset_interface(&uac1_plan(true), &mut device).is_err());
        let mut device = FakeDevice {
            reported_rate: Some(Err("No such device (os error 19)".into())),
            ..Default::default()
        };
        assert!(reset_interface(&uac1_plan(true), &mut device).is_err());
    }

    fn with_config<T>(config: crate::DacConfig, body: impl FnOnce() -> T) -> T {
        let context = super::super::context::SessionContext::unregistered();
        let _entered = context.enter();
        crate::settings::install(crate::settings::Settings::for_device(
            config,
            &crate::DeviceInfo::new(1, 2, "test DAC"),
        ));
        body()
    }

    fn lost(set_succeeded: bool, reported: Option<u32>) -> LostRateProof {
        LostRateProof {
            reason: "read-back failed".into(),
            set_succeeded,
            reported,
        }
    }

    // The open's clock gate (stream_open::rate_gate): the unverified tier needs
    // an acknowledged SET, no positive mismatch, PCM, and no verified-rate
    // requirement; DSD and DoP always need exact live evidence.
    #[test]
    fn a_lost_rate_proof_is_admitted_after_a_reset_only_where_the_open_would_admit_it() {
        let relaxed = crate::DacConfig {
            require_verified_rate: false,
            ..crate::DacConfig::default()
        };
        with_config(relaxed, || {
            assert_eq!(
                admit_unverified_after_reset(&lost(true, None), 48_000, false),
                Ok(())
            );
            assert_eq!(
                admit_unverified_after_reset(&lost(true, Some(0)), 48_000, false),
                Ok(())
            );
            assert!(
                admit_unverified_after_reset(&lost(true, None), 176_400, true).is_err(),
                "DoP never plays rate-unverified"
            );
            assert!(
                admit_unverified_after_reset(&lost(false, None), 48_000, false).is_err(),
                "a failed SET with no proof"
            );
        });
        with_config(crate::DacConfig::default(), || {
            assert!(admit_unverified_after_reset(&lost(true, None), 48_000, false).is_err());
        });
    }

    #[test]
    fn new_position_music_a_reset_cancels_is_counted_apart_from_loss() {
        let stats = RuntimeStats::new(48_000, 2, 100, 50, 0, 10);
        // Old position (epoch 3 at flush epoch 4): the flush's purpose.
        assert_eq!(note_discarded_new_position_music(&stats, 4, 3, 96), 0);
        // New-position held silence: nothing audible discarded.
        assert_eq!(note_discarded_new_position_music(&stats, 4, 4, 0), 0);
        // New-position music on the bus when the reset cancelled it.
        assert_eq!(note_discarded_new_position_music(&stats, 4, 4, 96), 96);
        assert_eq!(note_discarded_new_position_music(&stats, 4, 4, 48), 48);
        assert_eq!(
            stats
                .flush_discarded_new_music_frames
                .load(Ordering::Relaxed),
            144
        );
        assert_eq!(stats.lost_frames.load(Ordering::Relaxed), 0);
        assert!(!stats.transport_loss_latched());
    }

    /// The production reset bus sends each SET_INTERFACE through
    /// `ClaimedHandle::set_alternate_setting`, i.e. `alternate_controls::set_alternate`
    /// over the device's controls. This fake does the same over a recorded
    /// AudioStreaming interface that advertises Valid Alternate Settings.
    struct AdvertisingDevice {
        requests: Vec<&'static str>,
        valid_reply: Vec<u8>,
    }

    impl super::super::alternate_controls::AlternateBus for AdvertisingDevice {
        fn get_alternate_control(
            &mut self,
            _interface: u8,
            _value: u16,
            response: &mut [u8],
        ) -> Result<usize, String> {
            self.requests.push("GET_CUR Valid Alternate Settings");
            response[..self.valid_reply.len()].copy_from_slice(&self.valid_reply);
            Ok(self.valid_reply.len())
        }

        fn set_interface(&mut self, _interface: u8, alternate: u8) -> Result<(), String> {
            self.requests.push(if alternate == 0 {
                "SET_INTERFACE 0"
            } else {
                "SET_INTERFACE 2"
            });
            Ok(())
        }
    }

    impl PitchIo for AdvertisingDevice {
        fn set_pitch(&mut self, _: u8, _: PitchRequest) -> Result<(), String> {
            unreachable!("no pitch in this plan")
        }
    }

    impl InterfaceResetBus for AdvertisingDevice {
        fn set_interface(&mut self, interface: u8, alternate: u8) -> Result<(), String> {
            use super::super::alternate_controls::{
                set_alternate, AlternateAdvertisement, AlternateControls,
            };
            let advertisement = (alternate != 0).then(|| AlternateAdvertisement {
                own: Ok(AlternateControls {
                    active: false,
                    valid: true,
                }),
                sibling_valid: false,
                declared: vec![0, 1, 2],
            });
            set_alternate(self, interface, alternate, advertisement.as_ref())
        }

        fn set_uac1_rate(&mut self, _: u8, _: u8, _: u32) -> Result<(), String> {
            unreachable!("UAC2 plan")
        }

        fn get_uac1_rate(&mut self, _: u8, _: u8) -> Result<u32, String> {
            unreachable!("UAC2 plan")
        }
    }

    #[test]
    fn the_reset_asks_valid_alternate_settings_before_alt_n_where_advertised() {
        let mut device = AdvertisingDevice {
            requests: Vec::new(),
            valid_reply: vec![1, 0b101],
        };
        assert_eq!(
            reset_interface(&uac2_plan(), &mut device),
            Ok(ResetOutcome::Restored)
        );
        assert_eq!(
            device.requests,
            [
                "SET_INTERFACE 0",
                "GET_CUR Valid Alternate Settings",
                "SET_INTERFACE 2"
            ]
        );
        // A well-formed reply that clears alt N refuses it: the stream ends.
        let mut device = AdvertisingDevice {
            requests: Vec::new(),
            valid_reply: vec![1, 0b001],
        };
        assert!(reset_interface(&uac2_plan(), &mut device).is_err());
        assert_eq!(
            device.requests,
            ["SET_INTERFACE 0", "GET_CUR Valid Alternate Settings"]
        );
    }
}
