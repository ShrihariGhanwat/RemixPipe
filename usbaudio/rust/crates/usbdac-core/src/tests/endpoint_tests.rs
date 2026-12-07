use crate::endpoint::{select_explicit_feedback_endpoint, FeedbackEndpointCandidate};
use rusb::{SyncType, TransferType, UsageType};

fn feedback(alt_setting: u8, address: u8) -> FeedbackEndpointCandidate {
    FeedbackEndpointCandidate {
        alt_setting,
        address,
        transfer_type: TransferType::Isochronous,
        usage_type: UsageType::Feedback,
        interval: 4,
        max_packet_size: 4,
        synch_address: 0,
    }
}

#[test]
fn dawn_pro_feedback_repeated_across_alts_is_unambiguous() {
    // The hardware dump has the same 0x81 descriptor in alternate settings
    // 1..4 and bSynchAddress=0. Only the selected alt contributes candidates.
    let endpoints: Vec<_> = (1..=4).map(|alt| feedback(alt, 0x81)).collect();
    for selected_alt in 1..=4 {
        let selected = select_explicit_feedback_endpoint(
            selected_alt,
            0,
            SyncType::Asynchronous,
            endpoints.iter().copied(),
        )
        .unwrap()
        .unwrap();
        assert_eq!(selected.alt_setting, selected_alt);
        assert_eq!(selected.address, 0x81);
        assert_eq!(selected.interval, 4);
        assert_eq!(selected.max_packet_size, 4);
    }
}

#[test]
fn feedback_does_not_borrow_an_inactive_alt_endpoint() {
    for synch_address in [0, 0x81] {
        assert!(select_explicit_feedback_endpoint(
            2,
            synch_address,
            SyncType::Asynchronous,
            [feedback(1, 0x81), feedback(3, 0x81)],
        )
        .unwrap()
        .is_none());
    }
}

#[test]
fn feedback_refuses_two_endpoints_in_the_selected_alt() {
    let ambiguous = select_explicit_feedback_endpoint(
        2,
        0,
        SyncType::Asynchronous,
        [feedback(2, 0x81), feedback(2, 0x82)],
    )
    .unwrap_err();
    assert_eq!(ambiguous, vec![0x81, 0x82]);
}

#[test]
fn feedback_prefers_an_explicit_synch_address() {
    let mut linked = feedback(2, 0x82);
    linked.usage_type = UsageType::Data;
    let selected = select_explicit_feedback_endpoint(
        2,
        0x82,
        SyncType::Asynchronous,
        [feedback(2, 0x81), linked],
    )
    .unwrap()
    .unwrap();
    assert_eq!(selected.address, 0x82);
}

#[test]
fn implicit_feedback_audio_is_not_an_explicit_clock_report() {
    let mut implicit = feedback(2, 0x82);
    implicit.usage_type = UsageType::FeedbackData;
    assert!(
        select_explicit_feedback_endpoint(2, 0, SyncType::Asynchronous, [implicit])
            .unwrap()
            .is_none()
    );

    let selected = select_explicit_feedback_endpoint(
        2,
        0,
        SyncType::Asynchronous,
        [implicit, feedback(2, 0x81)],
    )
    .unwrap()
    .unwrap();
    assert_eq!(selected.address, 0x81);
}

#[test]
fn feedback_rejects_invalid_direction_type_interval_and_size() {
    let mut wrong_type = feedback(2, 0x81);
    wrong_type.transfer_type = TransferType::Bulk;
    let mut zero_interval = feedback(2, 0x81);
    zero_interval.interval = 0;
    let mut short_report = feedback(2, 0x81);
    short_report.max_packet_size = 2;
    for invalid in [feedback(2, 0x01), wrong_type, zero_interval, short_report] {
        assert!(
            select_explicit_feedback_endpoint(2, 0, SyncType::Asynchronous, [invalid])
                .unwrap()
                .is_none()
        );
    }
}

#[test]
fn feedback_usage_fallback_requires_an_asynchronous_sink() {
    for sync in [SyncType::Adaptive, SyncType::Synchronous, SyncType::NoSync] {
        assert!(
            select_explicit_feedback_endpoint(2, 0, sync, [feedback(2, 0x81)])
                .unwrap()
                .is_none()
        );
    }
}

/// ISO-5: ALSA's generic rule compares a playback endpoint's bSynchAddress
/// with the IN direction bit forced (`references/linux/sound/usb/pcm.c:394`,
/// `bSynchAddress | USB_DIR_IN`), so 0x01 names feedback endpoint 0x81.
#[test]
fn synch_address_without_the_in_bit_names_the_in_endpoint_with_that_number() {
    let selected =
        select_explicit_feedback_endpoint(2, 0x01, SyncType::Asynchronous, [feedback(2, 0x81)])
            .unwrap()
            .unwrap();
    assert_eq!(selected.address, 0x81);
    // The number must still match: 0x02 does not name 0x81.
    assert!(select_explicit_feedback_endpoint(
        2,
        0x02,
        SyncType::Asynchronous,
        [feedback(2, 0x81)]
    )
    .unwrap()
    .is_none());
}

/// ISO-5: ALSA takes the endpoint bSynchAddress names whatever its usage bits
/// (`pcm.c:391-410`; only usage 10 makes it implicit). A feedback endpoint
/// declared with usage 00 is accepted when bSynchAddress names it.
#[test]
fn a_usage_zero_feedback_endpoint_is_accepted_only_when_bsynchaddress_names_it() {
    let mut usage_zero = feedback(2, 0x81);
    usage_zero.usage_type = UsageType::Data;
    for synch_address in [0x81, 0x01] {
        let selected = select_explicit_feedback_endpoint(
            2,
            synch_address,
            SyncType::Asynchronous,
            [usage_zero],
        )
        .unwrap()
        .unwrap();
        assert_eq!(selected.address, 0x81);
    }
    // Without bSynchAddress a usage-00 IN endpoint that is not the second
    // endpoint after the OUT data endpoint is not feedback (ISO2-2 below).
    assert!(
        select_explicit_feedback_endpoint(2, 0, SyncType::Asynchronous, [usage_zero])
            .unwrap()
            .is_none()
    );
}

