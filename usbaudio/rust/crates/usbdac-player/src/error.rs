use std::fmt;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PlaybackError {
    InvalidInput,
    NotBuilt,
    QueueOverflow,
    RuntimeUnavailable,
    IncompatibleRuntime,
    UnsupportedCapability,
    StaleBinding,
    ConfiguredUnavailable(ConfiguredPlaybackUnavailable),
    BridgeFailed,
    /// An unexpected Java throwable is preserved for the JVM, rather than mapped as an ordinary command failure.
    JavaExceptionPending,
    PlayerFailure(i32),
    ResourceLimit,
    TargetUnavailable,
    RetirementUnresolved,
    PlatformRestartFailed {
        reason: PlatformRestartFailureReason,
        original_error_code: Option<i32>,
    },
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PlatformRestartFailureReason {
    OutputRetirementUnavailable,
    OutputRetirementDeadline,
    StopDispatchUnavailable,
    ResourceRetirementUnavailable,
    DecoderRetirementFailed,
    RetirementDeadline,
    RebuildUnavailable,
    TrackRestorationUnavailable,
    SourceContinuationUnavailable,
    Other,
}
pub type Result<T> = std::result::Result<T, PlaybackError>;
impl fmt::Display for PlaybackError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for PlaybackError {}
#[cfg(target_os = "android")]
impl From<jni::errors::Error> for PlaybackError {
    fn from(_: jni::errors::Error) -> Self {
        Self::BridgeFailed
    }
}

/// Typed selected-output outcomes for the additive selected polling API.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SelectedOutputFailure {
    PermissionRequired,
    DeviceLost,
    Unsupported,
    Unavailable,
    NoCompatibleAudioTrack,
    PolicyOrRouteBlocked,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SelectedPlaybackError {
    Playback(PlaybackError),
    Output(SelectedOutputFailure),
}
impl std::fmt::Display for SelectedPlaybackError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for SelectedPlaybackError {}

/// A configured request was understood but its host-owned capability is unavailable.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ConfiguredPlaybackUnavailable {
    MissingHost,
    RouteMissing,
    RouteExpired,
    UnsupportedPolicy,
    UnsupportedCodec,
    IecDisabled,
    QualificationMissing,
    IncompatibleRuntime,
}
