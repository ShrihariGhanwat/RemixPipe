use crate::{PlaybackError, Result};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct CommandId(pub(crate) i64);
impl CommandId {
    pub fn new(value: i64) -> Result<Self> {
        if value > 0 {
            Ok(Self(value))
        } else {
            Err(PlaybackError::InvalidInput)
        }
    }
    pub fn get(self) -> i64 {
        self.0
    }
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SourceSpec {
    uri: String,
}
impl SourceSpec {
    pub fn local_file(uri: impl Into<String>) -> Result<Self> {
        let uri = uri.into();
        if !uri.starts_with("file:///") || uri.len() > 32768 || uri.contains('\0') {
            return Err(PlaybackError::InvalidInput);
        }
        Ok(Self { uri })
    }
    pub fn uri(&self) -> &str {
        &self.uri
    }
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PlaybackState {
    Building,
    Built,
    Idle,
    Buffering,
    Ready,
    Ended,
    Closing,
    Retired,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PlaybackSnapshot {
    pub sequence: u64,
    pub state: PlaybackState,
    /// Stock Media3 position; millisecond precision, not an exact source clock.
    pub position_ms: u64,
    pub playing: bool,
}
/// Precision available at the bridge boundary, not a claim about decoder accuracy.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PositionPrecision {
    Milliseconds,
    Unavailable,
}
impl PlaybackSnapshot {
    pub fn position_precision(&self) -> PositionPrecision {
        PositionPrecision::Milliseconds
    }
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CapabilityAvailability {
    Incomplete,
    TargetUnavailable,
}
/// Conservative capability declaration for the internal first slice.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CapabilitySnapshot {
    pub availability: CapabilityAvailability,
    pub exact_source_position: PositionPrecision,
    /// Whether the adapter is offered; input-specific fidelity remains unqualified.
    pub recording_pcm32_offered: bool,
    pub full_retirement_receipt: bool,
}
impl CapabilitySnapshot {
    pub fn current_target() -> Self {
        let android = cfg!(target_os = "android");
        Self {
            availability: if android {
                CapabilityAvailability::Incomplete
            } else {
                CapabilityAvailability::TargetUnavailable
            },
            exact_source_position: PositionPrecision::Unavailable,
            recording_pcm32_offered: android,
            full_retirement_receipt: false,
        }
    }
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CloseOutcome {
    Succeeded,
    Failed,
    Unresolved,
}
/// Immutable outcome delivered to a close caller. A deadline is not a cleanup receipt.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CloseReceipt {
    Terminal(CloseOutcome),
    CallerDeadlineUnresolved,
}

/// Strict direct USB selection policy; conversion is always explicit.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SelectedUsbPolicy {
    pub allow_conversion: bool,
    pub allow_widening: bool,
    pub require_hardware_volume: bool,
}
impl Default for SelectedUsbPolicy {
    fn default() -> Self {
        Self {
            allow_conversion: false,
            allow_widening: false,
            require_hardware_volume: true,
        }
    }
}
/// Actual negotiated tuple, distinct from a static platform capability.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SelectedPcmTuple {
    pub sample_rate: u32,
    pub channels: u8,
    pub valid_bits: u8,
    pub subslot_bytes: u8,
    pub encoding: String,
    pub counter_rate_hz: Option<u32>,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SelectedProvenance {
    NativeSession,
    SoftwareTransport,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SelectedUsbSnapshot {
    pub sequence: u64,
    pub provenance: SelectedProvenance,
    pub decision_kind: String,
    pub requested: SelectedPcmTuple,
    pub wire: SelectedPcmTuple,
    pub conversion: Option<String>,
    pub reason: String,
    pub guarantee: String,
    pub route: Option<String>,
    pub rejections: Vec<String>,
    pub source_channels: Vec<String>,
    pub producer_channels: Vec<String>,
    pub wire_channels: Vec<String>,
    pub wire_to_input: Vec<u8>,
    /// Active or unresolved; terminal close outcome is delivered separately.
    pub retirement: String,
}

/// Explicit original-DSD transport intent. No PCM or IEC fallback is authorized.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DsdTransportIntent {
    Preserve,
    NativeOnly,
    DopOnly,
    ConvertPcm,
}
/// Ordinary PCM route used by the same DSD-enabled player.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DsdPcmRoute {
    Android,
    SelectedUsb(SelectedUsbPolicy),
}
impl DsdTransportIntent {
    #[cfg(target_os = "android")]
    pub(crate) fn wire(self) -> u64 {
        match self {
            Self::Preserve => 1,
            Self::NativeOnly => 2,
            Self::DopOnly => 3,
            Self::ConvertPcm => 4,
        }
    }
}

