use super::events;
use super::wire;
use usbdac_player::{PlaybackError, SelectedProvenance};
fn text(target: &mut Vec<u8>, value: Option<&str>) {
    match value {
        None => target.extend_from_slice(&u16::MAX.to_be_bytes()),
        Some(value) => {
            target.extend_from_slice(&(value.len() as u16).to_be_bytes());
            target.extend_from_slice(value.as_bytes());
        }
    }
}
fn event(mapping: &[u8]) -> Vec<u8> {
    let mut bytes = vec![wire::SELECTED];
    bytes.extend_from_slice(&1_i64.to_be_bytes());
    bytes.push(2);
    text(&mut bytes, Some("DIRECT_USB"));
    for counter in [0_u32, 48000] {
        bytes.extend_from_slice(&48000_u32.to_be_bytes());
        bytes.extend_from_slice(&[2, 32, if counter == 0 { 0 } else { 4 }]);
        bytes.extend_from_slice(&counter.to_be_bytes());
        text(&mut bytes, Some("PCM"));
    }
    text(&mut bytes, None);
    text(&mut bytes, Some("exact"));
    text(&mut bytes, Some("NONE"));
    text(&mut bytes, None);
    bytes.extend_from_slice(&[0, 0, 0, 0]);
    bytes.push(mapping.len() as u8);
    bytes.extend_from_slice(mapping);
    bytes.push(1);
    bytes
}
#[test]
fn selected_wire_preserves_clock_provenance_and_rejects_invalid_mapping() {
    let parsed = events::decode_selected(&event(&[1, 0])).unwrap();
    assert_eq!(parsed.provenance, SelectedProvenance::SoftwareTransport);
    assert_eq!(parsed.decision_kind, "DIRECT_USB");
    assert_eq!(parsed.requested.counter_rate_hz, None);
    assert_eq!(parsed.wire.counter_rate_hz, Some(48000));
    assert_eq!(parsed.wire_to_input, [1, 0]);
    assert_eq!(
        events::decode_selected(&event(&[1, 1])),
        Err(PlaybackError::BridgeFailed)
    );
    let mut truncated = event(&[1, 0]);
    truncated.pop();
    assert_eq!(
        events::decode_selected(&truncated),
        Err(PlaybackError::BridgeFailed)
    );
}
