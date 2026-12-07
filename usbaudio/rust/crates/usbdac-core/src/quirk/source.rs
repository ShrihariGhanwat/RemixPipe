//! Factual ALSA flag metadata from the pinned Linux snapshot in
//! `references/linux` (commit 7cd8495c0f16, `sound/usb/quirks.c`
//! `quirk_flags_table`, lines 2484-2952); no upstream executable code.
//! Exact rows are selectable; broad/string rows remain reference-only.
use super::Quirk;

/// The Linux commit every row and line number of [`SOURCE_QUIRKS`] is from.
pub(crate) const SOURCE_COMMIT: &str = "7cd8495c0f16275c4f9abe1cef09a7b5fcd6d046";

/// Which device rules apply, independent of local hardware evidence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum QuirkPolicy {
    /// The default. The built-in rules, plus the flags of an exact ALSA row
    /// that only add delays or skip a rate read-back
    /// ([`AlsaQuirkFlag::applies_under`]).
    #[default]
    VerifiedOnly,
    /// Also every other implemented flag of an exact ALSA row, and the other
    /// source-backed rules. Not hardware verification.
    SourceBacked,
}

/// Linux `QUIRK_FLAG_*` names. `#[non_exhaustive]` since SWAP_RATES: newer
/// upstream snapshots add flags, so a match needs a wildcard arm. That is a
/// breaking change for Rust callers: the next release carrying it must be
/// 0.2.0, not 0.1.x (docs/sdk/migration.md, Unreleased).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(non_camel_case_types)]
#[non_exhaustive]
pub enum AlsaQuirkFlag {
    GET_SAMPLE_RATE,
    SHARE_MEDIA_DEVICE,
    ALIGN_TRANSFER,
    TX_LENGTH,
    PLAYBACK_FIRST,
    SKIP_CLOCK_SELECTOR,
    IGNORE_CLOCK_SOURCE,
    ITF_USB_DSD_DAC,
    CTL_MSG_DELAY,
    CTL_MSG_DELAY_1M,
    CTL_MSG_DELAY_5M,
    IFACE_DELAY,
    VALIDATE_RATES,
    DISABLE_AUTOSUSPEND,
    IGNORE_CTL_ERROR,
    DSD_RAW,
    SET_IFACE_FIRST,
    GENERIC_IMPLICIT_FB,
    SKIP_IMPLICIT_FB,
    IFACE_SKIP_CLOSE,
    FORCE_IFACE_RESET,
    FIXED_RATE,
    MIC_RES_16,
    MIC_RES_384,
    MIXER_PLAYBACK_MIN_MUTE,
    MIXER_CAPTURE_MIN_MUTE,
    SKIP_IFACE_SETUP,
    MIXER_PLAYBACK_LINEAR_VOL,
    MIXER_CAPTURE_LINEAR_VOL,
    IFB_SILENCE_ON_EMPTY,
    MIXER_GET_CUR_OK,
    PLAYBACK_URB_FIXUP,
    ALWAYS_SET_RATE,
    /// From the pinned mainline snapshot (references/linux, commit
    /// 7cd8495c0f16), not v7.3: usbaudio.h:261-264, QUIRK_TYPE_SWAP_RATES = 33.
    SWAP_RATES,
}

impl AlsaQuirkFlag {
    /// Whether this flag of an exact row applies under `policy`. The one place
    /// the tier of a flag is decided (LIFE-1). Linux applies a matching row
    /// unconditionally (references/linux/sound/usb/quirks.c:3033-3053
    /// `snd_usb_init_quirk_flags_table`). Under the default policy only the
    /// flags that cannot make a working device fail apply: the pure delays
    /// (`snd_usb_ctl_msg_quirk`, quirks.c:2230-2236; `endpoint_set_interface`,
    /// endpoint.c:950-951) and the skipped UAC1 rate read-back
    /// (`set_sample_rate_v1`, clock.c:495-498), whose stream is admitted only
    /// rate-unverified. Every flag that changes the stream waits for
    /// [`QuirkPolicy::SourceBacked`].
    pub fn applies_under(self, policy: QuirkPolicy) -> bool {
        match policy {
            QuirkPolicy::SourceBacked => true,
            QuirkPolicy::VerifiedOnly => matches!(
                self,
                Self::CTL_MSG_DELAY
                    | Self::CTL_MSG_DELAY_1M
                    | Self::CTL_MSG_DELAY_5M
                    | Self::IFACE_DELAY
                    | Self::GET_SAMPLE_RATE
            ),
        }
    }

    pub fn applicability(self) -> &'static str {
        match self {
            Self::GET_SAMPLE_RATE => "UAC1 only, under every policy: the endpoint rate GET_CUR is omitted and an acknowledged SET opens rate-unverified, never bit-perfect; DSD/DoP and multiplied clocks still refuse; hardware unverified",
            Self::SHARE_MEDIA_DEVICE => "Linux kernel media-controller ownership; no equivalent in this userspace driver",
            Self::ALIGN_TRANSFER => "whole-frame transfers required; partial-frame capture unsupported, fragments rejected",
            Self::TX_LENGTH => "implemented for exact Zoom standard UAC1 PCM playback interface1: four-byte LE audio-length prefix, capacity and loss exclude header",
            Self::PLAYBACK_FIRST => "implemented only with a proven implicit PCM IN/OUT pair; bounded existing nominal-silence bootstrap",
            Self::SKIP_CLOCK_SELECTOR => "preserve selector reads and current route; refuse selector writes including autoclock recovery",
            Self::IGNORE_CLOCK_SOURCE => "Denon154e:500e requires the fixed8ch packed24/48k composite descriptor replacement in quirks-table.h2447-2499; no matching replacement owner, so arbitrary broken-clock bypass is forbidden",
            Self::ITF_USB_DSD_DAC => "DSD alternate interpretation and PCM/DSD vendor mode writes are unsupported; restoration ownership required",
            Self::CTL_MSG_DELAY => "implemented; applies under every policy, hardware unverified",
            Self::CTL_MSG_DELAY_1M => "implemented; applies under every policy, hardware unverified",
            Self::CTL_MSG_DELAY_5M => "implemented; applies under every policy, hardware unverified",
            Self::IFACE_DELAY => "implemented; applies under every policy, hardware unverified",
            Self::VALIDATE_RATES => "descriptor/range and readback admission only; ALSA active per-rate write probe absent",
            Self::DISABLE_AUTOSUSPEND => "Linux kernel runtime-PM policy; app cannot disable kernel autosuspend through audio-class controls",
            Self::IGNORE_CTL_ERROR => "implemented only for optional mixer discovery; mandatory attenuation, rate, SET and live readback failures remain visible",
            Self::DSD_RAW => "implemented only for exact identity, unambiguous stereo UAC2 RAW_DATA and 4-byte words; no vendor-wide activation",
            Self::SET_IFACE_FIRST => "PCM without implicit feedback: alternate before rate programming; rollback snapshot skipped; hardware unverified",
            Self::GENERIC_IMPLICIT_FB => "common proof-backed adjacent source subset; vendor-class and preceding-interface fallbacks unsupported",
            Self::SKIP_IMPLICIT_FB => "implemented; source-backed opt-in, hardware unverified",
            Self::IFACE_SKIP_CLOSE => "not implemented: alternate hand-back requires a device-specific lease contract",
            Self::FORCE_IFACE_RESET => "implemented in two tiers: under the default policy a flush never cancels the OUT transfers, so the endpoint never stops unreset and the queue plays out; under SourceBacked a flush that cancels the OUT transfers resets the interface to alt 0 and back before resubmitting (endpoint.c1714-1719), and implicit-feedback, duplex and vendor streams keep the bus running instead; hardware unverified",
            Self::FIXED_RATE => "implemented only with fixed descriptor and exact live frequency/validity proof; never an ACK substitute",
            Self::MIC_RES_16 => "Mic Capture Volume mixer step=16 raw 1/256dB units (mixer.c1079-1085); this driver exposes no capture mixer volume route",
            Self::MIC_RES_384 => "Mic Capture Volume mixer step=384 raw 1/256dB units (mixer.c1073-1078); this driver exposes no capture mixer volume route",
            Self::MIXER_PLAYBACK_MIN_MUTE => "implemented: raw minimum reports silence; raw hand-back preserved",
            Self::MIXER_CAPTURE_MIN_MUTE => "capture mixer minimum means silence (mixer_quirks.c4791-4796); no public capture mixer control owner exists, and playback must not inherit this rule",
            Self::SKIP_IFACE_SETUP => "discovery does not activate alternates or program clocks; stream activation remains mandatory",
            Self::MIXER_PLAYBACK_LINEAR_VOL => "implemented: verified raw lattice mapped as linear amplitude, safety ceiling rounded down",
            Self::MIXER_CAPTURE_LINEAR_VOL => "capture mixer linear-amplitude TLV (mixer_quirks.c4805-4811); no public capture mixer control owner exists, and playback must not inherit this rule",
            Self::IFB_SILENCE_ON_EMPTY => "implemented for at most one measured-cadence silence pattern; no startup proof or feedback lease renewal",
            Self::MIXER_GET_CUR_OK => "no invasive volume calibration probes; verified live GET_CUR used",
            Self::PLAYBACK_URB_FIXUP => "twelve-slot starting request within library caps; libusb ISO ASAP generic; hardware unverified",
            Self::ALWAYS_SET_RATE => "programmable playback clocks always SET; cached rates do not skip programming",
            Self::SWAP_RATES => "implemented for exact identity: UAC2 SAM_FREQ SET_CUR sends the partner base rate (44.1<->48, 88.2<->96, 176.4<->192 kHz); the raw read-back is logged, never rate proof, so the stream opens rate-unverified; source-backed opt-in, hardware unverified",
        }
    }
    pub(crate) fn behavior(self) -> Option<Quirk> {
        match self {
            Self::CTL_MSG_DELAY => Some(Quirk::ControlMessageDelayUs(20_000)),
            Self::CTL_MSG_DELAY_1M => Some(Quirk::ControlMessageDelayUs(1_000)),
            Self::CTL_MSG_DELAY_5M => Some(Quirk::ControlMessageDelayUs(5_000)),
            Self::IFACE_DELAY => Some(Quirk::InterfaceDelayMs(50)),
            Self::SET_IFACE_FIRST => Some(Quirk::SetInterfaceFirst),
            Self::PLAYBACK_URB_FIXUP => Some(Quirk::PlaybackUrbFixup),
            Self::GET_SAMPLE_RATE => Some(Quirk::SkipSampleRateReadback),
            Self::SKIP_IMPLICIT_FB => Some(Quirk::SkipImplicitFeedback),
            Self::MIXER_PLAYBACK_MIN_MUTE => Some(Quirk::MixerPlaybackMinMute),
            Self::MIXER_PLAYBACK_LINEAR_VOL => Some(Quirk::MixerPlaybackLinearVolume),
            Self::DSD_RAW => Some(Quirk::RawDsd32Be),
            Self::FIXED_RATE => Some(Quirk::FixedRate),
            Self::IFB_SILENCE_ON_EMPTY => Some(Quirk::ImplicitSilenceOnEmpty),
            Self::SKIP_CLOCK_SELECTOR => Some(Quirk::SkipClockSelectorWrites),
            Self::IGNORE_CTL_ERROR => Some(Quirk::IgnoreOptionalControlErrors),
            Self::TX_LENGTH => Some(Quirk::TxLengthPrefix),
            Self::PLAYBACK_FIRST => Some(Quirk::PlaybackFirst),
            Self::SWAP_RATES => Some(Quirk::SwapBaseRate),
            Self::FORCE_IFACE_RESET => Some(Quirk::ForceInterfaceReset),
            _ => None,
        }
    }
}

