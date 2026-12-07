# usbdac-player

Android playback bridge for the standard usbdac player. The corresponding
Android runtime and its dependencies must be resolved from the authenticated
GitHub Packages Maven repository at the version recorded in the packaged
`android-runtime-lock.json`. The lock is produced from the staged release.

Wire 1.5 adds a per-playback Android host DRM binding. An Application that
implements `RustPlatformDrmHost` can attach its ordinary Media3 DRM
configuration to each requested MediaItem and optionally provide its own
`DrmSessionManagerProvider`. License credentials and offline state stay with
the host. `PlatformDrmRoute::Android` uses normal Android playback without a
direct USB preference. A URI by itself does not supply a license configuration;
`PlatformDrmBinding::Media3Default` does not create one. Direct USB routing,
its Android fallback, and reporting remain subject to the platform player's
actual supported policy and retirement evidence.

`PlatformDrmPcmPolicy` defaults to permitting the same conversion and widening
as Kotlin's output policy, including the platform float-to-24 path. Applications
can explicitly restrict these permissions. Hardware volume is required by default;
setting `require_hardware_volume` to false explicitly permits fixed-level output.
Platform DRM snapshots are observed
diagnostics; unknown trust or a pending route does not authorize direct output.
