use rusb::{SyncType, TransferType, UsageType};

#[derive(Debug, Clone, Copy)]
pub(crate) struct FeedbackEndpointCandidate {
    pub alt_setting: u8,
    pub address: u8,
    pub transfer_type: TransferType,
    pub usage_type: UsageType,
    pub interval: u8,
    pub max_packet_size: u16,
    /// This endpoint's own bSynchAddress (0 when the descriptor has none).
    pub synch_address: u8,
}

/// The IN endpoint a playback data endpoint's bSynchAddress names.
///
/// UAC1 §3.7.2.2 (`references/usb-if/text/uac1_audio10.txt:1461-1463`) says
/// bSynchAddress "contains the address of the synch endpoint"; some devices
/// omit the direction bit. ALSA's generic rule compares it with the IN bit
/// forced (`references/linux/sound/usb/pcm.c:391-394`,
/// snd_usb_audioformat_set_sync_ep: `bSynchAddress | USB_DIR_IN`). Zero stays
/// zero: no synch endpoint is named.
pub(crate) fn playback_synch_address(synch_address: u8) -> u8 {
    if synch_address == 0 {
        0
    } else {
        synch_address | 0x80
    }
}

/// Select explicit feedback within one interface, only from the data endpoint's
/// selected alternate setting. Repeated addresses in inactive alts are not ambiguity.
///
/// `endpoints` are in descriptor order: with no bSynchAddress and no usage-01
/// endpoint, the position decides ([`second_endpoint_feedback`]).
pub(crate) fn select_explicit_feedback_endpoint(
    selected_alt: u8,
    synch_address: u8,
    sync_type: SyncType,
    endpoints: impl IntoIterator<Item = FeedbackEndpointCandidate>,
) -> Result<Option<FeedbackEndpointCandidate>, Vec<u8>> {
    let alternate: Vec<_> = endpoints
        .into_iter()
        .filter(|endpoint| endpoint.alt_setting == selected_alt)
        .collect();
    let endpoints: Vec<_> = alternate
        .iter()
        .copied()
        .filter(|endpoint| {
            (endpoint.address & 0x80) != 0
                && matches!(
                    endpoint.transfer_type,
                    TransferType::Isochronous | TransferType::Interrupt
                )
                && endpoint.interval > 0
                && (endpoint.max_packet_size & 0x07ff) >= 3
        })
        .collect();

    // UAC1 and some UAC2 devices link the feedback endpoint explicitly. ALSA
    // takes the named endpoint whatever its usage bits (pcm.c:391-410; only
    // usage 10 makes it implicit), so a usage-00 endpoint is accepted here,
    // but only because bSynchAddress names it.
    let synch_address = playback_synch_address(synch_address);
    if synch_address != 0 {
        return Ok(endpoints
            .iter()
            .find(|endpoint| {
                endpoint.address == synch_address && endpoint.usage_type != UsageType::FeedbackData
            })
            .copied());
    }

    if sync_type != SyncType::Asynchronous {
        return Ok(None);
    }

    // rusb maps usage 0b01 to Feedback, but 0b10 (FeedbackData) carries
    // implicit-feedback audio, not a fixed-point explicit clock report.
    let candidates: Vec<_> = endpoints
        .into_iter()
        .filter(|endpoint| endpoint.usage_type == UsageType::Feedback)
        .collect();
    match candidates.as_slice() {
        [] => Ok(second_endpoint_feedback(&alternate)),
        [endpoint] => Ok(Some(*endpoint)),
        _ => Err(candidates.iter().map(|endpoint| endpoint.address).collect()),
    }
}

/// ALSA's generic sync endpoint of an asynchronous playback alternate that
/// names none (ISO2-2): the alternate's second endpoint, whatever its usage
/// bits (`references/linux/sound/usb/pcm.c:355-406`,
/// `snd_usb_audioformat_set_sync_ep`; only usage 10, implicit feedback data,
/// makes it implicit). A UAC2 data endpoint descriptor has no bSynchAddress
/// (`references/usb-if/text/uac2_audio20.txt:4602-4606`, Table 4-33, bLength
/// 7), so a feedback endpoint declared with usage 00 next to it can only be
/// found this way; UAC1 synch endpoints carry no usage bits at all
/// (`uac1_audio10.txt:3240-3246`). `alternate` holds one alternate's endpoints
/// in descriptor order, and the caller has already checked that the sink is
/// asynchronous. Refused as ALSA refuses or never gets there: the data
/// endpoint is not first and OUT (`fmt->ep_idx > 0`, `pcm.c:358-361`), the
/// second endpoint is not an isochronous IN pipe or names a synch endpoint of
/// its own ("invalid sync pipe", `pcm.c:376-388`), or it is implicit-feedback
/// data. The library's own interval and report-size checks apply too.
pub(crate) fn second_endpoint_feedback(
    alternate: &[FeedbackEndpointCandidate],
) -> Option<FeedbackEndpointCandidate> {
    let [data, sync, ..] = alternate else {
        return None;
    };
    (data.address & 0x80 == 0
        && sync.address & 0x80 != 0
        && sync.transfer_type == TransferType::Isochronous
        && sync.usage_type != UsageType::FeedbackData
        && sync.synch_address == 0
        && sync.interval > 0
        && (sync.max_packet_size & 0x07ff) >= 3)
        .then_some(*sync)
}

#[cfg(test)]
mod implicit_link_tests {
    use super::*;
    fn endpoint(address: u8, usage_type: UsageType) -> FeedbackEndpointCandidate {
        FeedbackEndpointCandidate {
            alt_setting: 1,
            address,
            transfer_type: TransferType::Isochronous,
            usage_type,
            interval: 1,
            max_packet_size: 4,
            synch_address: 0,
        }
    }
    #[test]
    fn declared_marked_data_never_falls_through_to_unrelated_explicit_pipe() {
        let explicit = endpoint(0x81, UsageType::Feedback);
        let marked = endpoint(0x82, UsageType::FeedbackData);
        assert!(select_explicit_feedback_endpoint(
            1,
            0x82,
            SyncType::Asynchronous,
            [explicit, marked]
        )
        .unwrap()
        .is_none());
        assert!(select_explicit_feedback_endpoint(
            1,
            0x83,
            SyncType::Asynchronous,
            [explicit, marked]
        )
        .unwrap()
        .is_none());
        assert_eq!(
            select_explicit_feedback_endpoint(1, 0, SyncType::Asynchronous, [explicit, marked])
                .unwrap()
                .unwrap()
                .address,
            0x81
        );
    }
}
