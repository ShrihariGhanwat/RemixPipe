//! Descriptor-promised startup clock recovery, independent of wall-clock time.
use super::{log_warn, ClaimedHandle, SyncType, TransferType, UsageType};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LockDelay {
    Milliseconds(u16),
    /// Decoded PCM samples per channel, hence PCM sample frames on the wire.
    PcmSampleFrames(u16),
}

/// Inspect only libusb's cached active configuration. No control requests or
/// alternate-setting changes belong in this descriptor lookup.
pub(super) fn selected_delay(
    claimed: &ClaimedHandle,
    interface: u8,
    alternate: u8,
    address: u8,
    decoded_pcm: bool,
) -> Result<Option<LockDelay>, String> {
    if !claimed.claimed_interfaces.contains(&interface) {
        return Err("USB endpoint lock-delay interface is not claimed".into());
    }
    let config = claimed
        .handle
        .device()
        .active_config_descriptor()
        .map_err(|e| e.to_string())?;
    for itf in config.interfaces() {
        for alt in itf.descriptors() {
            if alt.interface_number() != interface || alt.setting_number() != alternate {
                continue;
            }
            if alt.class_code() != 1 || alt.sub_class_code() != 2 {
                return Ok(None);
            }
            let Some(ep) = alt
                .endpoint_descriptors()
                .find(|ep| ep.address() == address)
            else {
                return Ok(None);
            };
            // The EP_GENERAL places Linux searches, as the UAC1 rate profile
            // and the Pitch Control read them: endpoint[0]'s extra bytes,
            // endpoint[1]'s, then the interface's, in descriptor order
            // (`ep_general_places`, references/linux/sound/usb/stream.c:595-607).
            let places = super::alternate_ep_general_places(&alt);
            let places = [&places[0][..], &places[1][..], &places[2][..]];
            return Ok(endpoint_delay(
                alt.protocol_code(),
                ep.transfer_type(),
                ep.sync_type(),
                ep.usage_type(),
                &places,
                decoded_pcm,
            ));
        }
    }
    Ok(None)
}

/// The lock delay the endpoint's EP_GENERAL promises (UAC1 §4.6.1.2
/// bLockDelayUnits/wLockDelay at bytes 4-6, UAC2 §4.10.1.2 at 5-7, full
/// ADC3 §4.8.1.2 at 7-9).
///
/// The protocol is read as Linux reads it (`scan::alsa_as_protocol`,
/// DESC-12): an unknown protocol byte is UAC1 (stream.c:1178-1184). The
/// EP_GENERAL is the one Linux finds (`parse_uac_endpoint_attributes`,
/// stream.c:595-610), as for the UAC1 rate control (CLK2-3) and the Pitch
/// Control: the first CS_ENDPOINT descriptor of the first of `places` that
/// has one decides. One shorter than its version's minimum (7, 8 or 10
/// bytes, stream.c:609, 619, 630) or of another subtype promises nothing,
/// as Linux then reads no attributes and continues (stream.c:638-642).
fn endpoint_delay(
    protocol: u8,
    transfer: TransferType,
    sync: SyncType,
    usage: UsageType,
    places: &[&[u8]],
    decoded_pcm: bool,
) -> Option<LockDelay> {
    // UAC1 4.6.1.2, UAC2 4.10.1.2 and full ADC3 4.8.1.2:
    // clock recovery applies only to synchronous/adaptive audio data endpoints.
    if transfer != TransferType::Isochronous
        || !matches!(sync, SyncType::Adaptive | SyncType::Synchronous)
        || !matches!(usage, UsageType::Data | UsageType::FeedbackData)
    {
        return None;
    }
    let (length, units_at) = match super::scan::alsa_as_protocol(protocol) {
        0x20 => (8, 5),
        0x30 => (10, 7),
        _ => (7, 4),
    };
    let d = places
        .iter()
        .find_map(|place| super::first_cs_endpoint_descriptor(place))?;
    if d.len() < 3 || d[2] != 1 {
        return None;
    }
    if d.len() < length {
        log_warn!(
            "[USB] class-specific audio endpoint descriptor is {} bytes, under the {} its protocol needs; no lock delay applied",
            d.len(),
            length
        );
        return None;
    }
    let amount = u16::from_le_bytes([d[units_at + 1], d[units_at + 2]]);
    match d[units_at] {
        1 if amount != 0 => Some(LockDelay::Milliseconds(amount)),
        2 if amount != 0 && decoded_pcm => Some(LockDelay::PcmSampleFrames(amount)),
        // Undefined/reserved units, zero delay and native DSD sample units do
        // not carry an applicable promise. Milliseconds also cover encoded data.
        _ => None,
    }
}

