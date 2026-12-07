# :usbaudio

Direct USB DAC output for NewPipe, vendored from [johnneerdael/usbdac](https://github.com/johnneerdael/usbdac)
(commit `f80af27`, GPL-3.0-only).

- `src/main/kotlin`: the Kotlin SDK (`dev.usbdac`), unchanged.
- `rust/`: the Rust workspace; only `usbdac-jni` is built, into `libusbdac.so`.

The native library is built by the `buildUsbdacNative` Gradle task (hooked into `preBuild`) with
[cargo-ndk](https://github.com/bbqsrc/cargo-ndk). Requirements: Rust with the
`aarch64-linux-android` target, `cargo install cargo-ndk`, and NDK `28.2.13676358`.

Only `arm64-v8a` is built. Useful properties:

- `-Pusbdac.abis=arm64-v8a,x86_64` builds other ABIs.
- `-Pusbdac.skipNative=true` skips cargo (Kotlin-only checks; the APK then has no `libusbdac.so`).
