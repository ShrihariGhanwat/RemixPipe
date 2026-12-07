//! Internal Android playback bridge milestone. This is not a standard distribution.
extern crate self as usbdac_player;
#[cfg(target_os = "android")]
pub mod android;
mod error;
mod model;
pub use error::{
    ConfiguredPlaybackUnavailable, PlatformRestartFailureReason, PlaybackError, Result,
    SelectedOutputFailure, SelectedPlaybackError,
};
pub use model::{
    AndroidDigitalPolicy, AndroidPcmEndpointIntent, ConfiguredDrmRoute, ConfiguredDsdInputIntent,
    ConfiguredIecCodec, ConfiguredIecSelection, ConfiguredInputSettings, ConfiguredPcmOutput,
    ConfiguredPlaybackOptions, CustomIecIntent, DigitalConfirmation, DigitalFallback,
    DigitalPolicyIntent, DigitalPreservation,
};
pub use model::{
    CapabilityAvailability, CapabilitySnapshot, CloseOutcome, CloseReceipt, CommandId,
    DsdConversionExactness, DsdConversionPhase, DsdConversionSpanSnapshot, DsdConvertedPcmSnapshot,
    DsdCounterExactness, DsdOutputCounter, DsdPcmRoute, DsdSelectedTransport, DsdTransportIntent,
    OriginalDsdSnapshot, PlaybackSnapshot, PlaybackState, PositionPrecision, SelectedPcmTuple,
    SelectedProvenance, SelectedUsbPolicy, SelectedUsbSnapshot, SourceMediaHint, SourceSpec,
    TypedSource,
};
pub use model::{
    ConfiguredActualOutput, ConfiguredDependencySummary, ConfiguredDrmTarget,
    ConfiguredFrameDomain, ConfiguredLayoutEvidence, ConfiguredPayload, ConfiguredPcmKind,
    ConfiguredProcessing, ConfiguredProgressCertainty, ConfiguredRequestedDrm,
    ConfiguredRequestedPcm, ConfiguredRestoration, ConfiguredRouteEvidence, ConfiguredSecurity,
    ConfiguredSessionTrust, ConfiguredSignalBinding, ConfiguredSignalCodec,
    ConfiguredSignalDecoded, ConfiguredSignalLimitations, ConfiguredSignalPhase,
    ConfiguredSignalProgress, ConfiguredSignalRange, ConfiguredSignalRouting,
    ConfiguredSignalSnapshot, ConfiguredSignalTarget, ConfiguredSignalVolume,
    ConfiguredSourceRangeMapping, ConfiguredTargetEncoding, ConfiguredVolumeContinuity,
};
pub use model::{
    PlatformDrmBinding, PlatformDrmFallbackReason, PlatformDrmOutputRoute, PlatformDrmPcmPolicy,
    PlatformDrmRoute, PlatformDrmSnapshot, PlatformDrmTrust, PlatformDrmVisitDetail,
};

pub use model::{ControlKind, ControlOutcome, ControlResult};