/// Original-bit source progress; this is not presented-position evidence.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OriginalDsdSnapshot {
    pub sequence: u64,
    pub occurrence: String,
    pub queue_occurrence: String,
    pub observer: String,
    pub period_window_sequence: i64,
    pub track: String,
    pub descriptor_revision: u64,
    pub seek_generation: u64,
    pub source_identity: String,
    pub source_epoch: u64,
    pub plan_revision: u64,
    pub bit_rate_hz: u32,
    pub channels: Vec<String>,
    pub valid_bits: u64,
    pub first_bit: u64,
    pub consumed_bits: u64,
    pub non_source_tail_bits: u8,
    pub source_ended: bool,
    pub presentation_ended: bool,
    pub transport: Option<DsdSelectedTransport>,
    pub output_counter: Option<DsdOutputCounter>,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DsdSelectedTransport {
    pub target: String,
    pub wire_rate_hz: u32,
    pub wire_slot_bytes: u8,
    pub wire_order: Vec<String>,
    pub wire_to_source: Vec<u8>,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DsdOutputCounter {
    pub accepted_producer_byte_frames: u64,
    pub played_byte_frames: u64,
    pub counter_rate_hz: u32,
    pub exactness: DsdCounterExactness,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DsdCounterExactness {
    OutputCounterEstimate,
}
/// Conversion timeline spans remain unavailable until converter mapping is proven.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DsdConversionExactness {
    Unavailable,
    TimelineInterval,
}
/// A rational timeline span; it does not describe unique bits consumed by a PCM sample.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DsdConversionPhase {
    ReplayHistory,
    Presentation,
    ConverterDrain,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DsdConversionSpanSnapshot {
    pub source_epoch: u64,
    pub span_id: u64,
    pub converter_settings: String,
    pub source_bit_rate_hz: u32,
    pub pcm_rate_hz: u32,
    pub algorithmic_delay_byte_frames: u32,
    pub replay_origin_bit: u64,
    pub discarded_pcm_prefix: u64,
    pub pcm_start_frame: u64,
    pub pcm_frame_count: u32,
    pub source_valid_bit_start: u64,
    pub source_valid_bit_end_exclusive: u64,
    /// Fractions use `pcm_rate_hz` as denominator.
    pub start_remainder: u64,
    pub end_remainder: u64,
    pub phase: DsdConversionPhase,
    pub exactness: DsdConversionExactness,
}

/// Fully accounted converted-PCM producer span, with acceptance unavailable when null.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DsdConvertedPcmSnapshot {
    pub source: OriginalDsdSnapshot,
    pub span: DsdConversionSpanSnapshot,
    pub accepted_producer_pcm_frames: Option<u32>,
    pub discarded_pcm_frames: Option<u32>,
    pub span_retired: bool,
    pub conversion_ended: bool,
}

