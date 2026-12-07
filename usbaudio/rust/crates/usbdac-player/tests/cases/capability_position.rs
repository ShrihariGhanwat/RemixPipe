use super::events;
use super::wire;
use usbdac_player::{
    CapabilityAvailability, CapabilitySnapshot, PlaybackError, PlaybackState, PositionPrecision,
};

#[test]
fn first_slice_never_claims_exact_source_clock_or_full_retirement() {
    let capability = CapabilitySnapshot::current_target();
    assert_eq!(
        capability.exact_source_position,
        PositionPrecision::Unavailable
    );
    assert!(!capability.full_retirement_receipt);
    if cfg!(target_os = "android") {
        assert_eq!(capability.availability, CapabilityAvailability::Incomplete);
        assert!(capability.recording_pcm32_offered);
    } else {
        assert_eq!(
            capability.availability,
            CapabilityAvailability::TargetUnavailable
        );
        assert!(!capability.recording_pcm32_offered);
    }
}

#[test]
fn event_position_is_milliseconds_and_malformed_values_fail() {
    let mut packet = vec![wire::STATE];
    for value in [7_i64, 3, 125, 0] {
        packet.extend_from_slice(&value.to_be_bytes());
    }
    let snapshot = events::decode(&packet).unwrap();
    assert_eq!(snapshot.position_ms, 125);
    assert_eq!(
        snapshot.position_precision(),
        PositionPrecision::Milliseconds
    );
    assert_eq!(snapshot.state, PlaybackState::Ready);
    packet[17..25].copy_from_slice(&(-1_i64).to_be_bytes());
    assert_eq!(events::decode(&packet), Err(PlaybackError::BridgeFailed));
}
