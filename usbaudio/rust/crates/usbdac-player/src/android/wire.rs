//! Numeric IDs are fixed by api/playback-wire-v1.json.
pub const MAJOR: i32 = 1;
pub const MINOR: i32 = 0;
pub const SELECTED_MINOR: i32 = 1;
pub const STANDARD_MINOR: i32 = 2;
pub const DSD_MINOR: i32 = 3;
pub const RETIREMENT_MINOR: i32 = 4;
pub const CREATE: u8 = 1;
pub const SET_URI: u8 = 2;
pub const PREPARE: u8 = 3;
pub const PLATFORM_DRM_MINOR: i32 = 5;
pub const CREATE_PLATFORM_DRM: u8 = 12;
pub const PLATFORM_DRM_REPORT: u8 = 9;
pub const PLATFORM_RESTART_FAILURE: u8 = 10;
pub const PLAY: u8 = 4;
pub const PAUSE: u8 = 5;
pub const STOP: u8 = 6;
pub const SEEK_MS: u8 = 7;
pub const CREATE_SELECTED: u8 = 8;
pub const CREATE_STANDARD: u8 = 9;
pub const SET_TYPED_SOURCE: u8 = 10;
pub const CREATE_DSD_STANDARD: u8 = 11;
pub const BUILT: u8 = 1;
pub const STATE: u8 = 2;
pub const ERROR: u8 = 3;
pub const SELECTED: u8 = 4;
pub const OUTPUT_ERROR: u8 = 5;
pub const DSD_EVIDENCE: u8 = 6;
pub const SELECTED_CLEAR: u8 = 7;
pub const DSD_CONVERSION: u8 = 8;
pub const SUCCEEDED: i32 = 1;
pub const FAILED: i32 = 2;
pub const UNRESOLVED: i32 = 3;
pub const ACK: i32 = 0;
pub const DUPLICATE: i32 = 1;
pub const STALE: i32 = 2;
pub const EMPTY_ABORTED: i32 = 3;
pub const INVALID: i32 = -1;
pub const UNAVAILABLE: i32 = -2;
pub const OVERFLOW: i32 = -3;
pub const NOT_BUILT: i32 = -4;
pub const BRIDGE_FAILED: i32 = -5;
pub const MAX_COMMAND_BYTES: usize = 65536;
pub const MAX_URI_BYTES: usize = 32768;
pub const CALLBACK_CLASS: &str = "dev.usbdac.player.runtime.RustPlaybackCallbacks";
pub const RUNTIME_CLASS: &str = "dev.usbdac.player.runtime.RustPlaybackRuntime";
pub const ON_EVENT: &str = "(JJ[B)I";
pub const ON_RETIRED: &str = "(JJJI[B)I";
pub const ON_CLEANUP: &str = "(JJJ[B)I";
pub const CLAIM_REGISTRATION: &str = "(JII)J";
pub const COMMIT_REGISTRATION: &str = "(J)V";
pub const ABORT_REGISTRATION: &str = "(JI)V";
pub const ATTACH: &str = "(Landroid/content/Context;II)J";
pub const RELEASE_RUNTIME: &str = "(J)I";
pub const RESERVE_PLAYBACK: &str = "(JJ)J";
pub const ABORT_PLAYBACK: &str = "(JJI)I";
pub const SUBMIT: &str = "(JJ[B)I";
pub const REQUEST_CLOSE: &str = "(JJ)I";
pub const TERMINAL_RECEIPT: &str = "(JJ)[B";
pub const CLEANUP_RECEIPT: &str = "(JJ)[B";
pub const RECORDING_READ: &str = "(JJI)[B";
pub const RECORDING_RETIRE: &str = "(JJ)I";

// Reserved independently of the legacy construction minors.
pub const CONFIGURED_MINOR: i32 = 6;
pub const CREATE_CONFIGURED: u8 = 13;
pub const SET_PLAYER_GAIN: u8 = 14;
pub const SET_PLAYER_MUTE: u8 = 15;
pub const SET_DEVICE_LEVEL: u8 = 16;
pub const SET_DEVICE_MUTE: u8 = 17;
pub const REVOKE_CUSTOM_IEC: u8 = 18;
pub const CONFIGURED_CAPABILITIES: u8 = 11;
pub const DIGITAL_REPORT: u8 = 12;
pub const CONTROL_RESULT: u8 = 13;
pub const PLATFORM_DRM_VISIT_DETAIL: u8 = 14;
pub const CONFIGURED_SIGNAL_SNAPSHOT: u8 = 15;
pub const RESERVE_PLAYBACK_CONFIGURED: &str = "(JJ)J";
pub const BIND_CONFIGURED_PLAYBACK: &str =
    "(JJLdev/usbdac/player/runtime/RustConfiguredPlaybackBinding;)J";
pub const CONFIGURED_CAPABILITIES_DESCRIPTOR: &str = "(J)[B";

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn mapping_matches_checked_schema_and_kotlin_constants() {
        let schema: serde_json::Value =
            serde_json::from_str(include_str!("../../../../api/playback-wire-v1.json")).unwrap();
        let kotlin = include_str!("../../../../android/usbdac-player-android-runtime/src/main/kotlin/dev/usbdac/player/runtime/PlaybackWireIds.kt");
        let ids = [
            ("CREATE", CREATE),
            ("SET_URI", SET_URI),
            ("PREPARE", PREPARE),
            ("PLAY", PLAY),
            ("PAUSE", PAUSE),
            ("STOP", STOP),
            ("SEEK_MS", SEEK_MS),
        ];
        let mut seen = std::collections::HashSet::new();
        for (name, value) in ids {
            assert_eq!(schema["commands"][name].as_u64(), Some(value as u64));
            assert!(seen.insert(value));
            assert!(kotlin.contains(&format!("const val {name} = {value}")));
        }
        for (name, descriptor) in [
            ("onEvent", ON_EVENT),
            ("onRetired", ON_RETIRED),
            ("onCleanup", ON_CLEANUP),
            ("attach", ATTACH),
            ("submit", SUBMIT),
            ("requestClose", REQUEST_CLOSE),
        ] {
            assert_eq!(schema["jni"][name].as_str(), Some(descriptor));
        }
    }
}
