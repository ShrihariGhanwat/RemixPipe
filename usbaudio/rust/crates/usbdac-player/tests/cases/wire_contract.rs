use super::commands;
use super::wire;
use usbdac_player::{CommandId, PlaybackError, SourceSpec};

#[test]
fn source_and_command_use_bounded_explicit_big_endian_lengths() {
    let source = SourceSpec::local_file("file:///music/one.wav").unwrap();
    let encoded = commands::encode(
        wire::SET_URI,
        CommandId::new(4).unwrap(),
        Some(&source),
        None,
    )
    .unwrap();
    assert_eq!(encoded[0], wire::SET_URI);
    assert_eq!(&encoded[1..9], &4_i64.to_be_bytes());
    assert_eq!(&encoded[9..13], &(source.uri().len() as u32).to_be_bytes());
    assert_eq!(&encoded[13..], source.uri().as_bytes());
}

#[test]
fn rejects_unrecognized_policy_and_non_local_source() {
    assert_eq!(
        commands::encode(255, CommandId::new(1).unwrap(), None, None),
        Err(PlaybackError::InvalidInput)
    );
    for uri in [
        "https://example.test/a.wav",
        "file://host/a.wav",
        "file:///bad\0.wav",
    ] {
        assert_eq!(
            SourceSpec::local_file(uri),
            Err(PlaybackError::InvalidInput)
        );
    }
    assert_eq!(CommandId::new(0), Err(PlaybackError::InvalidInput));
}

#[test]
fn callback_descriptors_are_frozen() {
    let schema: serde_json::Value =
        serde_json::from_str(include_str!("../../../../api/playback-wire-v1.json")).unwrap();
    for (name, descriptor) in [
        ("onEvent", wire::ON_EVENT),
        ("onRetired", wire::ON_RETIRED),
        ("onCleanup", wire::ON_CLEANUP),
    ] {
        assert_eq!(schema["jni"][name].as_str(), Some(descriptor));
    }
}