/// Pinned factual identity match. No bcdDevice bounds were specified by these
/// source rows; `None` means all revisions, never a guessed revision range.
#[derive(Debug, Clone, Copy)]
pub struct SourceQuirkEntry {
    pub vendor_id: u16,
    pub product_id: Option<u16>,
    pub bcd_device_min: Option<u16>,
    pub bcd_device_max: Option<u16>,
    pub reference_only: bool,
    pub flags: &'static [AlsaQuirkFlag],
    pub source_line: u32,
}
impl SourceQuirkEntry {
    pub fn source_url(self) -> String {
        format!(
            "https://github.com/torvalds/linux/blob/{}/sound/usb/quirks.c#L{}",
            SOURCE_COMMIT, self.source_line
        )
    }
    pub(crate) fn matches(self, vendor: u16, product: u16, revision: u16) -> bool {
        !self.reference_only
            && self.vendor_id == vendor
            && self.product_id == Some(product)
            && self.bcd_device_min.map_or(true, |min| revision >= min)
            && self.bcd_device_max.map_or(true, |max| revision <= max)
    }
}

pub const SOURCE_QUIRKS: &[SourceQuirkEntry] = &[
    SourceQuirkEntry {
        vendor_id: 0x05ac,
        product_id: Some(0x110b),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: true,
        flags: &[AlsaQuirkFlag::FORCE_IFACE_RESET, AlsaQuirkFlag::IFACE_DELAY],
        source_line: 2486,
    },
    SourceQuirkEntry {
        vendor_id: 0x001f,
        product_id: Some(0x0b21),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::FORCE_IFACE_RESET, AlsaQuirkFlag::IFACE_DELAY],
        source_line: 2491,
    },
    SourceQuirkEntry {
        vendor_id: 0x001f,
        product_id: Some(0x0b23),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::FORCE_IFACE_RESET, AlsaQuirkFlag::IFACE_DELAY],
        source_line: 2493,
    },
    SourceQuirkEntry {
        vendor_id: 0x0020,
        product_id: Some(0x0b21),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::FORCE_IFACE_RESET, AlsaQuirkFlag::IFACE_DELAY],
        source_line: 2495,
    },
    SourceQuirkEntry {
        vendor_id: 0x0124,
        product_id: Some(0x0c21),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::FORCE_IFACE_RESET, AlsaQuirkFlag::IFACE_DELAY],
        source_line: 2497,
    },
    SourceQuirkEntry {
        vendor_id: 0x0124,
        product_id: Some(0x0c36),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::FORCE_IFACE_RESET, AlsaQuirkFlag::IFACE_DELAY],
        source_line: 2499,
    },
    SourceQuirkEntry {
        vendor_id: 0x03f0,
        product_id: Some(0x0c56),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::FIXED_RATE],
        source_line: 2501,
    },
    SourceQuirkEntry {
        vendor_id: 0x03f0,
        product_id: Some(0x654a),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::GET_SAMPLE_RATE, AlsaQuirkFlag::MIC_RES_16],
        source_line: 2503,
    },
    SourceQuirkEntry {
        vendor_id: 0x041e,
        product_id: Some(0x3000),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::IGNORE_CTL_ERROR],
        source_line: 2505,
    },
    SourceQuirkEntry {
        vendor_id: 0x041e,
        product_id: Some(0x324d),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::MIXER_PLAYBACK_MIN_MUTE],
        source_line: 2507,
    },
    SourceQuirkEntry {
        vendor_id: 0x041e,
        product_id: Some(0x4080),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::GET_SAMPLE_RATE],
        source_line: 2509,
    },
    SourceQuirkEntry {
        vendor_id: 0x045e,
        product_id: Some(0x083c),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[
            AlsaQuirkFlag::GET_SAMPLE_RATE,
            AlsaQuirkFlag::CTL_MSG_DELAY,
            AlsaQuirkFlag::DISABLE_AUTOSUSPEND,
        ],
        source_line: 2511,
    },
    SourceQuirkEntry {
        vendor_id: 0x045e,
        product_id: Some(0x070f),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::MIXER_PLAYBACK_MIN_MUTE],
        source_line: 2514,
    },
    SourceQuirkEntry {
        vendor_id: 0x046d,
        product_id: Some(0x0802),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::CTL_MSG_DELAY_1M, AlsaQuirkFlag::MIC_RES_384],
        source_line: 2516,
    },
    SourceQuirkEntry {
        vendor_id: 0x046d,
        product_id: Some(0x0807),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::CTL_MSG_DELAY_1M, AlsaQuirkFlag::MIC_RES_384],
        source_line: 2518,
    },
    SourceQuirkEntry {
        vendor_id: 0x046d,
        product_id: Some(0x0808),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::CTL_MSG_DELAY_1M, AlsaQuirkFlag::MIC_RES_384],
        source_line: 2520,
    },
    SourceQuirkEntry {
        vendor_id: 0x046d,
        product_id: Some(0x0809),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::CTL_MSG_DELAY_1M, AlsaQuirkFlag::MIC_RES_384],
        source_line: 2522,
    },
    SourceQuirkEntry {
        vendor_id: 0x046d,
        product_id: Some(0x0819),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::CTL_MSG_DELAY_1M, AlsaQuirkFlag::MIC_RES_384],
        source_line: 2524,
    },
    SourceQuirkEntry {
        vendor_id: 0x046d,
        product_id: Some(0x081b),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::CTL_MSG_DELAY_1M, AlsaQuirkFlag::MIC_RES_384],
        source_line: 2526,
    },
    SourceQuirkEntry {
        vendor_id: 0x046d,
        product_id: Some(0x081d),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::CTL_MSG_DELAY_1M, AlsaQuirkFlag::MIC_RES_384],
        source_line: 2528,
    },
    SourceQuirkEntry {
        vendor_id: 0x046d,
        product_id: Some(0x0825),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::CTL_MSG_DELAY_1M, AlsaQuirkFlag::MIC_RES_384],
        source_line: 2530,
    },
    SourceQuirkEntry {
        vendor_id: 0x046d,
        product_id: Some(0x0826),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::CTL_MSG_DELAY_1M, AlsaQuirkFlag::MIC_RES_384],
        source_line: 2532,
    },
    SourceQuirkEntry {
        vendor_id: 0x046d,
        product_id: Some(0x084c),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[
            AlsaQuirkFlag::GET_SAMPLE_RATE,
            AlsaQuirkFlag::CTL_MSG_DELAY_1M,
        ],
        source_line: 2534,
    },
    SourceQuirkEntry {
        vendor_id: 0x046d,
        product_id: Some(0x08ca),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::CTL_MSG_DELAY_1M, AlsaQuirkFlag::MIC_RES_384],
        source_line: 2536,
    },
    SourceQuirkEntry {
        vendor_id: 0x046d,
        product_id: Some(0x08e5),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::GET_SAMPLE_RATE],
        source_line: 2538,
    },
    SourceQuirkEntry {
        vendor_id: 0x046d,
        product_id: Some(0x094c),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::CTL_MSG_DELAY_1M, AlsaQuirkFlag::MIC_RES_384],
        source_line: 2540,
    },
    SourceQuirkEntry {
        vendor_id: 0x046d,
        product_id: Some(0x0991),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[
            AlsaQuirkFlag::CTL_MSG_DELAY_1M,
            AlsaQuirkFlag::IGNORE_CTL_ERROR,
            AlsaQuirkFlag::MIC_RES_384,
        ],
        source_line: 2542,
    },
    SourceQuirkEntry {
        vendor_id: 0x046d,
        product_id: Some(0x09a2),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::CTL_MSG_DELAY_1M, AlsaQuirkFlag::MIC_RES_384],
        source_line: 2545,
    },
    SourceQuirkEntry {
        vendor_id: 0x046d,
        product_id: Some(0x09a4),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[
            AlsaQuirkFlag::CTL_MSG_DELAY_1M,
            AlsaQuirkFlag::IGNORE_CTL_ERROR,
        ],
        source_line: 2547,
    },
    SourceQuirkEntry {
        vendor_id: 0x046d,
        product_id: Some(0x0a8f),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[
            AlsaQuirkFlag::CTL_MSG_DELAY_1M,
            AlsaQuirkFlag::MIXER_PLAYBACK_MIN_MUTE,
        ],
        source_line: 2549,
    },
    SourceQuirkEntry {
        vendor_id: 0x046d,
        product_id: Some(0x0aba),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[
            AlsaQuirkFlag::MIXER_GET_CUR_OK,
            AlsaQuirkFlag::MIXER_PLAYBACK_MIN_MUTE,
        ],
        source_line: 2552,
    },
    SourceQuirkEntry {
        vendor_id: 0x046d,
        product_id: Some(0x0af7),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[
            AlsaQuirkFlag::CTL_MSG_DELAY_1M,
            AlsaQuirkFlag::SKIP_IFACE_SETUP,
            AlsaQuirkFlag::IFACE_DELAY,
        ],
        source_line: 2555,
    },
    SourceQuirkEntry {
        vendor_id: 0x0499,
        product_id: Some(0x1506),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::GENERIC_IMPLICIT_FB],
        source_line: 2558,
    },
    SourceQuirkEntry {
        vendor_id: 0x0499,
        product_id: Some(0x1509),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::GENERIC_IMPLICIT_FB],
        source_line: 2560,
    },
    SourceQuirkEntry {
        vendor_id: 0x0499,
        product_id: Some(0x1516),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::GENERIC_IMPLICIT_FB],
        source_line: 2562,
    },
    SourceQuirkEntry {
        vendor_id: 0x0499,
        product_id: Some(0x1764),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::ALWAYS_SET_RATE],
        source_line: 2564,
    },
    SourceQuirkEntry {
        vendor_id: 0x0499,
        product_id: Some(0x1773),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::ALWAYS_SET_RATE],
        source_line: 2566,
    },
    SourceQuirkEntry {
        vendor_id: 0x0499,
        product_id: Some(0x3108),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::GET_SAMPLE_RATE],
        source_line: 2568,
    },
    SourceQuirkEntry {
        vendor_id: 0x04d8,
        product_id: Some(0xfeea),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::GET_SAMPLE_RATE],
        source_line: 2570,
    },
    SourceQuirkEntry {
        vendor_id: 0x04e8,
        product_id: Some(0xa051),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[
            AlsaQuirkFlag::SKIP_CLOCK_SELECTOR,
            AlsaQuirkFlag::CTL_MSG_DELAY_5M,
        ],
        source_line: 2572,
    },
    SourceQuirkEntry {
        vendor_id: 0x0525,
        product_id: Some(0xa4ad),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::IFACE_SKIP_CLOSE],
        source_line: 2574,
    },
    SourceQuirkEntry {
        vendor_id: 0x054c,
        product_id: Some(0x0b8c),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::SET_IFACE_FIRST],
        source_line: 2576,
    },
    SourceQuirkEntry {
        vendor_id: 0x0556,
        product_id: Some(0x0014),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::GET_SAMPLE_RATE],
        source_line: 2578,
    },
    SourceQuirkEntry {
        vendor_id: 0x0572,
        product_id: Some(0x1b08),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::MIXER_PLAYBACK_MIN_MUTE],
        source_line: 2580,
    },
    SourceQuirkEntry {
        vendor_id: 0x0572,
        product_id: Some(0x1b09),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::MIXER_PLAYBACK_MIN_MUTE],
        source_line: 2582,
    },
    SourceQuirkEntry {
        vendor_id: 0x05a3,
        product_id: Some(0x9420),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::GET_SAMPLE_RATE],
        source_line: 2584,
    },
    SourceQuirkEntry {
        vendor_id: 0x05a7,
        product_id: Some(0x1020),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::GET_SAMPLE_RATE],
        source_line: 2586,
    },
    SourceQuirkEntry {
        vendor_id: 0x05e1,
        product_id: Some(0x0408),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::ALIGN_TRANSFER],
        source_line: 2588,
    },
    SourceQuirkEntry {
        vendor_id: 0x05e1,
        product_id: Some(0x0480),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[
            AlsaQuirkFlag::SHARE_MEDIA_DEVICE,
            AlsaQuirkFlag::ALIGN_TRANSFER,
        ],
        source_line: 2590,
    },
    SourceQuirkEntry {
        vendor_id: 0x05fc,
        product_id: Some(0x0231),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[
            AlsaQuirkFlag::MIXER_PLAYBACK_LINEAR_VOL,
            AlsaQuirkFlag::MIXER_CAPTURE_LINEAR_VOL,
            AlsaQuirkFlag::GET_SAMPLE_RATE,
        ],
        source_line: 2592,
    },
    SourceQuirkEntry {
        vendor_id: 0x0624,
        product_id: Some(0x3d3f),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::FORCE_IFACE_RESET, AlsaQuirkFlag::IFACE_DELAY],
        source_line: 2595,
    },
    SourceQuirkEntry {
        vendor_id: 0x0644,
        product_id: Some(0x8043),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[
            AlsaQuirkFlag::ITF_USB_DSD_DAC,
            AlsaQuirkFlag::CTL_MSG_DELAY,
            AlsaQuirkFlag::IFACE_DELAY,
        ],
        source_line: 2597,
    },
    SourceQuirkEntry {
        vendor_id: 0x0644,
        product_id: Some(0x8044),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[
            AlsaQuirkFlag::ITF_USB_DSD_DAC,
            AlsaQuirkFlag::CTL_MSG_DELAY,
            AlsaQuirkFlag::IFACE_DELAY,
            AlsaQuirkFlag::FORCE_IFACE_RESET,
        ],
        source_line: 2600,
    },
    SourceQuirkEntry {
        vendor_id: 0x0644,
        product_id: Some(0x8047),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[
            AlsaQuirkFlag::CTL_MSG_DELAY,
            AlsaQuirkFlag::IFACE_DELAY,
            AlsaQuirkFlag::FORCE_IFACE_RESET,
        ],
        source_line: 2603,
    },
    SourceQuirkEntry {
        vendor_id: 0x0644,
        product_id: Some(0x804a),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[
            AlsaQuirkFlag::ITF_USB_DSD_DAC,
            AlsaQuirkFlag::CTL_MSG_DELAY,
            AlsaQuirkFlag::IFACE_DELAY,
        ],
        source_line: 2606,
    },
    SourceQuirkEntry {
        vendor_id: 0x0644,
        product_id: Some(0x805f),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::FORCE_IFACE_RESET],
        source_line: 2609,
    },
    SourceQuirkEntry {
        vendor_id: 0x0644,
        product_id: Some(0x806b),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[
            AlsaQuirkFlag::ITF_USB_DSD_DAC,
            AlsaQuirkFlag::CTL_MSG_DELAY,
            AlsaQuirkFlag::IFACE_DELAY,
            AlsaQuirkFlag::FORCE_IFACE_RESET,
        ],
        source_line: 2611,
    },
    SourceQuirkEntry {
        vendor_id: 0x0644,
        product_id: Some(0x807d),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[
            AlsaQuirkFlag::ITF_USB_DSD_DAC,
            AlsaQuirkFlag::CTL_MSG_DELAY,
            AlsaQuirkFlag::IFACE_DELAY,
            AlsaQuirkFlag::FORCE_IFACE_RESET,
        ],
        source_line: 2614,
    },
    SourceQuirkEntry {
        vendor_id: 0x0644,
        product_id: Some(0x806c),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[
            AlsaQuirkFlag::ITF_USB_DSD_DAC,
            AlsaQuirkFlag::CTL_MSG_DELAY,
            AlsaQuirkFlag::IFACE_DELAY,
            AlsaQuirkFlag::FORCE_IFACE_RESET,
        ],
        source_line: 2617,
    },
    SourceQuirkEntry {
        vendor_id: 0x0661,
        product_id: Some(0x0883),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::DSD_RAW],
        source_line: 2620,
    },
    SourceQuirkEntry {
        vendor_id: 0x0666,
        product_id: Some(0x0880),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[
            AlsaQuirkFlag::FORCE_IFACE_RESET,
            AlsaQuirkFlag::IFACE_DELAY,
            AlsaQuirkFlag::CTL_MSG_DELAY_5M,
        ],
        source_line: 2622,
    },
    SourceQuirkEntry {
        vendor_id: 0x06f8,
        product_id: Some(0xb000),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::IGNORE_CTL_ERROR],
        source_line: 2625,
    },
    SourceQuirkEntry {
        vendor_id: 0x06f8,
        product_id: Some(0xd002),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::IGNORE_CTL_ERROR],
        source_line: 2627,
    },
    SourceQuirkEntry {
        vendor_id: 0x0711,
        product_id: Some(0x5800),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::GET_SAMPLE_RATE],
        source_line: 2629,
    },
    SourceQuirkEntry {
        vendor_id: 0x074d,
        product_id: Some(0x3553),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::GET_SAMPLE_RATE],
        source_line: 2631,
    },
    SourceQuirkEntry {
        vendor_id: 0x0763,
        product_id: Some(0x2030),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::GENERIC_IMPLICIT_FB],
        source_line: 2633,
    },
    SourceQuirkEntry {
        vendor_id: 0x0763,
        product_id: Some(0x2031),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::GENERIC_IMPLICIT_FB],
        source_line: 2635,
    },
    SourceQuirkEntry {
        vendor_id: 0x0763,
        product_id: Some(0x2080),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::GENERIC_IMPLICIT_FB],
        source_line: 2637,
    },
    SourceQuirkEntry {
        vendor_id: 0x0763,
        product_id: Some(0x2081),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::GENERIC_IMPLICIT_FB],
        source_line: 2639,
    },
    SourceQuirkEntry {
        vendor_id: 0x0763,
        product_id: Some(0x2084),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[
            AlsaQuirkFlag::GET_SAMPLE_RATE,
            AlsaQuirkFlag::DISABLE_AUTOSUSPEND,
        ],
        source_line: 2641,
    },
    SourceQuirkEntry {
        vendor_id: 0x07fd,
        product_id: Some(0x000b),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::CTL_MSG_DELAY_1M],
        source_line: 2643,
    },
    SourceQuirkEntry {
        vendor_id: 0x08bb,
        product_id: Some(0x2702),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::IGNORE_CTL_ERROR],
        source_line: 2645,
    },
    SourceQuirkEntry {
        vendor_id: 0x0951,
        product_id: Some(0x16ad),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::CTL_MSG_DELAY_1M],
        source_line: 2647,
    },
    SourceQuirkEntry {
        vendor_id: 0x0a73,
        product_id: Some(0x003a),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::ALWAYS_SET_RATE],
        source_line: 2649,
    },
    SourceQuirkEntry {
        vendor_id: 0x0b05,
        product_id: Some(0x1826),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::DISABLE_AUTOSUSPEND],
        source_line: 2651,
    },
    SourceQuirkEntry {
        vendor_id: 0x0b05,
        product_id: Some(0x1827),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::DISABLE_AUTOSUSPEND],
        source_line: 2653,
    },
    SourceQuirkEntry {
        vendor_id: 0x0b05,
        product_id: Some(0x18a6),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::MIXER_CAPTURE_MIN_MUTE],
        source_line: 2655,
    },
    SourceQuirkEntry {
        vendor_id: 0x0b0e,
        product_id: Some(0x0349),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::CTL_MSG_DELAY_1M],
        source_line: 2657,
    },
    SourceQuirkEntry {
        vendor_id: 0x0bda,
        product_id: Some(0x498a),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[
            AlsaQuirkFlag::MIXER_PLAYBACK_MIN_MUTE,
            AlsaQuirkFlag::MIXER_CAPTURE_MIN_MUTE,
        ],
        source_line: 2659,
    },
    SourceQuirkEntry {
        vendor_id: 0x0bda,
        product_id: Some(0x8808),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::FORCE_IFACE_RESET, AlsaQuirkFlag::IFACE_DELAY],
        source_line: 2661,
    },
    SourceQuirkEntry {
        vendor_id: 0x0c45,
        product_id: Some(0x6340),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::GET_SAMPLE_RATE],
        source_line: 2663,
    },
    SourceQuirkEntry {
        vendor_id: 0x0c45,
        product_id: Some(0x636b),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::GET_SAMPLE_RATE],
        source_line: 2665,
    },
    SourceQuirkEntry {
        vendor_id: 0x0d8c,
        product_id: Some(0x000c),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::MIXER_PLAYBACK_MIN_MUTE],
        source_line: 2667,
    },
    SourceQuirkEntry {
        vendor_id: 0x0d8c,
        product_id: Some(0x0012),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::MIXER_PLAYBACK_MIN_MUTE],
        source_line: 2669,
    },
    SourceQuirkEntry {
        vendor_id: 0x0d8c,
        product_id: Some(0x0014),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[
            AlsaQuirkFlag::CTL_MSG_DELAY_1M,
            AlsaQuirkFlag::MIXER_PLAYBACK_MIN_MUTE,
        ],
        source_line: 2671,
    },
    SourceQuirkEntry {
        vendor_id: 0x0d8c,
        product_id: Some(0x0102),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::GET_SAMPLE_RATE],
        source_line: 2673,
    },
    SourceQuirkEntry {
        vendor_id: 0x0db0,
        product_id: Some(0xa073),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::SKIP_IFACE_SETUP],
        source_line: 2675,
    },
    SourceQuirkEntry {
        vendor_id: 0x0e0b,
        product_id: Some(0xfa01),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[
            AlsaQuirkFlag::GET_SAMPLE_RATE,
            AlsaQuirkFlag::MIXER_PLAYBACK_MIN_MUTE,
        ],
        source_line: 2677,
    },
    SourceQuirkEntry {
        vendor_id: 0x0ecb,
        product_id: Some(0x205c),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::FIXED_RATE],
        source_line: 2679,
    },
    SourceQuirkEntry {
        vendor_id: 0x0ecb,
        product_id: Some(0x2125),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::FIXED_RATE],
        source_line: 2681,
    },
    SourceQuirkEntry {
        vendor_id: 0x0ecb,
        product_id: Some(0x2069),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::FIXED_RATE],
        source_line: 2683,
    },
    SourceQuirkEntry {
        vendor_id: 0x0fd9,
        product_id: Some(0x0008),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[
            AlsaQuirkFlag::SHARE_MEDIA_DEVICE,
            AlsaQuirkFlag::ALIGN_TRANSFER,
        ],
        source_line: 2685,
    },
    SourceQuirkEntry {
        vendor_id: 0x0fd9,
        product_id: Some(0x0070),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::GENERIC_IMPLICIT_FB],
        source_line: 2687,
    },
    SourceQuirkEntry {
        vendor_id: 0x0fd9,
        product_id: Some(0x00a6),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::GENERIC_IMPLICIT_FB],
        source_line: 2689,
    },
    SourceQuirkEntry {
        vendor_id: 0x1038,
        product_id: Some(0x1294),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::MIXER_PLAYBACK_MIN_MUTE],
        source_line: 2691,
    },
    SourceQuirkEntry {
        vendor_id: 0x1101,
        product_id: Some(0x0003),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::GET_SAMPLE_RATE],
        source_line: 2693,
    },
    SourceQuirkEntry {
        vendor_id: 0x1237,
        product_id: Some(0x17b8),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::FORCE_IFACE_RESET, AlsaQuirkFlag::IFACE_DELAY],
        source_line: 2695,
    },
    SourceQuirkEntry {
        vendor_id: 0x12d1,
        product_id: Some(0x3a07),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[
            AlsaQuirkFlag::MIXER_PLAYBACK_MIN_MUTE,
            AlsaQuirkFlag::MIXER_CAPTURE_MIN_MUTE,
            AlsaQuirkFlag::FORCE_IFACE_RESET,
            AlsaQuirkFlag::IFACE_DELAY,
        ],
        source_line: 2697,
    },
    SourceQuirkEntry {
        vendor_id: 0x1224,
        product_id: Some(0x2a25),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::GET_SAMPLE_RATE, AlsaQuirkFlag::MIC_RES_16],
        source_line: 2700,
    },
    SourceQuirkEntry {
        vendor_id: 0x1395,
        product_id: Some(0x740a),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::GET_SAMPLE_RATE],
        source_line: 2702,
    },
    SourceQuirkEntry {
        vendor_id: 0x1397,
        product_id: Some(0x0507),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[
            AlsaQuirkFlag::PLAYBACK_FIRST,
            AlsaQuirkFlag::GENERIC_IMPLICIT_FB,
        ],
        source_line: 2704,
    },
    SourceQuirkEntry {
        vendor_id: 0x1397,
        product_id: Some(0x0508),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[
            AlsaQuirkFlag::PLAYBACK_FIRST,
            AlsaQuirkFlag::GENERIC_IMPLICIT_FB,
        ],
        source_line: 2706,
    },
    SourceQuirkEntry {
        vendor_id: 0x1397,
        product_id: Some(0x0509),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[
            AlsaQuirkFlag::PLAYBACK_FIRST,
            AlsaQuirkFlag::GENERIC_IMPLICIT_FB,
        ],
        source_line: 2708,
    },
    SourceQuirkEntry {
        vendor_id: 0x1397,
        product_id: Some(0x050c),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::IFB_SILENCE_ON_EMPTY],
        source_line: 2710,
    },
    SourceQuirkEntry {
        vendor_id: 0x1397,
        product_id: Some(0x0510),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[
            AlsaQuirkFlag::PLAYBACK_FIRST,
            AlsaQuirkFlag::GENERIC_IMPLICIT_FB,
        ],
        source_line: 2712,
    },
    SourceQuirkEntry {
        vendor_id: 0x13e5,
        product_id: Some(0x0001),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::IGNORE_CTL_ERROR],
        source_line: 2714,
    },
    SourceQuirkEntry {
        vendor_id: 0x152a,
        product_id: Some(0x85dd),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[
            AlsaQuirkFlag::DSD_RAW,
            AlsaQuirkFlag::DISABLE_AUTOSUSPEND,
            AlsaQuirkFlag::SKIP_IFACE_SETUP,
        ],
        source_line: 2716,
    },
    SourceQuirkEntry {
        vendor_id: 0x152a,
        product_id: Some(0x880a),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[],
        source_line: 2719,
    },
    SourceQuirkEntry {
        vendor_id: 0x1532,
        product_id: Some(0x055e),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::MIXER_PLAYBACK_MIN_MUTE],
        source_line: 2721,
    },
    SourceQuirkEntry {
        vendor_id: 0x154e,
        product_id: Some(0x1002),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::ITF_USB_DSD_DAC, AlsaQuirkFlag::CTL_MSG_DELAY],
        source_line: 2723,
    },
    SourceQuirkEntry {
        vendor_id: 0x154e,
        product_id: Some(0x1003),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::ITF_USB_DSD_DAC, AlsaQuirkFlag::CTL_MSG_DELAY],
        source_line: 2725,
    },
    SourceQuirkEntry {
        vendor_id: 0x154e,
        product_id: Some(0x3005),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::ITF_USB_DSD_DAC, AlsaQuirkFlag::CTL_MSG_DELAY],
        source_line: 2727,
    },
    SourceQuirkEntry {
        vendor_id: 0x154e,
        product_id: Some(0x3006),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::ITF_USB_DSD_DAC, AlsaQuirkFlag::CTL_MSG_DELAY],
        source_line: 2729,
    },
    SourceQuirkEntry {
        vendor_id: 0x154e,
        product_id: Some(0x300b),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::DSD_RAW],
        source_line: 2731,
    },
    SourceQuirkEntry {
        vendor_id: 0x154e,
        product_id: Some(0x500e),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::IGNORE_CLOCK_SOURCE],
        source_line: 2733,
    },
    SourceQuirkEntry {
        vendor_id: 0x1686,
        product_id: Some(0x00dd),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::TX_LENGTH, AlsaQuirkFlag::CTL_MSG_DELAY_1M],
        source_line: 2735,
    },
    SourceQuirkEntry {
        vendor_id: 0x16d0,
        product_id: Some(0x0ab1),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::DSD_RAW],
        source_line: 2737,
    },
    SourceQuirkEntry {
        vendor_id: 0x16d0,
        product_id: Some(0xeca1),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::DSD_RAW],
        source_line: 2739,
    },
    SourceQuirkEntry {
        vendor_id: 0x17aa,
        product_id: Some(0x1046),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::DISABLE_AUTOSUSPEND],
        source_line: 2741,
    },
    SourceQuirkEntry {
        vendor_id: 0x17aa,
        product_id: Some(0x104d),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::DISABLE_AUTOSUSPEND],
        source_line: 2743,
    },
    SourceQuirkEntry {
        vendor_id: 0x17ef,
        product_id: Some(0x3083),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::GET_SAMPLE_RATE],
        source_line: 2745,
    },
    SourceQuirkEntry {
        vendor_id: 0x1852,
        product_id: Some(0x5062),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::ITF_USB_DSD_DAC, AlsaQuirkFlag::CTL_MSG_DELAY],
        source_line: 2747,
    },
    SourceQuirkEntry {
        vendor_id: 0x1852,
        product_id: Some(0x5065),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::ITF_USB_DSD_DAC, AlsaQuirkFlag::CTL_MSG_DELAY],
        source_line: 2749,
    },
    SourceQuirkEntry {
        vendor_id: 0x1901,
        product_id: Some(0x0191),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::GET_SAMPLE_RATE],
        source_line: 2751,
    },
    SourceQuirkEntry {
        vendor_id: 0x194f,
        product_id: Some(0x0301),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::GET_SAMPLE_RATE],
        source_line: 2753,
    },
    SourceQuirkEntry {
        vendor_id: 0x19f7,
        product_id: Some(0x0003),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::MIXER_PLAYBACK_MIN_MUTE],
        source_line: 2755,
    },
    SourceQuirkEntry {
        vendor_id: 0x19f7,
        product_id: Some(0x0035),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::GET_SAMPLE_RATE],
        source_line: 2757,
    },
    SourceQuirkEntry {
        vendor_id: 0x1bcf,
        product_id: Some(0x2281),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::GET_SAMPLE_RATE, AlsaQuirkFlag::MIC_RES_16],
        source_line: 2759,
    },
    SourceQuirkEntry {
        vendor_id: 0x1bcf,
        product_id: Some(0x2283),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::GET_SAMPLE_RATE, AlsaQuirkFlag::MIC_RES_16],
        source_line: 2761,
    },
    SourceQuirkEntry {
        vendor_id: 0x1e0b,
        product_id: Some(0xd01e),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::PLAYBACK_URB_FIXUP],
        source_line: 2763,
    },
    SourceQuirkEntry {
        vendor_id: 0x1ff7,
        product_id: Some(0x0f81),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::GET_SAMPLE_RATE],
        source_line: 2765,
    },
    SourceQuirkEntry {
        vendor_id: 0x2040,
        product_id: Some(0x7200),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[
            AlsaQuirkFlag::SHARE_MEDIA_DEVICE,
            AlsaQuirkFlag::ALIGN_TRANSFER,
        ],
        source_line: 2767,
    },
    SourceQuirkEntry {
        vendor_id: 0x2040,
        product_id: Some(0x7201),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[
            AlsaQuirkFlag::SHARE_MEDIA_DEVICE,
            AlsaQuirkFlag::ALIGN_TRANSFER,
        ],
        source_line: 2769,
    },
    SourceQuirkEntry {
        vendor_id: 0x2040,
        product_id: Some(0x7210),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[
            AlsaQuirkFlag::SHARE_MEDIA_DEVICE,
            AlsaQuirkFlag::ALIGN_TRANSFER,
        ],
        source_line: 2771,
    },
    SourceQuirkEntry {
        vendor_id: 0x2040,
        product_id: Some(0x7211),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[
            AlsaQuirkFlag::SHARE_MEDIA_DEVICE,
            AlsaQuirkFlag::ALIGN_TRANSFER,
        ],
        source_line: 2773,
    },
    SourceQuirkEntry {
        vendor_id: 0x2040,
        product_id: Some(0x7213),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[
            AlsaQuirkFlag::SHARE_MEDIA_DEVICE,
            AlsaQuirkFlag::ALIGN_TRANSFER,
        ],
        source_line: 2775,
    },
    SourceQuirkEntry {
        vendor_id: 0x2040,
        product_id: Some(0x7217),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[
            AlsaQuirkFlag::SHARE_MEDIA_DEVICE,
            AlsaQuirkFlag::ALIGN_TRANSFER,
        ],
        source_line: 2777,
    },
    SourceQuirkEntry {
        vendor_id: 0x2040,
        product_id: Some(0x721b),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[
            AlsaQuirkFlag::SHARE_MEDIA_DEVICE,
            AlsaQuirkFlag::ALIGN_TRANSFER,
        ],
        source_line: 2779,
    },
    SourceQuirkEntry {
        vendor_id: 0x2040,
        product_id: Some(0x721e),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[
            AlsaQuirkFlag::SHARE_MEDIA_DEVICE,
            AlsaQuirkFlag::ALIGN_TRANSFER,
        ],
        source_line: 2781,
    },
    SourceQuirkEntry {
        vendor_id: 0x2040,
        product_id: Some(0x721f),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[
            AlsaQuirkFlag::SHARE_MEDIA_DEVICE,
            AlsaQuirkFlag::ALIGN_TRANSFER,
        ],
        source_line: 2783,
    },
    SourceQuirkEntry {
        vendor_id: 0x2040,
        product_id: Some(0x7240),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[
            AlsaQuirkFlag::SHARE_MEDIA_DEVICE,
            AlsaQuirkFlag::ALIGN_TRANSFER,
        ],
        source_line: 2785,
    },
    SourceQuirkEntry {
        vendor_id: 0x2040,
        product_id: Some(0x7260),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[
            AlsaQuirkFlag::SHARE_MEDIA_DEVICE,
            AlsaQuirkFlag::ALIGN_TRANSFER,
        ],
        source_line: 2787,
    },
    SourceQuirkEntry {
        vendor_id: 0x2040,
        product_id: Some(0x7270),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[
            AlsaQuirkFlag::SHARE_MEDIA_DEVICE,
            AlsaQuirkFlag::ALIGN_TRANSFER,
        ],
        source_line: 2789,
    },
    SourceQuirkEntry {
        vendor_id: 0x2040,
        product_id: Some(0x7280),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[
            AlsaQuirkFlag::SHARE_MEDIA_DEVICE,
            AlsaQuirkFlag::ALIGN_TRANSFER,
        ],
        source_line: 2791,
    },
    SourceQuirkEntry {
        vendor_id: 0x2040,
        product_id: Some(0x7281),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[
            AlsaQuirkFlag::SHARE_MEDIA_DEVICE,
            AlsaQuirkFlag::ALIGN_TRANSFER,
        ],
        source_line: 2793,
    },
    SourceQuirkEntry {
        vendor_id: 0x20b1,
        product_id: Some(0x2009),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::SKIP_IMPLICIT_FB, AlsaQuirkFlag::DSD_RAW],
        source_line: 2795,
    },
    SourceQuirkEntry {
        vendor_id: 0x2040,
        product_id: Some(0x8200),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[
            AlsaQuirkFlag::SHARE_MEDIA_DEVICE,
            AlsaQuirkFlag::ALIGN_TRANSFER,
        ],
        source_line: 2797,
    },
    SourceQuirkEntry {
        vendor_id: 0x21b4,
        product_id: Some(0x0081),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::GET_SAMPLE_RATE],
        source_line: 2799,
    },
    SourceQuirkEntry {
        vendor_id: 0x21b4,
        product_id: Some(0x0230),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::DSD_RAW],
        source_line: 2801,
    },
    SourceQuirkEntry {
        vendor_id: 0x21b4,
        product_id: Some(0x0232),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::DSD_RAW],
        source_line: 2803,
    },
    SourceQuirkEntry {
        vendor_id: 0x22e8,
        product_id: Some(0xca10),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::DSD_RAW],
        source_line: 2805,
    },
    SourceQuirkEntry {
        vendor_id: 0x2522,
        product_id: Some(0x0007),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::SET_IFACE_FIRST],
        source_line: 2807,
    },
    SourceQuirkEntry {
        vendor_id: 0x25aa,
        product_id: Some(0x600b),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::FORCE_IFACE_RESET, AlsaQuirkFlag::IFACE_DELAY],
        source_line: 2809,
    },
    SourceQuirkEntry {
        vendor_id: 0x262a,
        product_id: Some(0x0001),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::DSD_RAW],
        source_line: 2811,
    },
    SourceQuirkEntry {
        vendor_id: 0x262a,
        product_id: Some(0x9302),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::DSD_RAW],
        source_line: 2813,
    },
    SourceQuirkEntry {
        vendor_id: 0x262a,
        product_id: Some(0x1a0b),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::DSD_RAW],
        source_line: 2815,
    },
    SourceQuirkEntry {
        vendor_id: 0x2772,
        product_id: Some(0x0502),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[],
        source_line: 2817,
    },
    SourceQuirkEntry {
        vendor_id: 0x2912,
        product_id: Some(0x30c8),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::GET_SAMPLE_RATE],
        source_line: 2819,
    },
    SourceQuirkEntry {
        vendor_id: 0x2a70,
        product_id: Some(0x1881),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[
            AlsaQuirkFlag::MIXER_PLAYBACK_MIN_MUTE,
            AlsaQuirkFlag::MIXER_CAPTURE_MIN_MUTE,
        ],
        source_line: 2821,
    },
    SourceQuirkEntry {
        vendor_id: 0x2b53,
        product_id: Some(0x0023),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::GENERIC_IMPLICIT_FB],
        source_line: 2823,
    },
    SourceQuirkEntry {
        vendor_id: 0x2b53,
        product_id: Some(0x0024),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::GENERIC_IMPLICIT_FB],
        source_line: 2825,
    },
    SourceQuirkEntry {
        vendor_id: 0x2b53,
        product_id: Some(0x0031),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::GENERIC_IMPLICIT_FB],
        source_line: 2827,
    },
    SourceQuirkEntry {
        vendor_id: 0x2b73,
        product_id: Some(0x0047),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[
            AlsaQuirkFlag::PLAYBACK_FIRST,
            AlsaQuirkFlag::GENERIC_IMPLICIT_FB,
        ],
        source_line: 2829,
    },
    SourceQuirkEntry {
        vendor_id: 0x2bdf,
        product_id: Some(0x0280),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::CTL_MSG_DELAY_1M],
        source_line: 2831,
    },
    SourceQuirkEntry {
        vendor_id: 0x2d95,
        product_id: Some(0x8011),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::CTL_MSG_DELAY_1M],
        source_line: 2833,
    },
    SourceQuirkEntry {
        vendor_id: 0x2d95,
        product_id: Some(0x8021),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::CTL_MSG_DELAY_1M],
        source_line: 2835,
    },
    SourceQuirkEntry {
        vendor_id: 0x2d99,
        product_id: Some(0x0026),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::MIXER_PLAYBACK_MIN_MUTE],
        source_line: 2837,
    },
    SourceQuirkEntry {
        vendor_id: 0x2fc6,
        product_id: Some(0xf06b),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::CTL_MSG_DELAY],
        source_line: 2839,
    },
    SourceQuirkEntry {
        vendor_id: 0x2fc6,
        product_id: Some(0xf0b5),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::CTL_MSG_DELAY_1M],
        source_line: 2841,
    },
    SourceQuirkEntry {
        vendor_id: 0x2fc6,
        product_id: Some(0xf0b7),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::CTL_MSG_DELAY_1M],
        source_line: 2843,
    },
    SourceQuirkEntry {
        vendor_id: 0x30be,
        product_id: Some(0x0101),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::IGNORE_CTL_ERROR],
        source_line: 2845,
    },
    SourceQuirkEntry {
        vendor_id: 0x3255,
        product_id: Some(0x0000),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::ITF_USB_DSD_DAC, AlsaQuirkFlag::CTL_MSG_DELAY],
        source_line: 2847,
    },
    SourceQuirkEntry {
        vendor_id: 0x32bb,
        product_id: Some(0x0004),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::DSD_RAW],
        source_line: 2849,
    },
    SourceQuirkEntry {
        vendor_id: 0x3302,
        product_id: Some(0x17c2),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::FORCE_IFACE_RESET, AlsaQuirkFlag::IFACE_DELAY],
        source_line: 2851,
    },
    SourceQuirkEntry {
        vendor_id: 0x3302,
        product_id: Some(0x39c3),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::DSD_RAW],
        source_line: 2853,
    },
    SourceQuirkEntry {
        vendor_id: 0x339b,
        product_id: Some(0x3a07),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::MIXER_PLAYBACK_MIN_MUTE],
        source_line: 2855,
    },
    SourceQuirkEntry {
        vendor_id: 0x3443,
        product_id: Some(0x930d),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::GET_SAMPLE_RATE, AlsaQuirkFlag::MIC_RES_16],
        source_line: 2857,
    },
    SourceQuirkEntry {
        vendor_id: 0x35d8,
        product_id: Some(0x011d),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::DSD_RAW],
        source_line: 2859,
    },
    SourceQuirkEntry {
        vendor_id: 0x36f9,
        product_id: Some(0xc009),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::FORCE_IFACE_RESET, AlsaQuirkFlag::IFACE_DELAY],
        source_line: 2861,
    },
    SourceQuirkEntry {
        vendor_id: 0x3703,
        product_id: Some(0x2000),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::SWAP_RATES],
        source_line: 2863,
    },
    SourceQuirkEntry {
        vendor_id: 0x3c20,
        product_id: Some(0x3d21),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::FORCE_IFACE_RESET, AlsaQuirkFlag::IFACE_DELAY],
        source_line: 2865,
    },
    SourceQuirkEntry {
        vendor_id: 0x413c,
        product_id: Some(0xa506),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::GET_SAMPLE_RATE],
        source_line: 2867,
    },
    SourceQuirkEntry {
        vendor_id: 0x534d,
        product_id: Some(0x0021),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::ALIGN_TRANSFER],
        source_line: 2869,
    },
    SourceQuirkEntry {
        vendor_id: 0x534d,
        product_id: Some(0x2109),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::ALIGN_TRANSFER],
        source_line: 2871,
    },
    SourceQuirkEntry {
        vendor_id: 0x84ef,
        product_id: Some(0x002a),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[AlsaQuirkFlag::GENERIC_IMPLICIT_FB],
        source_line: 2873,
    },
    SourceQuirkEntry {
        vendor_id: 0x84ef,
        product_id: Some(0x0082),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[
            AlsaQuirkFlag::MIXER_PLAYBACK_LINEAR_VOL,
            AlsaQuirkFlag::MIXER_CAPTURE_LINEAR_VOL,
        ],
        source_line: 2875,
    },
    SourceQuirkEntry {
        vendor_id: 0x1235,
        product_id: None,
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: true,
        flags: &[],
        source_line: 2879,
    },
    SourceQuirkEntry {
        vendor_id: 0x045e,
        product_id: None,
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: true,
        flags: &[AlsaQuirkFlag::GET_SAMPLE_RATE],
        source_line: 2884,
    },
    SourceQuirkEntry {
        vendor_id: 0x046d,
        product_id: None,
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: true,
        flags: &[AlsaQuirkFlag::CTL_MSG_DELAY_1M],
        source_line: 2886,
    },
    SourceQuirkEntry {
        vendor_id: 0x047f,
        product_id: None,
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: true,
        flags: &[AlsaQuirkFlag::GET_SAMPLE_RATE, AlsaQuirkFlag::CTL_MSG_DELAY],
        source_line: 2888,
    },
    SourceQuirkEntry {
        vendor_id: 0x0644,
        product_id: None,
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: true,
        flags: &[AlsaQuirkFlag::CTL_MSG_DELAY, AlsaQuirkFlag::IFACE_DELAY],
        source_line: 2890,
    },
    SourceQuirkEntry {
        vendor_id: 0x07fd,
        product_id: None,
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: true,
        flags: &[AlsaQuirkFlag::VALIDATE_RATES],
        source_line: 2892,
    },
    SourceQuirkEntry {
        vendor_id: 0x1235,
        product_id: Some(0x8006),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[],
        source_line: 2894,
    },
    SourceQuirkEntry {
        vendor_id: 0x1235,
        product_id: Some(0x800a),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[],
        source_line: 2895,
    },
    SourceQuirkEntry {
        vendor_id: 0x1235,
        product_id: Some(0x800c),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[],
        source_line: 2896,
    },
    SourceQuirkEntry {
        vendor_id: 0x1235,
        product_id: Some(0x8016),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[],
        source_line: 2897,
    },
    SourceQuirkEntry {
        vendor_id: 0x1235,
        product_id: Some(0x801c),
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: false,
        flags: &[],
        source_line: 2898,
    },
    SourceQuirkEntry {
        vendor_id: 0x1235,
        product_id: None,
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: true,
        flags: &[
            AlsaQuirkFlag::SKIP_CLOCK_SELECTOR,
            AlsaQuirkFlag::SKIP_IFACE_SETUP,
        ],
        source_line: 2899,
    },
    SourceQuirkEntry {
        vendor_id: 0x1511,
        product_id: None,
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: true,
        flags: &[AlsaQuirkFlag::DSD_RAW],
        source_line: 2902,
    },
    SourceQuirkEntry {
        vendor_id: 0x152a,
        product_id: None,
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: true,
        flags: &[AlsaQuirkFlag::DSD_RAW],
        source_line: 2904,
    },
    SourceQuirkEntry {
        vendor_id: 0x18d1,
        product_id: None,
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: true,
        flags: &[AlsaQuirkFlag::DSD_RAW],
        source_line: 2906,
    },
    SourceQuirkEntry {
        vendor_id: 0x1de7,
        product_id: None,
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: true,
        flags: &[AlsaQuirkFlag::GET_SAMPLE_RATE],
        source_line: 2908,
    },
    SourceQuirkEntry {
        vendor_id: 0x20b1,
        product_id: None,
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: true,
        flags: &[AlsaQuirkFlag::DSD_RAW],
        source_line: 2910,
    },
    SourceQuirkEntry {
        vendor_id: 0x21ed,
        product_id: None,
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: true,
        flags: &[AlsaQuirkFlag::DSD_RAW],
        source_line: 2912,
    },
    SourceQuirkEntry {
        vendor_id: 0x22d9,
        product_id: None,
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: true,
        flags: &[AlsaQuirkFlag::DSD_RAW],
        source_line: 2914,
    },
    SourceQuirkEntry {
        vendor_id: 0x23ba,
        product_id: None,
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: true,
        flags: &[
            AlsaQuirkFlag::CTL_MSG_DELAY,
            AlsaQuirkFlag::IFACE_DELAY,
            AlsaQuirkFlag::DSD_RAW,
        ],
        source_line: 2916,
    },
    SourceQuirkEntry {
        vendor_id: 0x25ce,
        product_id: None,
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: true,
        flags: &[AlsaQuirkFlag::DSD_RAW],
        source_line: 2919,
    },
    SourceQuirkEntry {
        vendor_id: 0x2622,
        product_id: None,
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: true,
        flags: &[AlsaQuirkFlag::DSD_RAW],
        source_line: 2921,
    },
    SourceQuirkEntry {
        vendor_id: 0x2708,
        product_id: None,
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: true,
        flags: &[AlsaQuirkFlag::IGNORE_CTL_ERROR],
        source_line: 2923,
    },
    SourceQuirkEntry {
        vendor_id: 0x2772,
        product_id: None,
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: true,
        flags: &[AlsaQuirkFlag::DSD_RAW],
        source_line: 2925,
    },
    SourceQuirkEntry {
        vendor_id: 0x278b,
        product_id: None,
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: true,
        flags: &[AlsaQuirkFlag::DSD_RAW],
        source_line: 2927,
    },
    SourceQuirkEntry {
        vendor_id: 0x292b,
        product_id: None,
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: true,
        flags: &[AlsaQuirkFlag::DSD_RAW],
        source_line: 2929,
    },
    SourceQuirkEntry {
        vendor_id: 0x2972,
        product_id: None,
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: true,
        flags: &[AlsaQuirkFlag::DSD_RAW],
        source_line: 2931,
    },
    SourceQuirkEntry {
        vendor_id: 0x2ab6,
        product_id: None,
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: true,
        flags: &[AlsaQuirkFlag::DSD_RAW],
        source_line: 2933,
    },
    SourceQuirkEntry {
        vendor_id: 0x2afd,
        product_id: None,
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: true,
        flags: &[AlsaQuirkFlag::DSD_RAW],
        source_line: 2935,
    },
    SourceQuirkEntry {
        vendor_id: 0x2d87,
        product_id: None,
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: true,
        flags: &[AlsaQuirkFlag::DSD_RAW],
        source_line: 2937,
    },
    SourceQuirkEntry {
        vendor_id: 0x2fc6,
        product_id: None,
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: true,
        flags: &[AlsaQuirkFlag::DSD_RAW],
        source_line: 2939,
    },
    SourceQuirkEntry {
        vendor_id: 0x3336,
        product_id: None,
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: true,
        flags: &[AlsaQuirkFlag::DSD_RAW],
        source_line: 2941,
    },
    SourceQuirkEntry {
        vendor_id: 0x3353,
        product_id: None,
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: true,
        flags: &[AlsaQuirkFlag::DSD_RAW],
        source_line: 2943,
    },
    SourceQuirkEntry {
        vendor_id: 0x35f4,
        product_id: None,
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: true,
        flags: &[AlsaQuirkFlag::DSD_RAW],
        source_line: 2945,
    },
    SourceQuirkEntry {
        vendor_id: 0x3842,
        product_id: None,
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: true,
        flags: &[AlsaQuirkFlag::DSD_RAW],
        source_line: 2947,
    },
    SourceQuirkEntry {
        vendor_id: 0xc502,
        product_id: None,
        bcd_device_min: None,
        bcd_device_max: None,
        reference_only: true,
        flags: &[AlsaQuirkFlag::DSD_RAW],
        source_line: 2949,
    },
];

