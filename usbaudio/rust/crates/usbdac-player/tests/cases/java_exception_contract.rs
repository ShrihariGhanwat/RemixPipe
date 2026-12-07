//! Source contract only; pending-exception behavior requires Android/JVM execution.
#[test]
fn throwable_is_captured_before_clear_and_unknown_is_rethrown() {
    let source = include_str!("../../src/android/jni.rs");
    let start = source.find("fn clear_expected_exception(").unwrap();
    let end = source[start..].find("fn bridge_error(").unwrap() + start;
    let body = &source[start..end];
    assert!(body.find("exception_occurred()").unwrap() < body.find("exception_clear()").unwrap());
    assert!(body.find("exception_clear()").unwrap() < body.find("is_instance_of(").unwrap());
    assert!(body.contains("env.throw(&throwable)"));
    let allowlist = body
        .split("let expected = [")
        .nth(1)
        .unwrap()
        .split(']')
        .next()
        .unwrap();
    assert!(!allowlist.contains("VirtualMachineError"));
    assert!(!allowlist.contains("ThreadDeath"));
    assert!(source.contains("AttachmentExceptionPolicy::Ignore"));
    let compact: String = source.split_whitespace().collect();
    assert!(compact
        .contains("ifenv.exception_check(){returnErr(PlaybackError::JavaExceptionPending);}"));
}

#[test]
fn kotlin_fatal_errors_bypass_bridge_failure_conversion() {
    let source = include_str!("../../../../android/usbdac-player-android-runtime/src/main/kotlin/dev/usbdac/player/runtime/RuntimeThrowable.kt");
    let handle = include_str!("../../../../android/usbdac-player-android-runtime/src/main/kotlin/dev/usbdac/player/runtime/RustPlaybackHandle.kt");
    assert!(source.contains("error is VirtualMachineError || error is ThreadDeath"));
    let mut throwable_catches = 0;
    for (tail, _) in handle.match_indices("catch") {
        let tail = &handle[tail..];
        let Some(parameters) = tail
            .strip_prefix("catch")
            .map(str::trim_start)
            .and_then(|s| s.strip_prefix('('))
        else {
            continue;
        };
        let Some((binding, body)) = parameters.split_once(')') else {
            panic!("unterminated catch")
        };
        let Some((name, kind)) = binding.split_once(':') else {
            continue;
        };
        if kind.trim() != "Throwable" {
            continue;
        }
        throwable_catches += 1;
        let body = body
            .trim_start()
            .strip_prefix('{')
            .expect("Throwable catch must have a body")
            .trim_start();
        assert!(
            body.starts_with(&format!("rethrowFatal({})", name.trim())),
            "Throwable catch must first rethrow fatal errors: {binding}"
        );
    }
    assert!(throwable_catches > 0, "no Throwable catches found");
}
