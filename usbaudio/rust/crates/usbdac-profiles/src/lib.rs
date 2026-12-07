//! **Passage Profiles** — user-owned playback profiles applied before the DAC driver.
//!
//! The module owns the *personalisation* layer, not the transport. A profile is a
//! versioned bundle of DSP stages; the first stage is headphone correction built
//! from the [AutoEq](https://github.com/jaakkopasanen/AutoEq) parametric results.
//! Future stages (hearing compensation, crossfeed, loudness, per-DAC preferences)
//! extend the same profile without adding a second settings model to every app.
//!
//! The module deliberately does three things and nothing else:
//!
//! 1. Ships a searchable catalogue of correction profiles, so an app never has to
//!    learn or embed the list of supported headphones.
//! 2. Encodes and validates an app-owned profile document (`usbdac.profiles/v1`),
//!    including AutoEq-style bass boost, treble boost and a per-band max gain.
//! 3. Applies the profile to PCM frames immediately before they are written to the
//!    driver, and reports what it did (effective preamp, peak gain, clipping,
//!    stages) plus the correction curve a UI draws.
//!
//! It does not store profiles, download data, open files, touch the USB device,
//! or decide what "bit-perfect" means for the app. The app owns persistence and
//! the user's choice; the transport still owns the bit-perfect verdict.
//!
//! ```no_run
//! use usbdac_profiles::{Catalog, PassageProfile, PcmFormat, ProfileProcessor, SampleEncoding};
//!
//! # fn demo(bytes: &mut [u8]) -> usbdac_profiles::Result<()> {
//! let catalog = Catalog::embedded();
//! let profile = PassageProfile::from_json(r#"{
//!     "schema": "usbdac.profiles/v1",
//!     "enabled": true,
//!     "headphoneCorrection": { "profile": "oratory1990/over-ear/Sennheiser HD 650" }
//! }"#)?;
//! let format = PcmFormat::new(48_000, 2, 16, 2, SampleEncoding::SignedInt)?;
//! let mut processor = ProfileProcessor::new(catalog, &profile, format)?;
//! processor.process(bytes);
//! # Ok(()) }
//! ```
//!
//! ## Honesty
//!
//! Headphone correction changes sample values by design. A stream through this
//! module is never bit-perfect, and [`ProfileProcessor`] does not try to pretend
//! otherwise. It is also not lossy in the codec sense: the source file is
//! untouched and the correction is a linear filter. The application-facing
//! signal-path model (see the design document) describes the two facts
//! separately: what the source is, and what the library did to it.

mod biquad;
mod catalog;
mod config;
pub mod eqapo;
mod processor;
#[cfg(test)]
mod reference_vectors;

pub use biquad::{Filter, FilterKind, Width};
pub use catalog::{Catalog, CorrectionProfile, CorrectionProfileSummary, ProfileKind};
pub use config::{
    BandType, HeadphoneCorrection, ParametricBand, ParametricEq, PassageProfile, Stage,
    AUTOEQ_DEFAULT_MAX_GAIN_DB, BASS_BOOST_FC_HZ, BOOST_Q, MAX_BOOST_DB, MAX_EQ_PREAMP_DB,
    MAX_GAIN_CEILING_DB, MIN_EQ_PREAMP_DB, PROFILE_SCHEMA, STAGE_TYPES, TREBLE_BOOST_FC_HZ,
};
pub use processor::{
    PcmFormat, ProfileCurve, ProfileProcessor, SampleEncoding, StageInfo, DEFAULT_CROSSFADE_MS,
};

/// Errors from profile validation or processing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The profile document is invalid; the string names the field or rule.
    InvalidConfig(String),
    /// A stage type this build does not implement. Applying the rest silently
    /// would play something other than the profile the user saved.
    UnsupportedStage(String),
    /// The referenced catalogue entry is not in this build's catalogue.
    ProfileNotFound(String),
    /// The PCM layout cannot be processed (depth, slot or encoding).
    UnsupportedFormat(String),
    /// More than two channels. Correction profiles are stereo/mono only; guessing
    /// which channels are the headphones would be wrong for surround content.
    UnsupportedChannelCount(u8),
    /// The embedded or supplied catalogue is malformed.
    CatalogCorrupt(&'static str),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidConfig(message) => write!(f, "invalid profile: {message}"),
            Self::UnsupportedStage(stage) => write!(f, "unsupported profile stage: {stage}"),
            Self::ProfileNotFound(id) => write!(f, "correction profile not found: {id}"),
            Self::UnsupportedFormat(message) => write!(f, "unsupported PCM format: {message}"),
            Self::UnsupportedChannelCount(channels) => {
                write!(
                    f,
                    "unsupported channel count: {channels} (profiles are mono or stereo)"
                )
            }
            Self::CatalogCorrupt(message) => {
                write!(f, "correction catalogue is corrupt: {message}")
            }
        }
    }
}

impl std::error::Error for Error {}

/// The module's result type.
pub type Result<T> = std::result::Result<T, Error>;

/// Version of this crate, for diagnostics.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
