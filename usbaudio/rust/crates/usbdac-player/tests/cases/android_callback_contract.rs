//! Static contract only; Android RegisterNatives and class-loader behavior still need runtime coverage.
use super::wire;

#[test]
fn callback_table_and_schema_name_the_same_static_methods() {
    let schema: serde_json::Value =
        serde_json::from_str(include_str!("../../../../api/playback-wire-v1.json")).unwrap();
    let rust = include_str!("../../src/android/jni.rs");
    let kotlin = include_str!("../../../../android/usbdac-player-android-runtime/src/main/kotlin/dev/usbdac/player/runtime/RustPlaybackCallbacks.kt");
    for (name, descriptor) in [
        ("onEvent", wire::ON_EVENT),
        ("onRetired", wire::ON_RETIRED),
        ("onCleanup", wire::ON_CLEANUP),
    ] {
        assert_eq!(schema["jni"][name].as_str(), Some(descriptor));
        let compact: String = rust.split_whitespace().collect();
        assert!(compact.contains(&format!("jni_str!(\"{name}\"),jni_str!(\"{descriptor}\")")));
        assert!(kotlin.contains(&format!("@JvmStatic external fun {name}(")));
    }
    assert_eq!(
        schema["jni"]["callbacksClass"].as_str(),
        Some(wire::CALLBACK_CLASS)
    );
    assert_eq!(
        schema["jni"]["runtimeClass"].as_str(),
        Some(wire::RUNTIME_CLASS)
    );
}