/// The OUT data endpoint of alternate 2, first in descriptor order.
fn data_out(alt_setting: u8) -> FeedbackEndpointCandidate {
    FeedbackEndpointCandidate {
        alt_setting,
        address: 0x01,
        transfer_type: TransferType::Isochronous,
        usage_type: UsageType::Data,
        interval: 1,
        max_packet_size: 192,
        synch_address: 0,
    }
}

fn usage_zero(alt_setting: u8, address: u8) -> FeedbackEndpointCandidate {
    let mut endpoint = feedback(alt_setting, address);
    endpoint.usage_type = UsageType::Data;
    endpoint
}

/// ISO2-2: a UAC2 data endpoint descriptor has no bSynchAddress
/// (`references/usb-if/text/uac2_audio20.txt:4602-4606`, Table 4-33, bLength
/// 7), so a feedback endpoint declared with usage 00 cannot be named. ALSA's
/// generic rule takes the alternate's second endpoint as the sync endpoint of
/// an asynchronous playback alternate whatever its usage bits; only usage 10
/// makes it implicit (`references/linux/sound/usb/pcm.c:355-406`,
/// `snd_usb_audioformat_set_sync_ep`).
#[test]
fn without_bsynchaddress_the_second_endpoint_of_an_async_out_alternate_is_feedback() {
    let selected = select_explicit_feedback_endpoint(
        2,
        0,
        SyncType::Asynchronous,
        [data_out(2), usage_zero(2, 0x81)],
    )
    .unwrap()
    .unwrap();
    assert_eq!(selected.address, 0x81);
    // Sibling alternates do not shift the position.
    let selected = select_explicit_feedback_endpoint(
        2,
        0,
        SyncType::Asynchronous,
        [
            data_out(1),
            usage_zero(1, 0x82),
            data_out(2),
            usage_zero(2, 0x81),
        ],
    )
    .unwrap()
    .unwrap();
    assert_eq!(selected.address, 0x81);
    // ALSA reads index 1 even when the alternate has more endpoints.
    let selected = select_explicit_feedback_endpoint(
        2,
        0,
        SyncType::Asynchronous,
        [data_out(2), usage_zero(2, 0x81), usage_zero(2, 0x83)],
    )
    .unwrap()
    .unwrap();
    assert_eq!(selected.address, 0x81);
    // A declared usage-01 endpoint still wins, as before.
    let selected = select_explicit_feedback_endpoint(
        2,
        0,
        SyncType::Asynchronous,
        [data_out(2), usage_zero(2, 0x81), feedback(2, 0x82)],
    )
    .unwrap()
    .unwrap();
    assert_eq!(selected.address, 0x82);
}

/// ISO2-2: the cases `pcm.c:355-406` refuses or never reaches stay refused.
#[test]
fn the_second_endpoint_rule_refuses_what_alsa_refuses() {
    let refused = |endpoints: Vec<FeedbackEndpointCandidate>, sync: SyncType| {
        select_explicit_feedback_endpoint(2, 0, sync, endpoints)
            .unwrap()
            .is_none()
    };
    // Not an asynchronous sink: no sync endpoint (`pcm.c:363-367`).
    for sync in [SyncType::Adaptive, SyncType::Synchronous, SyncType::NoSync] {
        assert!(refused(vec![data_out(2), usage_zero(2, 0x81)], sync));
    }
    // An interrupt sync pipe is invalid (`pcm.c:376-388`).
    let mut interrupt = usage_zero(2, 0x81);
    interrupt.transfer_type = TransferType::Interrupt;
    assert!(refused(
        vec![data_out(2), interrupt],
        SyncType::Asynchronous
    ));
    // A sync pipe that names a synch endpoint of its own is invalid (same).
    let mut chained = usage_zero(2, 0x81);
    chained.synch_address = 0x02;
    assert!(refused(vec![data_out(2), chained], SyncType::Asynchronous));
    // The data endpoint is not first: not ALSA's playback shape
    // (`fmt->ep_idx > 0`, `pcm.c:358-361`).
    assert!(refused(
        vec![usage_zero(2, 0x81), data_out(2)],
        SyncType::Asynchronous
    ));
    // The second endpoint is implicit-feedback data: never explicit, and a
    // usage-00 endpoint behind it is not the sync endpoint either.
    let mut implicit = usage_zero(2, 0x82);
    implicit.usage_type = UsageType::FeedbackData;
    assert!(refused(
        vec![data_out(2), implicit, usage_zero(2, 0x81)],
        SyncType::Asynchronous
    ));
    // The second endpoint is another OUT endpoint.
    let mut second_out = data_out(2);
    second_out.address = 0x02;
    assert!(refused(
        vec![data_out(2), second_out, usage_zero(2, 0x81)],
        SyncType::Asynchronous
    ));
    // The library's own size and interval checks still apply.
    let mut short = usage_zero(2, 0x81);
    short.max_packet_size = 2;
    assert!(refused(vec![data_out(2), short], SyncType::Asynchronous));
    let mut no_interval = usage_zero(2, 0x81);
    no_interval.interval = 0;
    assert!(refused(
        vec![data_out(2), no_interval],
        SyncType::Asynchronous
    ));
}
