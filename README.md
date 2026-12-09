<h1 align="center">RemixPipe</h1>

<p align="center">
  <!-- 📸 PASTE APP ICON / BANNER HERE -->
  <i>[ App icon / banner goes here ]</i>
</p>

<p align="center"><b>NewPipe with bit-perfect USB DAC output and a modern YouTube-style look.</b></p>

<p align="center">
  <a href="https://github.com/TeamNewPipe/NewPipe">Upstream NewPipe</a> •
  <a href="#-usb-dac-audio">USB DAC audio</a> •
  <a href="#-modern-ui">Modern UI</a> •
  <a href="#-installation">Installation</a> •
  <a href="#%EF%B8%8F-building">Building</a> •
  <a href="#-credits">Credits</a>
</p>

---

RemixPipe is a fork of [NewPipe](https://github.com/TeamNewPipe/NewPipe), the lightweight, privacy-friendly YouTube front-end for Android. It adds two things:

1. **Direct USB DAC audio.** All audio skips Android's audio system (`AudioTrack` / `AudioFlinger` / `audioserver`) and streams straight to an external USB DAC through a user-space USB Audio Class driver.
2. **A modern YouTube-style interface.** It has a pure black theme, bottom navigation, a card feed with channel avatars, and rounded pill buttons.

It was built for a Poco F4 with a dead system audio stack, where the speaker, headphone jack and Bluetooth make no sound. The only working audio path is a USB DAC claimed directly by the app. It also works on any arm64 phone if you want the DAC to receive audio without Android's mixer and resampler in the way.

> The app installs as **NewPipeModern** (`org.schabi.newpipemodern`), so it can sit next to an existing NewPipe install.

## 📸 Screenshots

<!-- Replace each placeholder below with your screenshot (drag & drop the image into the GitHub editor). -->

| Home feed | Video page | Player |
|:---:|:---:|:---:|
| <!-- 📸 PASTE HOME FEED SCREENSHOT HERE --> *[ Home feed screenshot ]* | <!-- 📸 PASTE VIDEO PAGE SCREENSHOT HERE --> *[ Video page screenshot ]* | <!-- 📸 PASTE PLAYER SCREENSHOT HERE --> *[ Player screenshot ]* |

| USB DAC volume & diagnostics | Subscriptions | Settings |
|:---:|:---:|:---:|
| <!-- 📸 PASTE USB DAC DIALOG SCREENSHOT HERE --> *[ USB DAC dialog screenshot ]* | <!-- 📸 PASTE SUBSCRIPTIONS SCREENSHOT HERE --> *[ Subscriptions screenshot ]* | <!-- 📸 PASTE SETTINGS SCREENSHOT HERE --> *[ Settings screenshot ]* |

## 🎧 USB DAC audio

| | |
|---|---|
| **Audio path** | ExoPlayer decoder → `UsbDacAudioSink` → `usbdac` (Rust, UAC 1/2) → USB isochronous endpoint → DAC |
| **Android audio stack** | Never touched: no `AudioTrack`, no `AudioFlinger` |
| **Tested DAC** | Audiocular Note (KTMicro KT02H20, UAC 2.0, up to 32-bit / 384 kHz) |
| **Formats** | 16 / 24 / 32-bit PCM, stereo, at the rates the DAC advertises |
| **Resampling** | Only when the source rate isn't supported by the DAC (via Sonic); otherwise the rate passes through unchanged |
| **A/V sync** | The player clock follows the samples actually consumed by the DAC, so video stays lip-synced |
| **Volume** | Hardware volume on the DAC (Feature Unit), from the in-app volume dialog |
| **Plug / unplug** | Asks for USB permission on connect; playback **pauses cleanly** when the DAC is removed, with no fallback to the broken system audio |

### How to use

1. Plug in the USB DAC (an OTG adapter works).
2. Start any video or audio. When prompted, tap **Allow** to grant USB access to RemixPipe.
3. A toast confirms *USB DAC connected* and playback starts on the DAC.
4. Use the volume dialog to change the DAC's hardware volume. It also shows live diagnostics:
   - **DAC:** device name, volume in dB, mute state
   - **Rates:** sample rates the DAC supports
   - **Sink:** e.g. `streaming 44100 Hz → 44100 Hz`
   - **Format:** e.g. `44100 Hz 16-bit 2ch`

<!-- 📸 OPTIONAL: PASTE A PHOTO OF THE PHONE + DAC SETUP HERE -->
*[ Optional: photo of the phone + DAC setup ]*

## 🎨 Modern UI

- **Pure black dark theme** by default (`#0F0F0F` surfaces), with YouTube red (`#FF0033`) for progress bars and highlights
- **Bottom navigation bar** with icons and labels
- **Card feed** with 12 dp rounded thumbnails, rounded duration badges, the channel's avatar and a *channel • views • date* line
- **Video page**:
  - 2-line bold title
  - full-width channel row
  - a scrollable row of pill buttons: 👍 likes, Share, Download, Save, Background and Popup
- **Rounded dialogs** and softer corners throughout

> Upgrading from an older build? Saved preferences win over the new defaults. Set them in **Settings → Appearance** (theme, list view mode: *Card*, main tabs position: *bottom*), or clear the app's data.

## 📥 Installation

1. Download `app-continuous.apk` from the latest successful **CI** run (Actions tab → run → *Artifacts* → `app`).
2. Install it on an **arm64-v8a** device running **Android 8.0 (API 26)** or newer.
3. To move your data from NewPipe, use **Settings → Backup and restore → Export database** in NewPipe, then **Import database** in RemixPipe.

<!-- 📸 OPTIONAL: PASTE A RELEASE / DOWNLOAD BADGE HERE -->

## 🛠️ Building

Requirements:
- JDK 21
- Android SDK + NDK `28.2.13676358`
- Rust (stable) with the `aarch64-linux-android` target
- [`cargo-ndk`](https://github.com/bbqsrc/cargo-ndk)

```bash
rustup target add aarch64-linux-android
cargo install cargo-ndk
./gradlew assembleContinuous    # or assembleDebug
```

The `:usbaudio` module builds the Rust `libusbdac.so` for `arm64-v8a` with `cargo-ndk` as part of the Gradle build. GitHub Actions (`.github/workflows/ci.yml`) installs the whole toolchain and uploads the APK as the `app` artifact.

### Project layout (fork-specific parts)

| Path | What it is |
|---|---|
| `usbaudio/` | Vendored [`usbdac`](https://github.com/johnneerdael/usbdac) library: Rust UAC driver + Kotlin API |
| `app/src/main/java/org/schabi/newpipe/player/usb/UsbDacAudioSink.kt` | ExoPlayer 2.19.1 `AudioSink` that writes PCM to the DAC |
| `app/src/main/java/org/schabi/newpipe/player/usb/UsbDacManager.kt` | DAC discovery, permission, open/close, plug/unplug handling |
| `app/src/main/java/org/schabi/newpipe/player/usb/UsbDacVolumeControl.kt` | Hardware volume + diagnostics dialog |

## 🙏 Credits

- [**NewPipe**](https://github.com/TeamNewPipe/NewPipe) by Team NewPipe and contributors: the app this fork is built on
- [**usbdac**](https://github.com/johnneerdael/usbdac) by John Neerdael: the user-space USB Audio Class driver
- [**ExoPlayer**](https://github.com/google/ExoPlayer) by Google

RemixPipe is an unofficial fork and is not affiliated with Team NewPipe or YouTube.

## 📄 License

Like NewPipe, RemixPipe is free software under the [GNU General Public License v3.0](LICENSE) or later.