/// Count only accepted, scheduled startup data. Callers must discard the
/// packets counted here, including the packet that completes the gate. A
/// failed completion resets pending progress; completion itself is permanent.
/// Callback batches may conservatively count only wholly accepted batches.
pub(super) struct LockDelayGate {
    delay: Option<LockDelay>,
    progress: u64,
}

impl LockDelayGate {
    pub(super) fn new(delay: Option<LockDelay>) -> Self {
        let delay = match delay {
            Some(LockDelay::Milliseconds(0) | LockDelay::PcmSampleFrames(0)) => None,
            other => other,
        };
        Self { delay, progress: 0 }
    }

    pub(super) fn pending(&self) -> bool {
        self.delay.is_some()
    }

    pub(super) fn observe(&mut self, accepted: bool, service_us: u64, sample_frames: u64) {
        let Some(delay) = self.delay else {
            return;
        };
        if !accepted {
            self.progress = 0;
            return;
        }
        let (increment, required) = match delay {
            LockDelay::Milliseconds(ms) => (service_us, u64::from(ms) * 1000),
            LockDelay::PcmSampleFrames(frames) => (sample_frames, u64::from(frames)),
        };
        self.progress = self.progress.saturating_add(increment);
        if self.progress >= required {
            self.delay = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(protocol: u8, bytes: &[u8], pcm: bool) -> Option<LockDelay> {
        parse_at(protocol, &[bytes], pcm)
    }

    fn parse_at(protocol: u8, places: &[&[u8]], pcm: bool) -> Option<LockDelay> {
        endpoint_delay(
            protocol,
            TransferType::Isochronous,
            SyncType::Adaptive,
            UsageType::Data,
            places,
            pcm,
        )
    }

    fn with(transfer: TransferType, sync: SyncType, usage: UsageType) -> Option<LockDelay> {
        endpoint_delay(
            0,
            transfer,
            sync,
            usage,
            &[&[7, 0x25, 1, 0, 1, 10, 0]],
            true,
        )
    }

    #[test]
    fn exact_layouts_and_little_endian_amounts_include_full_adc3() {
        for (protocol, descriptor) in [
            (0, vec![7, 0x25, 1, 0, 1, 0x34, 0x12]),
            (0x20, vec![8, 0x25, 1, 0, 0, 1, 0x34, 0x12]),
            (0x30, vec![10, 0x25, 1, 0, 0, 0, 0, 1, 0x34, 0x12]),
        ] {
            assert_eq!(
                parse(protocol, &descriptor, true),
                Some(LockDelay::Milliseconds(0x1234))
            );
            let mut extras = vec![6, 0x30, 0, 0x80, 1, 0, 8, 0x31, 0, 0, 0, 1, 0, 0];
            extras.extend_from_slice(&descriptor);
            assert_eq!(
                parse(protocol, &extras, true),
                Some(LockDelay::Milliseconds(0x1234))
            );
            // Longer than the minimum, as Linux reads it (stream.c:609-630).
            let mut padded = descriptor.clone();
            padded[0] += 2;
            padded.extend_from_slice(&[0, 0]);
            assert_eq!(
                parse(protocol, &padded, true),
                Some(LockDelay::Milliseconds(0x1234))
            );
        }
    }

    /// Item 5: an unknown protocol byte is UAC1, as Linux reads it (DESC-12,
    /// stream.c:1178-1184), and the EP_GENERAL is searched where Linux
    /// searches (stream.c:595-607): after the endpoint, after the other
    /// endpoint, then among the interface's descriptors.
    #[test]
    fn an_unknown_protocol_reads_as_uac1_and_ep_general_is_searched_where_linux_looks() {
        let general: &[u8] = &[7, 0x25, 1, 0, 1, 10, 0];
        assert_eq!(
            parse(0x77, general, true),
            Some(LockDelay::Milliseconds(10))
        );
        for places in [
            [general, &[], &[]],
            [&[], general, &[]],
            [&[], &[], general],
        ] {
            assert_eq!(
                parse_at(0, &places, true),
                Some(LockDelay::Milliseconds(10))
            );
        }
        // The first place with a CS_ENDPOINT decides.
        assert_eq!(
            parse_at(0, &[&[7, 0x25, 1, 0, 1, 20, 0], general, &[]], true),
            Some(LockDelay::Milliseconds(20))
        );
    }

    #[test]
    fn no_applicable_promise_preserves_legacy_path() {
        assert_eq!(parse(0, &[], true), None);
        for units in [0, 1, 2, 3, 255] {
            assert_eq!(parse(0, &[7, 0x25, 1, 0, units, 0, 0], true), None);
        }
        for units in [0, 3, 255] {
            assert_eq!(parse(0, &[7, 0x25, 1, 0, units, 1, 0], true), None);
        }
        for sync in [SyncType::NoSync, SyncType::Asynchronous] {
            assert_eq!(with(TransferType::Isochronous, sync, UsageType::Data), None);
        }
        for usage in [UsageType::Feedback, UsageType::Reserved] {
            assert_eq!(
                with(TransferType::Isochronous, SyncType::Synchronous, usage),
                None
            );
        }
        assert_eq!(
            with(TransferType::Bulk, SyncType::Synchronous, UsageType::Data),
            None
        );
    }

    #[test]
    fn decoded_samples_mean_pcm_frames_and_milliseconds_cover_encoded_paths() {
        assert_eq!(
            parse(0, &[7, 0x25, 1, 0, 2, 255, 255], true),
            Some(LockDelay::PcmSampleFrames(65535))
        );
        assert_eq!(parse(0, &[7, 0x25, 1, 0, 2, 10, 0], false), None);
        assert_eq!(
            parse(0, &[7, 0x25, 1, 0, 1, 255, 255], false),
            Some(LockDelay::Milliseconds(65535))
        );
        assert_eq!(
            with(
                TransferType::Isochronous,
                SyncType::Synchronous,
                UsageType::FeedbackData
            ),
            Some(LockDelay::Milliseconds(10))
        );
    }

    /// A short or misframed record promises nothing, as Linux reads no
    /// attributes from it (stream.c:609-610, 638-642), and the first record
    /// decides, so a later one cannot conflict with it.
    #[test]
    fn short_misframed_and_later_records_promise_nothing() {
        for descriptor in [
            vec![6, 0x25, 1, 0, 1, 2],
            vec![7, 0x25, 1, 0, 1, 2],
            vec![0, 0x25, 1],
            vec![3, 0x25, 2],
            vec![1, 0x30],
        ] {
            assert_eq!(parse(0, &descriptor, true), None);
        }
        assert_eq!(parse(0x20, &[7, 0x25, 1, 0, 0, 1, 10], true), None);
        let first = [7, 0x25, 1, 0, 1, 10, 0];
        assert_eq!(
            parse(0, &[first, [7, 0x25, 1, 0, 1, 11, 0]].concat(), true),
            Some(LockDelay::Milliseconds(10))
        );
    }

    #[test]
    fn pending_time_requires_contiguous_accepted_scheduled_service() {
        let mut gate = LockDelayGate::new(Some(LockDelay::Milliseconds(2)));
        gate.observe(true, 1000, 9999);
        assert!(gate.pending());
        gate.observe(false, 1000, 9999);
        gate.observe(true, 1000, 9999);
        assert!(gate.pending());
        gate.observe(true, 1000, 0);
        assert!(!gate.pending());
        gate.observe(false, 0, 0);
        assert!(!gate.pending());
    }

    #[test]
    fn sample_gate_counts_frames_without_rate_or_channel_conversion() {
        let mut gate = LockDelayGate::new(Some(LockDelay::PcmSampleFrames(96)));
        gate.observe(true, u64::MAX, 48);
        assert!(gate.pending());
        gate.observe(false, 1000, 48);
        gate.observe(true, 0, 48);
        assert!(gate.pending());
        gate.observe(true, 0, 48);
        assert!(!gate.pending());
        for delay in [
            None,
            Some(LockDelay::Milliseconds(0)),
            Some(LockDelay::PcmSampleFrames(0)),
        ] {
            assert!(!LockDelayGate::new(delay).pending());
        }
        let mut maximum = LockDelayGate::new(Some(LockDelay::Milliseconds(65535)));
        maximum.observe(true, u64::MAX, 0);
        assert!(!maximum.pending());
    }
}