/// Explicit stock-media hint, including manifests whose URLs have no suffix.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SourceMediaHint {
    Auto,
    Hls,
    Dash,
    SmoothStreaming,
    Rtsp,
}
impl SourceMediaHint {
    #[cfg(target_os = "android")]
    pub(crate) fn wire(self) -> u8 {
        match self {
            Self::Auto => 0,
            Self::Hls => 1,
            Self::Dash => 2,
            Self::SmoothStreaming => 3,
            Self::Rtsp => 4,
        }
    }
}
/// Source URI and media hint. Content URI grants remain owned by the Android host.
#[derive(Clone, Eq, PartialEq)]
pub struct TypedSource {
    uri: String,
    kind: u8,
    hint: SourceMediaHint,
}
impl TypedSource {
    pub fn local_file(uri: impl Into<String>, hint: SourceMediaHint) -> Result<Self> {
        Self::new(uri.into(), 0, hint)
    }
    pub fn content_uri(uri: impl Into<String>, hint: SourceMediaHint) -> Result<Self> {
        Self::new(uri.into(), 1, hint)
    }
    pub fn network_uri(uri: impl Into<String>, hint: SourceMediaHint) -> Result<Self> {
        let uri = uri.into();
        let kind = if uri.starts_with("rtsp://") || uri.starts_with("rtspt://") {
            3
        } else {
            2
        };
        Self::new(uri, kind, hint)
    }
    fn new(uri: String, kind: u8, hint: SourceMediaHint) -> Result<Self> {
        let valid_scheme = match kind {
            0 => uri.starts_with("file:///"),
            1 => uri.starts_with("content://"),
            2 => uri.starts_with("http://") || uri.starts_with("https://"),
            3 => uri.starts_with("rtsp://") || uri.starts_with("rtspt://"),
            _ => false,
        };
        if !valid_scheme
            || uri.len() > 32768
            || uri.contains('\0')
            || (kind == 3 && !matches!(hint, SourceMediaHint::Auto | SourceMediaHint::Rtsp))
            || (kind != 3 && hint == SourceMediaHint::Rtsp)
        {
            return Err(PlaybackError::InvalidInput);
        }
        Ok(Self { uri, kind, hint })
    }
    pub fn uri(&self) -> &str {
        &self.uri
    }
    #[cfg(target_os = "android")]
    pub(crate) fn kind(&self) -> u8 {
        self.kind
    }
    pub fn media_hint(&self) -> SourceMediaHint {
        self.hint
    }
}

impl std::fmt::Debug for TypedSource {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TypedSource")
            .field("uri", &"<redacted>")
            .field("kind", &self.kind)
            .field("hint", &self.hint)
            .finish()
    }
}
/// Platform Widevine direct PCM is optional; ordinary Android DRM needs no direct opt-in.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PlatformDrmRoute {
    Android,
    DirectUsbPreferPlatformSecurity,
    DirectUsbPreferL3,
}

/// An ApplicationHost binding attaches the caller's DRM configuration to each MediaItem.
/// Media3Default provides no license configuration: a URI alone does not configure DRM.
/// A host binding may itself choose Media3's standard provider and ordinary licensing.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PlatformDrmBinding {
    Media3Default,
    ApplicationHost,
}

