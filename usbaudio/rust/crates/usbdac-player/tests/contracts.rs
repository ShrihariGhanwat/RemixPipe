//! Shared compilation of the Android bridge contract tests on a host.
use usbdac_player::{CloseOutcome, CloseReceipt, PlaybackError, Result};
#[path = "../src/android/commands.rs"]
mod commands;
#[path = "../src/android/events.rs"]
mod events;
#[path = "../src/android/lifetime.rs"]
mod lifetime;
#[path = "../src/android/wire.rs"]
pub mod wire;

#[path = "cases/android_callback_contract.rs"]
mod android_callback_contract;
#[path = "cases/capability_position.rs"]
mod capability_position;
#[path = "cases/java_exception_contract.rs"]
mod java_exception_contract;
#[path = "cases/lifecycle.rs"]
mod lifecycle;
#[path = "cases/selected_wire_contract.rs"]
mod selected_wire_contract;
#[path = "cases/wire_contract.rs"]
mod wire_contract;

#[test]
fn other_bridge_commands_reject_invalid_input_and_reports_reject_truncation() {
    let id = usbdac_player::CommandId::new(1).unwrap();
    assert!(commands::encode_configured(
        id,
        &usbdac_player::ConfiguredPlaybackOptions::default(),
        0
    )
    .is_err());
    assert!(commands::encode_control(wire::SET_PLAYER_GAIN, id, 0, 0.5).is_err());
    assert!(commands::encode_device_db(id, 0, -3.0).is_err());
    assert!(events::decode_platform_drm(&[]).is_err());
    assert!(events::decode_dsd(&[]).is_err());
    assert!(events::decode_dsd_conversion(&[]).is_err());
    assert!(events::decode_control_result(&[]).is_err());
    assert!(events::decode_platform_drm_visit_detail(&[]).is_err());
}

#[test]
fn mailbox_close_and_failure_are_observable() {
    let mailbox: lifetime::PlayerLease = std::sync::Arc::new(lifetime::Mailbox::default());
    let guard = mailbox.owned_callback_guard();
    assert!(!mailbox.callbacks_quiescent());
    drop(guard);
    assert!(mailbox.callbacks_quiescent());
    mailbox.late_configured_signal(vec![1]).unwrap();
    assert_eq!(mailbox.take_event(), Some(vec![1]));
    mailbox.mark_close_requested();
    assert!(mailbox.close_requested());
    mailbox.fail();
    assert!(mailbox.failed());
}
