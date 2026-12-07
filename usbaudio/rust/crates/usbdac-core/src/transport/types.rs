use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DsdTransportMode {
    None,
    DoP,
    Native,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PcmEncoding {
    Signed,
    Unsigned8,
    Float32,
}

impl PcmEncoding {
    pub(super) fn format_tag(self) -> u16 {
        match self {
            Self::Signed => FORMAT_TAG_PCM,
            Self::Unsigned8 => FORMAT_TAG_PCM8,
            Self::Float32 => FORMAT_TAG_IEEE_FLOAT,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PlaybackFormat {
    pub pcm_encoding: PcmEncoding,
    pub sample_rate: u32,
    pub bit_depth: u8,
    pub channels: u16,
    pub is_dop: bool,
    pub dsd_transport: DsdTransportMode,
    /// DSD 1-bit sample rate (e.g. 2_822_400 for DSD64). Set only when
    /// dsd_transport == Native. The wire rate is computed as
    /// `dsd_bit_rate / (8 * subslot_size)` after the alt-setting is chosen.
    pub dsd_bit_rate: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DacMode {
    FullControl,
    FixedClock,
    AdaptiveStreaming,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum EngineState {
    Idle,
    UsbInit,
    UsbReady,
    Streaming,
    Error,
    Fallback,
}

#[derive(Debug, Clone)]
pub(super) struct LifecycleState {
    pub(super) engine_state: EngineState,
    pub(super) reason: Option<String>,
}

impl Default for LifecycleState {
    fn default() -> Self {
        Self {
            engine_state: EngineState::Idle,
            reason: None,
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct SessionState {
    pub(super) device: UsbDevice,
    pub(super) requested_playback_format: Option<PlaybackFormat>,
    pub(super) playback_format: Option<PlaybackFormat>,
    /// Exact UAC2 alternate proved after the negotiated clock settled.
    pub(super) negotiated_uac2_alternate: Option<super::uac2_live_alternate::Uac2LiveAlternate>,
    pub(super) negotiated_layout_candidate: Option<IsoStreamCandidate>,
    pub(super) negotiated_layout_map: Option<crate::ChannelMap>,
    pub(super) negotiated_dsd_raw_map: Option<crate::ChannelMap>,
    pub(super) negotiated_layout_owner: Option<Arc<DeviceHandle<Context>>>,
    pub(super) lock_requested: bool,
    pub(super) stream_active: bool,
    pub(super) capability_model: Option<CapabilityModel>,
    pub(super) clock_status: Option<ClockStatus>,
    pub(super) clock_control_attempted: bool,
    pub(super) clock_control_succeeded: bool,
    pub(super) clock_verification_passed: bool,
    pub(super) dac_mode: DacMode,
    pub(super) last_error: Option<String>,
    pub(super) direct_mode_refusal_reason: Option<String>,
    pub(super) usb_stream_stable: bool,
    pub(super) bit_perfect_verified: bool,
    pub(super) software_volume_active: bool,
    /// The open stream runs an asynchronous endpoint that has no explicit
    /// feedback endpoint (`DacConfig::allow_unsynchronized_async`): host-paced
    /// at the nominal rate, never bit-perfect.
    pub(super) unsynchronized_async: bool,
    /// The open PCM stream runs on an alternate with fewer significant bits
    /// than the request (`capabilities::pcm_request_depth`): the encoder drops
    /// the request's low bits, so the stream is never bit-perfect.
    pub(super) pcm_truncated: bool,
    pub(super) hardware_volume_control: Option<HardwareVolumeRoute>,
    pub(super) hardware_volume_generation: u64,
    pub(super) hardware_volume_error: Option<String>,
    /// The last level read from or written to the DAC.
    pub(super) hardware_volume_state: Option<crate::volume::VolumeState>,
    /// What the start-up volume step did, for the route it ran on.
    pub(super) startup_volume: Option<StartupVolumeStatus>,
    pub(super) runtime_stats: Option<Arc<RuntimeStats>>,
    /// Routes that have supplied timely reports in OUT service interval units.
    pub(super) service_interval_feedback_routes: Arc<Mutex<HashSet<FeedbackTimebaseRoute>>>,
    /// Scoped to this opened physical session, AC interface and clock entity.
    pub(super) unreadable_clocks: Arc<Mutex<std::collections::HashMap<(u8, u8), u8>>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct FeedbackTimebaseRoute {
    configuration: u8,
    interface: u8,
    alternate: u8,
    out_endpoint: u8,
    out_interval_us: u32,
    in_endpoint: u8,
    in_interval_us: u32,
    in_isochronous: bool,
}

impl FeedbackTimebaseRoute {
    pub(super) fn new(candidate: &IsoStreamCandidate, feedback: FeedbackEndpoint) -> Self {
        Self {
            configuration: candidate.configuration_number,
            interface: candidate.interface_number,
            alternate: candidate.alt_setting,
            out_endpoint: candidate.endpoint_address,
            out_interval_us: candidate.service_interval_us,
            in_endpoint: feedback.address,
            in_interval_us: feedback.service_interval_us,
            in_isochronous: feedback.transfer_type == TransferType::Isochronous,
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct ClockStatus {
    pub(super) reported_sample_rate: Option<u32>,
}

#[derive(Debug, Clone)]
pub(super) struct ClockApplyOutcome {
    pub(super) clock_ok: bool,
    pub(super) rate_verified: bool,
    pub(super) reported_sample_rate: Option<u32>,
    pub(super) known_mismatch: bool,
    pub(super) set_cur_succeeded: bool,
    pub(super) write_attempted: bool,
    pub(super) uncertain_write_seen: bool,
    /// Clock Validity read FALSE once the rate was in place. ALSA fails the
    /// open (clock.c:692-694, -ENXIO); no fallback may soften it.
    pub(super) clock_invalid: bool,
    /// The rate read back exact once programmed, but Clock Validity could
    /// not be established: the advertised control did not answer or uses a
    /// reserved encoding. ALSA fails the open on it (clock.c:279-287,
    /// 692-694) (CLK2-2).
    pub(super) validity_unestablished: bool,
    pub(super) message: Option<String>,
}

/// One Feature Unit of a [`HardwareVolumeRoute`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HardwareVolumeControl {
    pub(super) interface_number: u8,
    pub(super) feature_unit_id: u8,
    pub(super) protocol: AudioControlProtocol,
    pub(super) volume_channels: Vec<u16>,
    pub(super) ranges: Vec<RawRange>,
    pub(super) mute_channel: Option<u16>,
    pub(super) min_volume_raw: i16,
    pub(super) max_volume_raw: i16,
    pub(super) resolution_raw: i16,
    /// The dB scale of this unit where an ALSA correction gives it one
    /// (VOL-6); `None` follows the device's quirks (`playback_volume_curve`).
    pub(super) curve_override: Option<VolumeCurve>,
    /// The RANGE the DAC reported, where an ALSA correction replaced it in
    /// `ranges`: a level read back within it (below a raised minimum, say)
    /// is the DAC's own state, not an error.
    pub(super) device_ranges: Option<Vec<RawRange>>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct CapabilityModel {
    /// Every playback OUT alternate in the claimed descriptor snapshot parsed successfully.
    pub(super) exclusion_snapshot_complete: bool,
    /// Physical Other aliases whose descriptors prove they never carry PCM.
    pub(super) native_only_aliases: Vec<(u8, u8, u8)>,
    /// UAC1 Type-I alternates whose complete descriptor rate list was verified.
    pub(super) complete_uac1_rate_alternates: Vec<(u8, u8, u8)>,
    pub(super) supported_sample_rates: Vec<u32>,
    pub(super) alt_settings: Vec<crate::capabilities::AltSetting>,
    pub(super) link_speed: Option<crate::capabilities::LinkSpeed>,
}

#[derive(Debug, Clone)]
pub(super) struct IsoStreamCandidate {
    pub(super) configuration_number: u8,
    pub(super) interface_number: u8,
    pub(super) alt_setting: u8,
    pub(super) endpoint_address: u8,
    pub(super) endpoint_interval: u8,
    pub(super) service_interval_us: u32,
    pub(super) usb_speed: Speed,
    pub(super) max_packet_bytes: usize,
    pub(super) sync_type: SyncType,
    pub(super) usage_type: UsageType,
    pub(super) format_tag: u16,
    pub(super) uac2_formats: Option<u32>,
    pub(super) native_dsd: Option<NativeDsdProfile>,
    pub(super) channels: u16,
    pub(super) subslot_size: u8,
    pub(super) bit_resolution: u8,
    pub(super) sample_rates: Vec<u32>,
    pub(super) refresh: u8,
    pub(super) synch_address: u8,
    pub(super) feedback_endpoint: Option<FeedbackEndpoint>,
    pub(super) implicit_feedback: Option<ImplicitFeedbackSource>,
    /// bTerminalLink from the AS_GENERAL descriptor, used to trace the
    /// UAC2 topology to the correct Clock Entity.
    pub(super) terminal_link: Option<u8>,
    pub(super) is_uac1: bool,
    /// The device sends this alternate's PCM subslots most-significant byte
    /// first (`encode::big_endian_pcm_alternate`); the encoder swaps each
    /// subslot after packing it little-endian.
    pub(super) pcm_big_endian: bool,
}

/// A proven audio IN source; mutually exclusive with the explicit feedback pipe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ImplicitFeedbackSource {
    pub(super) interface_number: u8,
    pub(super) alt_setting: u8,
    pub(super) address: u8,
    pub(super) bytes_per_frame: usize,
    pub(super) service_interval_us: u32,
    pub(super) max_packet_bytes: usize,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct FeedbackEndpoint {
    pub(super) refresh: u8,
    pub(super) address: u8,
    pub(super) transfer_type: TransferType,
    pub(super) interval: u8,
    pub(super) service_interval_us: u32,
    pub(super) max_packet_bytes: usize,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct AudioControlClock {
    pub(super) interface_number: u8,
    pub(super) clock_id: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct SamplingFrequencySubrange {
    pub(super) min: u32,
    pub(super) max: u32,
    pub(super) res: u32,
}

#[derive(Debug, Clone)]
pub(super) struct StreamingInterfaceFormat {
    pub(super) format_tag: u16,
    pub(super) uac2_formats: Option<u32>,
    pub(super) native_dsd: Option<NativeDsdProfile>,
    pub(super) channels: u16,
    pub(super) subslot_size: u8,
    pub(super) bit_resolution: u8,
    pub(super) terminal_link: Option<u8>,
    pub(super) is_uac1: bool,
    pub(super) sample_rate_ranges: Vec<SamplingFrequencySubrange>,
}

/// Why no alternate setting could be selected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SelectError {
    /// Nothing carries the requested format.
    NoMatch(String),
    Claim(String),
    Control(String),
    /// The only alternate settings that carry it are asynchronous endpoints with
    /// no explicit feedback endpoint, which would need implicit feedback, and
    /// `allow_unsynchronized_async` is off.
    ImplicitFeedback(String),
}

impl SelectError {
    pub(crate) fn message(&self) -> &str {
        match self {
            Self::NoMatch(message)
            | Self::Claim(message)
            | Self::Control(message)
            | Self::ImplicitFeedback(message) => message,
        }
    }

    pub(crate) fn into_error(self, offered: Vec<crate::capabilities::AltSetting>) -> crate::Error {
        match self {
            Self::Claim(reason) => crate::Error::Claim(reason),
            Self::Control(reason) => crate::Error::Control(reason),
            Self::NoMatch(reason) => crate::Error::Unsupported { reason, offered },
            Self::ImplicitFeedback(_) => crate::Error::ImplicitFeedbackUnsupported,
        }
    }
}

/// What to do with an isochronous OUT endpoint, by how it is synchronised.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EndpointAdmission {
    Admit,
    /// Declares a feedback endpoint that could not be resolved: malformed, never
    /// streamed.
    SkipMalformed,
    /// Asynchronous with no explicit feedback endpoint (it would need implicit
    /// feedback) and the configuration does not allow streaming it at the
    /// nominal rate.
    RefuseUnsynchronized,
}

/// The admission rule for an OUT endpoint. Only an asynchronous endpoint needs a
/// feedback endpoint to be paced correctly: adaptive and synchronous endpoints
/// follow the host's packet timing.
pub(crate) fn admit_endpoint(
    sync_type: SyncType,
    synch_address: u8,
    feedback_resolved: bool,
    allow_unsynchronized_async: bool,
) -> EndpointAdmission {
    if feedback_resolved {
        return EndpointAdmission::Admit;
    }
    if synch_address != 0 {
        return EndpointAdmission::SkipMalformed;
    }
    if sync_type == SyncType::Asynchronous && !allow_unsynchronized_async {
        return EndpointAdmission::RefuseUnsynchronized;
    }
    EndpointAdmission::Admit
}

/// How the transport paces an endpoint it admits (see [`admit_endpoint`]).
/// Only an asynchronous endpoint polls its feedback endpoint (a feedback
/// endpoint declared next to an adaptive or synchronous one is ignored), and
/// anything with no feedback to follow runs at the nominal rate. This labels
/// that; it decides nothing.
pub(crate) fn admitted_pacing(
    sync_type: SyncType,
    feedback_endpoint: Option<u8>,
) -> crate::capabilities::Pacing {
    use crate::capabilities::Pacing;
    match (sync_type, feedback_endpoint) {
        (SyncType::Asynchronous, Some(endpoint)) => Pacing::ExplicitFeedback { endpoint },
        (SyncType::Adaptive, _) => Pacing::Adaptive,
        (SyncType::Synchronous, _) => Pacing::Synchronous,
        (SyncType::Asynchronous, None) | (SyncType::NoSync, _) => Pacing::Unsynchronized,
    }
}

/// The pacing a stream on an endpoint would have, or `None` when
/// [`admit_endpoint`] would not let it stream with this configuration.
pub(crate) fn endpoint_pacing(
    sync_type: SyncType,
    synch_address: u8,
    feedback_endpoint: Option<u8>,
    allow_unsynchronized_async: bool,
) -> Option<crate::capabilities::Pacing> {
    match admit_endpoint(
        sync_type,
        synch_address,
        feedback_endpoint.is_some(),
        allow_unsynchronized_async,
    ) {
        EndpointAdmission::Admit => Some(admitted_pacing(sync_type, feedback_endpoint)),
        EndpointAdmission::SkipMalformed | EndpointAdmission::RefuseUnsynchronized => None,
    }
}