/// Direct-route PCM conversion permissions; defaults match Kotlin's OutputPolicy.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PlatformDrmPcmPolicy {
    pub allow_conversion: bool,
    pub allow_widening: bool,
    pub require_hardware_volume: bool,
    pub allow_float_to_24: bool,
}
impl Default for PlatformDrmPcmPolicy {
    fn default() -> Self {
        Self {
            allow_conversion: true,
            allow_widening: true,
            require_hardware_volume: true,
            allow_float_to_24: true,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PlatformDrmTrust {
    Unknown,
    ClearPcm,
    SecureDecoderRequired,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PlatformDrmOutputRoute {
    Pending,
    DirectUsb,
    Android,
    HandingBack,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PlatformDrmFallbackReason {
    SecureDecoderRequired,
    SessionUnavailable,
    DirectFormatUnsupported,
    DirectOpenFailed,
    DirectWriteFailed,
    UsbDetached,
    RouteUnavailable,
    Other,
}
/// An observed report; absent fields and unknown trust are not evidence of direct eligibility.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PlatformDrmSnapshot {
    pub occurrence_id: u64,
    pub selection_revision: u64,
    pub scheme: String,
    pub mime_type: Option<String>,
    pub trust: PlatformDrmTrust,
    pub output: PlatformDrmOutputRoute,
    /// Count for the current binding, not a visit-wide accepted interval.
    pub accepted_direct_frames: u64,
    pub fallback_reason: Option<PlatformDrmFallbackReason>,
    pub decoder_name: Option<String>,
    pub pcm_encoding: Option<u32>,
    pub pcm_rate: Option<u32>,
    pub pcm_channels: Option<u8>,
    pub hand_back: Option<String>,
    pub android_route: Option<String>,
    pub volume_continuity: Option<String>,
}

/// Configured output intent; actual route and qualification remain Android-owned.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AndroidPcmEndpointIntent {
    SystemDefault,
    SelectedDigital,
    SelectedDigitalWithPcm16Conversion,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ConfiguredPcmOutput {
    Android(AndroidPcmEndpointIntent),
    SelectedUsb(SelectedUsbPolicy),
    PreferredUsb(SelectedUsbPolicy),
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DigitalConfirmation {
    Strict,
    Observational,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DigitalPreservation {
    RequireOriginal,
    AllowListedFallbacks,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum DigitalFallback {
    DecodedPcm,
    Core,
    Downmix,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DigitalPolicyIntent {
    pub confirmation: DigitalConfirmation,
    pub preservation: DigitalPreservation,
    pub fallbacks: Vec<DigitalFallback>,
    pub allow_pcm16_conversion: bool,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AndroidDigitalPolicy {
    Disabled,
    Encoded(DigitalPolicyIntent),
}
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum ConfiguredIecCodec {
    Ac3,
    Eac3Base,
}
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CustomIecIntent {
    pub enabled: bool,
    pub codecs: Vec<ConfiguredIecCodec>,
}
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum ConfiguredIecSelection {
    #[default]
    Disabled,
    PreferPlatformThenIec(Vec<ConfiguredIecCodec>),
    PreferIecThenPlatform(Vec<ConfiguredIecCodec>),
    RequireIec(Vec<ConfiguredIecCodec>),
}
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ConfiguredDsdInputIntent {
    #[default]
    StandardPcmDefault,
    ConvertPcm,
    Preserve,
    NativeOnly,
    DopOnly,
}
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ConfiguredDrmRoute {
    #[default]
    FollowPcm,
    DirectUsbPreferPlatformSecurity,
    DirectUsbPreferL3,
    Android,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConfiguredInputSettings {
    pub dsd: ConfiguredDsdInputIntent,
    pub drm_binding: PlatformDrmBinding,
    pub drm_route: ConfiguredDrmRoute,
    pub drm_pcm_policy: PlatformDrmPcmPolicy,
    pub direct_audio_mime_types: Vec<String>,
}
impl Default for ConfiguredInputSettings {
    fn default() -> Self {
        Self {
            dsd: ConfiguredDsdInputIntent::StandardPcmDefault,
            drm_binding: PlatformDrmBinding::Media3Default,
            drm_route: ConfiguredDrmRoute::FollowPcm,
            drm_pcm_policy: PlatformDrmPcmPolicy {
                allow_conversion: false,
                allow_widening: false,
                require_hardware_volume: false,
                allow_float_to_24: false,
            },
            direct_audio_mime_types: Vec::new(),
        }
    }
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConfiguredPlaybackOptions {
    pub pcm: ConfiguredPcmOutput,
    pub digital: AndroidDigitalPolicy,
    /// Confirmation for a selected digital PCM endpoint, also used by encoded policy.
    pub pcm_confirmation: DigitalConfirmation,
    pub custom_iec: CustomIecIntent,
    pub iec_selection: ConfiguredIecSelection,
    pub input: ConfiguredInputSettings,
}
impl Default for ConfiguredPlaybackOptions {
    fn default() -> Self {
        Self {
            pcm: ConfiguredPcmOutput::Android(AndroidPcmEndpointIntent::SystemDefault),
            digital: AndroidDigitalPolicy::Disabled,
            pcm_confirmation: DigitalConfirmation::Strict,
            custom_iec: CustomIecIntent::default(),
            iec_selection: ConfiguredIecSelection::Disabled,
            input: ConfiguredInputSettings::default(),
        }
    }
}

/// Sanitized detail for a single protected-output visit, separate from the 1.5 report.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PlatformDrmVisitDetail {
    pub occurrence: u64,
    pub selection_revision: u64,
    pub visit_revision: Option<u64>,
    pub physical_leg_revision: Option<u64>,
    pub reason_code: Option<String>,
    pub unplayed_direct_frames: Option<u64>,
    pub position_continuity: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ControlKind {
    PlayerGain,
    PlayerMute,
    DeviceLevel,
    DeviceMute,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ControlOutcome {
    Applied,
    Unsupported,
    Unavailable,
    Rejected,
    Stale,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ControlResult {
    pub command_id: CommandId,
    pub intent_revision: u64,
    pub control: ControlKind,
    pub outcome: ControlOutcome,
}

/// One coherent configured Player checkpoint; identifiers are diagnostic only.
#[derive(Clone, Debug, PartialEq)]
pub struct ConfiguredSignalSnapshot {
    pub revision: u64,
    pub active: bool,
    pub terminal: bool,
    pub binding: Option<ConfiguredSignalBinding>,
    pub routing: Option<ConfiguredSignalRouting>,
    pub decoded: Option<ConfiguredSignalDecoded>,
    pub target: Option<ConfiguredSignalTarget>,
    pub progress: Option<ConfiguredSignalProgress>,
    pub volume: Option<ConfiguredSignalVolume>,
    pub codec: Option<ConfiguredSignalCodec>,
    pub limitations: Option<ConfiguredSignalLimitations>,
}
#[derive(Clone, Debug, PartialEq)]
pub struct ConfiguredSignalBinding {
    pub visit: u64,
    pub selection_revision: u64,
    pub configuration_revision: Option<u64>,
    pub ledger_epoch: Option<u64>,
    pub output_epoch: Option<u64>,
    pub volume_generation: Option<u64>,
}
macro_rules! configured_enum { ($name:ident { $($variant:ident),+ $(,)? }) => { #[derive(Clone, Copy, Debug, Eq, PartialEq)] pub enum $name { $($variant),+ } }; }
configured_enum!(ConfiguredRequestedPcm {
    AndroidSystem,
    SelectedDigital,
    UsbPreferred,
    UsbRequired
});
configured_enum!(ConfiguredRequestedDrm {
    FollowPcm,
    Android,
    UsbPlatformSecurity,
    UsbPreferL3
});
configured_enum!(ConfiguredSecurity {
    PlatformDefault,
    PreferL3
});
configured_enum!(ConfiguredDrmTarget {
    Android,
    SelectedDigital,
    UsbPreferred,
    UsbRequired
});
configured_enum!(ConfiguredSessionTrust {
    Unknown,
    ReadablePcm,
    SecureDecoderRequired
});
configured_enum!(ConfiguredActualOutput {
    DirectUsb,
    AndroidSystem,
    SelectedDigital
});
configured_enum!(ConfiguredSignalPhase {
    Pending,
    Active,
    Draining,
    Retiring,
    Waiting,
    Ended,
    Failed,
    Unresolved
});
#[derive(Clone, Debug, PartialEq)]
pub struct ConfiguredSignalRouting {
    pub requested_pcm: ConfiguredRequestedPcm,
    pub requested_drm: ConfiguredRequestedDrm,
    pub requested_security: ConfiguredSecurity,
    pub effective_pcm: Option<ConfiguredRequestedPcm>,
    pub effective_drm_target: Option<ConfiguredDrmTarget>,
    pub effective_security: Option<ConfiguredSecurity>,
    pub session_trust: Option<ConfiguredSessionTrust>,
    pub actual_output: Option<ConfiguredActualOutput>,
    pub phase: ConfiguredSignalPhase,
}
configured_enum!(ConfiguredPcmKind {
    SignedInteger,
    IeeeFloat
});
configured_enum!(ConfiguredLayoutEvidence {
    SourceHeader,
    DecoderLayout,
    TrustedCaller,
    Unknown
});
#[derive(Clone, Debug, PartialEq)]
pub struct ConfiguredSignalDecoded {
    pub kind: ConfiguredPcmKind,
    pub container_bits: u8,
    pub valid_bits: Option<u8>,
    pub source_valid_bits: Option<u8>,
    pub rate_hz: u32,
    pub channels: u8,
    pub layout: Option<Vec<String>>,
    pub layout_evidence: Option<ConfiguredLayoutEvidence>,
}
configured_enum!(ConfiguredTargetEncoding {
    PcmSigned,
    PcmUnsigned8,
    PcmFloat32,
    Dop,
    NativeDsd,
    PlatformEncoded
});
configured_enum!(ConfiguredRouteEvidence {
    DirectAttachment,
    ObservedAudioTrack,
    RequestOnly,
    Unknown
});
#[derive(Clone, Debug, PartialEq)]
pub struct ConfiguredSignalTarget {
    pub encoding: ConfiguredTargetEncoding,
    pub rate_hz: Option<u32>,
    pub counter_rate_hz: Option<u32>,
    pub channels: u8,
    pub slot_bytes: Option<u8>,
    pub valid_bits: Option<u8>,
    pub layout: Option<Vec<String>>,
    pub observed_route: Option<String>,
    pub route_evidence: Option<ConfiguredRouteEvidence>,
}
configured_enum!(ConfiguredFrameDomain {
    Source,
    Playable,
    Transform,
    Wire,
    Android
});
#[derive(Clone, Debug, PartialEq)]
pub struct ConfiguredSignalRange {
    pub domain: ConfiguredFrameDomain,
    pub epoch: u64,
    pub start: u64,
    pub end_exclusive: u64,
}
configured_enum!(ConfiguredProgressCertainty {
    ExactAcceptance,
    AcceptanceUnknown,
    PresentationEstimate,
    PresentationUnknown,
    Unavailable
});
#[derive(Clone, Debug, PartialEq)]
pub struct ConfiguredDependencySummary {
    pub source: Option<ConfiguredSignalRange>,
    pub playable: Option<ConfiguredSignalRange>,
    pub generated: Option<ConfiguredSignalRange>,
    pub accepted: Option<ConfiguredSignalRange>,
    pub shared_dependencies: bool,
    pub terminal: bool,
}
#[derive(Clone, Debug, PartialEq)]
pub struct ConfiguredSignalProgress {
    pub source: Option<ConfiguredSignalRange>,
    pub playable: Option<ConfiguredSignalRange>,
    pub generated: Option<ConfiguredSignalRange>,
    pub accepted: Option<ConfiguredSignalRange>,
    pub presented: Option<ConfiguredSignalRange>,
    pub pending_frames: Option<u64>,
    pub certainty: ConfiguredProgressCertainty,
    pub summaries: Vec<ConfiguredDependencySummary>,
}
configured_enum!(ConfiguredVolumeContinuity {
    RetainedHardware,
    LimitedHardwareGain,
    BestEffortOtherRoute
});
configured_enum!(ConfiguredRestoration {
    NotRequested,
    Kept,
    OwnedSession,
    Deferred,
    Complete,
    Unavailable,
    Unresolved
});
#[derive(Clone, Debug, PartialEq)]
pub struct ConfiguredSignalVolume {
    pub player_gain: Option<f64>,
    pub device_level: Option<f64>,
    pub muted: Option<bool>,
    pub duck: Option<f64>,
    pub desired_db: Option<f64>,
    pub observed_db: Option<f64>,
    pub continuity: Option<ConfiguredVolumeContinuity>,
    pub restoration: Option<ConfiguredRestoration>,
}
configured_enum!(ConfiguredProcessing {
    None,
    BitExactRepack,
    LosslessConversion,
    LossyConversion,
    Unknown
});
configured_enum!(ConfiguredPayload {
    DecodedChannelPcm,
    PlatformEncodedOriginal,
    CustomIec
});
#[derive(Clone, Debug, PartialEq)]
pub struct ConfiguredSignalCodec {
    pub input_mime: Option<String>,
    pub decoder: Option<String>,
    pub engine_version: Option<String>,
    pub settings: Option<String>,
    pub processing: Option<ConfiguredProcessing>,
    pub payload: Option<ConfiguredPayload>,
    pub joc_metadata_present: Option<bool>,
    pub receiver_atmos: Option<bool>,
}
configured_enum!(ConfiguredSourceRangeMapping {
    FramePreserving,
    CoobservedSharedDependencies,
    Unavailable
});
#[derive(Clone, Debug, PartialEq)]
pub struct ConfiguredSignalLimitations {
    pub codes: Vec<String>,
    pub omitted_summary_count: u64,
    pub accepted_presentation_unknown: Option<bool>,
    pub source_range_mapping: Option<ConfiguredSourceRangeMapping>,
}