/// Whether the first exact row for this identity (Linux stops at the first
/// match, quirks.c:3037-3053) carries `flag`, whatever the policy.
pub(crate) fn row_carries(vendor: u16, product: u16, revision: u16, flag: AlsaQuirkFlag) -> bool {
    SOURCE_QUIRKS
        .iter()
        .find(|row| row.matches(vendor, product, revision))
        .is_some_and(|row| row.flags.contains(&flag))
}

/// The behaviours of the first exact row for this identity (Linux stops at
/// the first match, quirks.c:3037-3053) whose flags apply under `policy`.
pub(crate) fn resolve(vendor: u16, product: u16, revision: u16, policy: QuirkPolicy) -> Vec<Quirk> {
    SOURCE_QUIRKS
        .iter()
        .find(|row| row.matches(vendor, product, revision))
        .into_iter()
        .flat_map(|row| row.flags.iter())
        .filter(|flag| flag.applies_under(policy))
        .filter_map(|flag| flag.behavior())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_rows_have_pinned_sources_and_vendor_rows_never_activate() {
        assert_eq!(SOURCE_QUIRKS.len(), 222);
        assert!(SOURCE_QUIRKS.iter().all(|row| row.source_line > 2200));
        assert!(resolve(0x046d, 0xffff, 0x0100, QuirkPolicy::SourceBacked).is_empty());
        assert!(resolve(0x05ac, 0x110b, 0x0100, QuirkPolicy::SourceBacked).is_empty()); // manufacturer disambiguation required
        assert!(resolve(0x2fc6, 0xf0b5, 0x0100, QuirkPolicy::SourceBacked)
            .contains(&Quirk::ControlMessageDelayUs(1_000)));
    }
    #[test]
    fn behavior_flags_are_explicit_and_unimplemented_flags_cannot_silently_apply() {
        for (flag, behavior) in [
            (
                AlsaQuirkFlag::CTL_MSG_DELAY,
                Quirk::ControlMessageDelayUs(20_000),
            ),
            (
                AlsaQuirkFlag::CTL_MSG_DELAY_1M,
                Quirk::ControlMessageDelayUs(1_000),
            ),
            (
                AlsaQuirkFlag::CTL_MSG_DELAY_5M,
                Quirk::ControlMessageDelayUs(5_000),
            ),
            (AlsaQuirkFlag::IFACE_DELAY, Quirk::InterfaceDelayMs(50)),
            (AlsaQuirkFlag::SET_IFACE_FIRST, Quirk::SetInterfaceFirst),
            (AlsaQuirkFlag::PLAYBACK_URB_FIXUP, Quirk::PlaybackUrbFixup),
            (
                AlsaQuirkFlag::GET_SAMPLE_RATE,
                Quirk::SkipSampleRateReadback,
            ),
            (AlsaQuirkFlag::SKIP_IMPLICIT_FB, Quirk::SkipImplicitFeedback),
        ] {
            assert_eq!(flag.behavior(), Some(behavior));
        }
        for flag in [
            AlsaQuirkFlag::ITF_USB_DSD_DAC,
            AlsaQuirkFlag::SHARE_MEDIA_DEVICE,
            AlsaQuirkFlag::DISABLE_AUTOSUSPEND,
        ] {
            assert_eq!(flag.behavior(), None);
            assert!(!flag.applicability().is_empty());
        }
    }

    // quirks.c rows with QUIRK_FLAG_FORCE_IFACE_RESET, usbaudio.h:215-217.
    #[test]
    fn force_iface_reset_rows_reset_the_interface_around_a_restart() {
        assert_eq!(
            AlsaQuirkFlag::FORCE_IFACE_RESET.behavior(),
            Some(Quirk::ForceInterfaceReset)
        );
        for (vendor, product) in [
            (0x001f, 0x0b21), // AB13X USB Audio
            (0x0644, 0x805f), // TEAC, FORCE_IFACE_RESET alone
            (0x0644, 0x806b), // TEAC UD-701
            (0x12d1, 0x3a07), // HUAWEI USB-C headset
            (0x3302, 0x17c2), // TTGK
            (0x36f9, 0xc009), // XIBERIA
        ] {
            assert!(
                resolve(vendor, product, 0x0100, QuirkPolicy::SourceBacked)
                    .contains(&Quirk::ForceInterfaceReset),
                "{vendor:04x}:{product:04x}"
            );
        }
        // The neighbouring TEAC row without the flag.
        assert!(!resolve(0x0644, 0x804a, 0x0100, QuirkPolicy::SourceBacked)
            .contains(&Quirk::ForceInterfaceReset));
    }

    // Pinned mainline quirks.c:2863-2864, usbaudio.h:261-264.
    #[test]
    fn nux_nai24_swaps_base_rates() {
        assert_eq!(
            AlsaQuirkFlag::SWAP_RATES.behavior(),
            Some(Quirk::SwapBaseRate)
        );
        assert_eq!(
            resolve(0x3703, 0x2000, 0x0100, QuirkPolicy::SourceBacked),
            vec![Quirk::SwapBaseRate]
        );
        assert!(resolve(0x3703, 0x2001, 0x0100, QuirkPolicy::SourceBacked).is_empty());
        let row = SOURCE_QUIRKS
            .iter()
            .find(|row| row.vendor_id == 0x3703)
            .unwrap();
        assert_eq!(row.source_line, 2863);
        assert!(row
            .source_url()
            .contains("7cd8495c0f16275c4f9abe1cef09a7b5fcd6d046/sound/usb/quirks.c#L2863"));
    }

    /// One `quirk_flags_table` row of the pinned snapshot
    /// (references/linux/sound/usb/quirks.c:2484-2952).
    struct PinnedRow {
        name: String,
        vendor: u16,
        product: Option<u16>,
        flags: Vec<String>,
        line: u32,
    }

    /// Blanks C comments, keeping every newline so line numbers survive.
    fn strip_comments(text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        let mut rest = text;
        while let Some(start) = rest.find("/*") {
            out.push_str(&rest[..start]);
            let end = rest[start..]
                .find("*/")
                .map_or(rest.len(), |end| start + end + 2);
            out.extend(
                rest[start..end]
                    .chars()
                    .map(|c| if c == '\n' { c } else { ' ' }),
            );
            rest = &rest[end..];
        }
        out.push_str(rest);
        out
    }

    /// The DEVICE_FLG, VENDOR_FLG and string rows of the pinned table, in
    /// order, each with the line its macro starts on. `None` when the crate
    /// is built outside the repository (no `references/`).
    fn pinned_table() -> Option<Vec<PinnedRow>> {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../references/linux/sound/usb/quirks.c"
        );
        let text = std::fs::read_to_string(path).ok()?;
        let start = text.find("quirk_flags_table[] = {")?;
        let end = start + text[start..].find("{} /* terminator */")?;
        let body = strip_comments(&text[..end]);
        let hex = |s: &str| u16::from_str_radix(s.trim_start_matches("0x"), 16).unwrap();
        let mut rows = Vec::new();
        let mut pos = start;
        while let Some(found) = body[pos..].find("_FLG(") {
            let name_end = pos + found + "_FLG".len();
            let name_start = body[..name_end]
                .rfind(|c: char| !(c.is_ascii_uppercase() || c == '_'))
                .map_or(0, |i| i + 1);
            let open = name_end + 1;
            let mut depth = 1;
            let mut close = open;
            for (i, c) in body[open..].char_indices() {
                depth += match c {
                    '(' => 1,
                    ')' => -1,
                    _ => 0,
                };
                if depth == 0 {
                    close = open + i;
                    break;
                }
            }
            let args: Vec<&str> = body[open..close].split(',').map(str::trim).collect();
            let name = body[name_start..name_end].to_string();
            rows.push(PinnedRow {
                vendor: hex(args[0]),
                product: name.starts_with("DEVICE").then(|| hex(args[1])),
                flags: args[args.len() - 1]
                    .split('|')
                    .map(|flag| flag.trim().trim_start_matches("QUIRK_FLAG_").to_string())
                    .filter(|flag| flag != "0")
                    .collect(),
                line: body[..name_start].matches('\n').count() as u32 + 1,
                name,
            });
            pos = close;
        }
        Some(rows)
    }

    // LIFE-6: the table is quirks.c's quirk_flags_table at the pinned commit,
    // row for row, in order (first match wins, quirks.c:3033-3053).
    #[test]
    fn table_is_the_pinned_quirks_c_table_row_for_row() {
        let Some(pinned) = pinned_table() else {
            eprintln!("references/linux not present; table check skipped");
            return;
        };
        assert_eq!(pinned.len(), 222);
        assert_eq!(SOURCE_QUIRKS.len(), pinned.len());
        for (row, entry) in pinned.iter().zip(SOURCE_QUIRKS) {
            let flags: Vec<String> = entry.flags.iter().map(|f| format!("{f:?}")).collect();
            assert_eq!(
                (
                    entry.vendor_id,
                    entry.product_id,
                    entry.reference_only,
                    flags,
                    entry.source_line
                ),
                (
                    row.vendor,
                    row.product,
                    row.name != "DEVICE_FLG",
                    row.flags.clone(),
                    row.line
                ),
                "quirks.c:{} {}",
                row.line,
                row.name
            );
            assert!(entry.bcd_device_min.is_none() && entry.bcd_device_max.is_none());
            assert!(entry.source_url().starts_with(
                "https://github.com/torvalds/linux/blob/7cd8495c0f16275c4f9abe1cef09a7b5fcd6d046/sound/usb/quirks.c#L"
            ));
        }
    }

    // The published flag facts (docs/alsa-quirk-flags-7cd8495c.json) are the
    // same table, so the docs cannot drift from the code.
    #[test]
    fn published_flag_facts_match_the_table() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../docs/alsa-quirk-flags-7cd8495c.json"
        );
        let Ok(text) = std::fs::read_to_string(path) else {
            eprintln!("docs not present; published facts check skipped");
            return;
        };
        let facts: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(facts["source_commit"], SOURCE_COMMIT);
        let entries = facts["entries"].as_array().unwrap();
        assert_eq!(entries.len(), SOURCE_QUIRKS.len());
        for (fact, entry) in entries.iter().zip(SOURCE_QUIRKS) {
            let flags: Vec<String> = entry.flags.iter().map(|f| format!("{f:?}")).collect();
            let device = matches!(
                fact["match"].as_str(),
                Some("DEVICE_FLG" | "DEVICE_STRING_FLG")
            );
            assert_eq!(fact["vendor_id"], u64::from(entry.vendor_id));
            assert_eq!(fact["product_id"].as_u64(), entry.product_id.map(u64::from));
            assert_eq!(device, entry.product_id.is_some());
            assert_eq!(fact["flags"], serde_json::json!(flags));
            assert_eq!(fact["source_line"], u64::from(entry.source_line));
            assert_eq!(fact["source_url"], entry.source_url());
        }
    }

    // LIFE-6 / FMT-4: the 21 exact rows v7.3 lacked, at their pinned lines.
    #[test]
    fn rows_added_after_v7_3_are_present() {
        use AlsaQuirkFlag::*;
        let rows: [(u16, u16, &[AlsaQuirkFlag], u32); 21] = [
            (0x0124, 0x0c36, &[FORCE_IFACE_RESET, IFACE_DELAY], 2499),
            (0x03f0, 0x0c56, &[FIXED_RATE], 2501),
            (0x046d, 0x0802, &[CTL_MSG_DELAY_1M, MIC_RES_384], 2516),
            (0x046d, 0x08e5, &[GET_SAMPLE_RATE], 2538),
            (0x046d, 0x094c, &[CTL_MSG_DELAY_1M, MIC_RES_384], 2540),
            (
                0x046d,
                0x0af7,
                &[CTL_MSG_DELAY_1M, SKIP_IFACE_SETUP, IFACE_DELAY],
                2555,
            ),
            (0x0499, 0x1516, &[GENERIC_IMPLICIT_FB], 2562),
            (0x0499, 0x1764, &[ALWAYS_SET_RATE], 2564),
            (0x0499, 0x1773, &[ALWAYS_SET_RATE], 2566),
            (
                0x0644,
                0x8047,
                &[CTL_MSG_DELAY, IFACE_DELAY, FORCE_IFACE_RESET],
                2603,
            ),
            (0x0bda, 0x8808, &[FORCE_IFACE_RESET, IFACE_DELAY], 2661),
            (0x0db0, 0xa073, &[SKIP_IFACE_SETUP], 2675),
            (0x0fd9, 0x0070, &[GENERIC_IMPLICIT_FB], 2687),
            (0x0fd9, 0x00a6, &[GENERIC_IMPLICIT_FB], 2689),
            (0x1237, 0x17b8, &[FORCE_IFACE_RESET, IFACE_DELAY], 2695),
            (0x194f, 0x0301, &[GET_SAMPLE_RATE], 2753),
            (0x262a, 0x0001, &[DSD_RAW], 2811),
            (0x262a, 0x1a0b, &[DSD_RAW], 2815),
            (0x2bdf, 0x0280, &[CTL_MSG_DELAY_1M], 2831),
            (0x3302, 0x39c3, &[DSD_RAW], 2853),
            (0x35d8, 0x011d, &[DSD_RAW], 2859),
        ];
        for (vendor, product, flags, line) in rows {
            let row = SOURCE_QUIRKS
                .iter()
                .find(|row| row.vendor_id == vendor && row.product_id == Some(product))
                .unwrap_or_else(|| panic!("{vendor:04x}:{product:04x} missing"));
            assert_eq!(row.flags, flags, "{vendor:04x}:{product:04x}");
            assert_eq!(row.source_line, line, "{vendor:04x}:{product:04x}");
            assert!(!row.reference_only);
        }
        // FMT-4: the four DSD_RAW dongles get the RAW_DATA word order.
        for (vendor, product) in [
            (0x262a, 0x0001),
            (0x262a, 0x1a0b),
            (0x3302, 0x39c3),
            (0x35d8, 0x011d),
        ] {
            assert_eq!(
                resolve(vendor, product, 0x0100, QuirkPolicy::SourceBacked),
                vec![Quirk::RawDsd32Be]
            );
        }
    }

    /// The tier of every flag, spelled out (LIFE-1). The match is exhaustive
    /// inside the crate, so a new flag cannot be added without a tier here.
    fn expected_tier(flag: AlsaQuirkFlag) -> QuirkPolicy {
        use AlsaQuirkFlag::*;
        match flag {
            // Pure delays (quirks.c:2230-2236, endpoint.c:950-951) and the
            // skipped UAC1 rate read-back (clock.c:497-498).
            CTL_MSG_DELAY | CTL_MSG_DELAY_1M | CTL_MSG_DELAY_5M | IFACE_DELAY | GET_SAMPLE_RATE => {
                QuirkPolicy::VerifiedOnly
            }
            SHARE_MEDIA_DEVICE
            | ALIGN_TRANSFER
            | TX_LENGTH
            | PLAYBACK_FIRST
            | SKIP_CLOCK_SELECTOR
            | IGNORE_CLOCK_SOURCE
            | ITF_USB_DSD_DAC
            | VALIDATE_RATES
            | DISABLE_AUTOSUSPEND
            | IGNORE_CTL_ERROR
            | DSD_RAW
            | SET_IFACE_FIRST
            | GENERIC_IMPLICIT_FB
            | SKIP_IMPLICIT_FB
            | IFACE_SKIP_CLOSE
            | FORCE_IFACE_RESET
            | FIXED_RATE
            | MIC_RES_16
            | MIC_RES_384
            | MIXER_PLAYBACK_MIN_MUTE
            | MIXER_CAPTURE_MIN_MUTE
            | SKIP_IFACE_SETUP
            | MIXER_PLAYBACK_LINEAR_VOL
            | MIXER_CAPTURE_LINEAR_VOL
            | IFB_SILENCE_ON_EMPTY
            | MIXER_GET_CUR_OK
            | PLAYBACK_URB_FIXUP
            | ALWAYS_SET_RATE
            | SWAP_RATES => QuirkPolicy::SourceBacked,
        }
    }

    #[test]
    fn each_flag_has_one_tier_and_only_delays_and_the_skipped_readback_apply_by_default() {
        use AlsaQuirkFlag::*;
        // usbaudio.h:268-301, QUIRK_TYPE_GET_SAMPLE_RATE = 0 .. SWAP_RATES = 33.
        let all = [
            GET_SAMPLE_RATE,
            SHARE_MEDIA_DEVICE,
            ALIGN_TRANSFER,
            TX_LENGTH,
            PLAYBACK_FIRST,
            SKIP_CLOCK_SELECTOR,
            IGNORE_CLOCK_SOURCE,
            ITF_USB_DSD_DAC,
            CTL_MSG_DELAY,
            CTL_MSG_DELAY_1M,
            CTL_MSG_DELAY_5M,
            IFACE_DELAY,
            VALIDATE_RATES,
            DISABLE_AUTOSUSPEND,
            IGNORE_CTL_ERROR,
            DSD_RAW,
            SET_IFACE_FIRST,
            GENERIC_IMPLICIT_FB,
            SKIP_IMPLICIT_FB,
            IFACE_SKIP_CLOSE,
            FORCE_IFACE_RESET,
            FIXED_RATE,
            MIC_RES_16,
            MIC_RES_384,
            MIXER_PLAYBACK_MIN_MUTE,
            MIXER_CAPTURE_MIN_MUTE,
            SKIP_IFACE_SETUP,
            MIXER_PLAYBACK_LINEAR_VOL,
            MIXER_CAPTURE_LINEAR_VOL,
            IFB_SILENCE_ON_EMPTY,
            MIXER_GET_CUR_OK,
            PLAYBACK_URB_FIXUP,
            ALWAYS_SET_RATE,
            SWAP_RATES,
        ];
        assert_eq!(all.len(), 34);
        for flag in all {
            let by_default = expected_tier(flag) == QuirkPolicy::VerifiedOnly;
            assert_eq!(
                flag.applies_under(QuirkPolicy::VerifiedOnly),
                by_default,
                "{flag:?}"
            );
            assert!(flag.applies_under(QuirkPolicy::SourceBacked), "{flag:?}");
        }
        let default_flags: Vec<_> = all
            .into_iter()
            .filter(|flag| flag.applies_under(QuirkPolicy::VerifiedOnly))
            .collect();
        assert_eq!(
            default_flags,
            [
                GET_SAMPLE_RATE,
                CTL_MSG_DELAY,
                CTL_MSG_DELAY_1M,
                CTL_MSG_DELAY_5M,
                IFACE_DELAY
            ]
        );
    }

    // LIFE-1: under the default policy an exact row yields only its delays and
    // the skipped read-back; every other flag waits for SourceBacked.
    #[test]
    fn the_default_policy_applies_only_the_default_tier_of_a_row() {
        use QuirkPolicy::{SourceBacked, VerifiedOnly};
        let rev = 0x0100;
        // MOONDROP Moonriver2 Ti, quirks.c:2839-2840: CTL_MSG_DELAY.
        assert_eq!(
            resolve(0x2fc6, 0xf06b, rev, VerifiedOnly),
            vec![Quirk::ControlMessageDelayUs(20_000)]
        );
        // AudioQuest DragonFly, quirks.c:2799-2800: GET_SAMPLE_RATE.
        assert_eq!(
            resolve(0x21b4, 0x0081, rev, VerifiedOnly),
            vec![Quirk::SkipSampleRateReadback]
        );
        // TEAC UD-701, quirks.c:2611-2613: the delays by default, the
        // interface reset only under SourceBacked.
        assert_eq!(
            resolve(0x0644, 0x806b, rev, VerifiedOnly),
            vec![
                Quirk::ControlMessageDelayUs(20_000),
                Quirk::InterfaceDelayMs(50)
            ]
        );
        assert!(resolve(0x0644, 0x806b, rev, SourceBacked).contains(&Quirk::ForceInterfaceReset));
        // Samsung AKG headset, quirks.c:2572-2573: 5 ms, but no selector rule.
        assert_eq!(
            resolve(0x04e8, 0xa051, rev, VerifiedOnly),
            vec![Quirk::ControlMessageDelayUs(5_000)]
        );
        // Behaviour-changing flags stay off by default.
        for (vendor, product, quirk) in [
            (0x054c, 0x0b8c, Quirk::SetInterfaceFirst), // Sony NW-A45, SET_IFACE_FIRST
            (0x262a, 0x0001, Quirk::RawDsd32Be),        // Fosi DS2, DSD_RAW
            (0x3703, 0x2000, Quirk::SwapBaseRate),      // NUX NAI-24, SWAP_RATES
            (0x0644, 0x805f, Quirk::ForceInterfaceReset), // TEAC Model 12
        ] {
            assert!(resolve(vendor, product, rev, VerifiedOnly).is_empty());
            assert_eq!(resolve(vendor, product, rev, SourceBacked), vec![quirk]);
        }
    }

    #[test]
    fn revision_bounds_are_inclusive_and_no_unknown_revision_is_invented() {
        let row = SourceQuirkEntry {
            vendor_id: 1,
            product_id: Some(2),
            bcd_device_min: Some(0x100),
            bcd_device_max: Some(0x200),
            reference_only: false,
            flags: &[],
            source_line: 1,
        };
        assert!(row.matches(1, 2, 0x100));
        assert!(row.matches(1, 2, 0x200));
        assert!(!row.matches(1, 2, 0xff));
        assert!(!row.matches(1, 3, 0x100));
    }
}
