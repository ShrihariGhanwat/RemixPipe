//! The app-owned profile document.
//!
//! A profile is deliberately a *document*, not library state: the app persists it,
//! names it, and decides which one is active. The library validates it, applies it
//! and can explain it. A profile is a list of typed stages, so later stages
//! (hearing compensation, crossfeed, loudness, per-DAC preferences) can be added
//! without giving every app a second settings model.

use serde::{Deserialize, Serialize};

use crate::biquad::{Filter, FilterKind, Width};
use crate::eqapo::{self, EqBand, MAX_EQ_BANDS, MAX_STORED_BANDS};
use crate::{Error, Result};

/// The only profile schema this build understands.
pub const PROFILE_SCHEMA: &str = "usbdac.profiles/v1";

/// AutoEq's default bass-boost shelf: 105 Hz, Q 0.7.
pub const BASS_BOOST_FC_HZ: f32 = 105.0;
/// AutoEq's default treble-boost shelf: 10 kHz, Q 0.7.
pub const TREBLE_BOOST_FC_HZ: f32 = 10_000.0;
/// The Q AutoEq uses for both boost shelves.
pub const BOOST_Q: f32 = 0.7;
/// AutoEq's optimizer default for `--max-gain`; a suggested starting point for
/// the ceiling, not the value already used by every shipped profile.
pub const AUTOEQ_DEFAULT_MAX_GAIN_DB: f32 = 6.0;
/// The widest boost/cut the stage accepts, in dB.
pub const MAX_BOOST_DB: f32 = 12.0;
/// The highest per-band ceiling the user may set.
pub const MAX_GAIN_CEILING_DB: f32 = 24.0;

fn default_schema() -> String {
    PROFILE_SCHEMA.to_string()
}

/// One headphone-correction stage: a reference into the shipped AutoEq catalogue.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HeadphoneCorrection {
    /// Catalogue id, for example `oratory1990/over-ear/Sennheiser HD 650`.
    /// The app stores this, not the filter coefficients, so a catalogue update can
    /// improve the correction without migrating every saved profile.
    pub profile: String,
    /// Extra attenuation on top of the profile's preamp, in dB. `0.0` is neutral;
    /// the value must be in `[-24.0, 0.0]`. Positive values are refused rather
    /// than silently clipped.
    #[serde(default)]
    pub extra_headroom_db: f32,
    /// Extra bass shelf on top of the AutoEq fit: a low shelf at 105 Hz, Q 0.7.
    /// `0.0` is neutral; `-12..=12` dB. Positive values add a boost, negative
    /// values a cut.
    #[serde(default)]
    pub bass_boost_db: f32,
    /// Extra treble shelf on top of the AutoEq fit: a high shelf at 10 kHz,
    /// Q 0.7. `0.0` is neutral; `-12..=12` dB.
    #[serde(default)]
    pub treble_boost_db: f32,
    /// Optional per-band ceiling for positive gains, in dB (`0..=24`). `null`
    /// keeps the AutoEq fit as shipped. This is a post-fit constraint, not a
    /// re-optimisation; the graph and the processor report the clamped result.
    #[serde(default)]
    pub max_gain_db: Option<f32>,
    /// Catalogue version the profile was selected against. Informational: the
    /// processor still applies a matching id, but the app can tell the user that
    /// the correction changed after a library update.
    #[serde(default)]
    pub catalog_version: Option<String>,
}

/// The filter type of a stored band, by its JSON name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum BandType {
    Peaking,
    LowShelf,
    HighShelf,
    LowPass,
    HighPass,
    BandPass,
    Notch,
    AllPass,
}

impl From<BandType> for FilterKind {
    fn from(value: BandType) -> Self {
        match value {
            BandType::Peaking => Self::Peaking,
            BandType::LowShelf => Self::LowShelf,
            BandType::HighShelf => Self::HighShelf,
            BandType::LowPass => Self::LowPass,
            BandType::HighPass => Self::HighPass,
            BandType::BandPass => Self::BandPass,
            BandType::Notch => Self::Notch,
            BandType::AllPass => Self::AllPass,
        }
    }
}

impl From<FilterKind> for BandType {
    fn from(value: FilterKind) -> Self {
        match value {
            FilterKind::Peaking => Self::Peaking,
            FilterKind::LowShelf => Self::LowShelf,
            FilterKind::HighShelf => Self::HighShelf,
            FilterKind::LowPass => Self::LowPass,
            FilterKind::HighPass => Self::HighPass,
            FilterKind::BandPass => Self::BandPass,
            FilterKind::Notch => Self::Notch,
            FilterKind::AllPass => Self::AllPass,
        }
    }
}

/// One stored band of a [`ParametricEq`]. Exactly one of `q`, `slope` and
/// `bandwidthOctaves` describes its width.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ParametricBand {
    #[serde(rename = "type")]
    pub band_type: BandType,
    /// A disabled band is kept in the document but not processed.
    #[serde(default = "default_true")]
    pub enabled: bool,
    pub frequency_hz: f64,
    /// Required for peaking and shelves; absent for the other types.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gain_db: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub q: Option<f64>,
    /// Shelf slope S (Equalizer APO `<n>dB` divided by 12).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slope: Option<f64>,
    /// Bandwidth in octaves (Equalizer APO `BW Oct`); not for shelves.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bandwidth_octaves: Option<f64>,
    /// Equalizer APO `LS`/`HS` with a width: `frequencyHz` is a corner
    /// frequency. Shelves only.
    #[serde(default, skip_serializing_if = "is_false")]
    pub corner_frequency: bool,
}

fn default_true() -> bool {
    true
}

fn is_false(value: &bool) -> bool {
    !*value
}

impl ParametricBand {
    /// The band as a filter, after checking it.
    pub fn to_band(&self) -> std::result::Result<EqBand, String> {
        let kind = FilterKind::from(self.band_type);
        let width = match (self.q, self.slope, self.bandwidth_octaves) {
            (Some(q), None, None) => Width::Q(q),
            (None, Some(s), None) => Width::Slope(s),
            (None, None, Some(bw)) => Width::Octaves(bw),
            _ => {
                return Err("set exactly one of q, slope and bandwidthOctaves".to_string());
            }
        };
        let gain_db = match (kind.uses_gain(), self.gain_db) {
            (true, Some(gain)) => gain,
            (true, None) => return Err(format!("a {} band needs gainDb", kind.code())),
            (false, None) => 0.0,
            (false, Some(_)) => {
                return Err(format!("a {} band has no gain; remove gainDb", kind.code()));
            }
        };
        let filter = Filter {
            kind,
            freq_hz: self.frequency_hz,
            gain_db,
            width,
            corner_frequency: self.corner_frequency,
        };
        filter.validate()?;
        Ok(EqBand {
            enabled: self.enabled,
            filter,
        })
    }

    fn from_band(band: &EqBand) -> Self {
        let filter = band.filter;
        let (q, slope, bandwidth_octaves) = match filter.width {
            Width::Q(q) => (Some(q), None, None),
            Width::Slope(s) => (None, Some(s), None),
            Width::Octaves(bw) => (None, None, Some(bw)),
        };
        Self {
            band_type: BandType::from(filter.kind),
            enabled: band.enabled,
            frequency_hz: filter.freq_hz,
            gain_db: filter.kind.uses_gain().then_some(filter.gain_db),
            q,
            slope,
            bandwidth_octaves,
            corner_frequency: filter.corner_frequency,
        }
    }
}

/// The quietest and loudest preamp a stored EQ may ask for, in dB. The
/// processor still lowers it to keep the cascade below full scale.
pub const MIN_EQ_PREAMP_DB: f64 = -60.0;
pub const MAX_EQ_PREAMP_DB: f64 = 30.0;

/// A parametric EQ the listener imported or built: the stored form of an
/// Equalizer APO `ParametricEQ.txt`, with its name and source.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ParametricEq {
    /// Display name, for example the headphone model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Where it came from, for example `Equalizer APO` or a URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// The file's `Preamp:` total, in dB.
    #[serde(default)]
    pub preamp_db: f64,
    pub bands: Vec<ParametricBand>,
}

impl ParametricEq {
    /// Imports Equalizer APO parametric-EQ text, as AutoEq, Squiglink and
    /// most headphone databases export it. See [`crate::eqapo`] for the rules.
    pub fn from_equalizer_apo(text: &str, name: Option<String>) -> Result<Self> {
        let parsed = eqapo::parse(text).map_err(Error::InvalidConfig)?;
        if parsed.bands.is_empty() {
            return Err(Error::InvalidConfig(
                "the file has no filter bands".to_string(),
            ));
        }
        let eq = Self {
            name,
            source: Some("Equalizer APO".to_string()),
            preamp_db: parsed.preamp_db,
            bands: parsed.bands.iter().map(ParametricBand::from_band).collect(),
        };
        eq.validate()?;
        Ok(eq)
    }

    /// The bands as filters, disabled ones included.
    pub fn eq_bands(&self) -> Result<Vec<EqBand>> {
        self.bands
            .iter()
            .enumerate()
            .map(|(index, band)| {
                band.to_band().map_err(|message| {
                    Error::InvalidConfig(format!("parametricEq.bands[{index}]: {message}"))
                })
            })
            .collect()
    }

    fn validate(&self) -> Result<()> {
        if self.bands.len() > MAX_STORED_BANDS {
            return Err(Error::InvalidConfig(format!(
                "parametricEq may store at most {MAX_STORED_BANDS} bands, found {}",
                self.bands.len()
            )));
        }
        let enabled = self.bands.iter().filter(|band| band.enabled).count();
        if enabled > MAX_EQ_BANDS {
            return Err(Error::InvalidConfig(format!(
                "parametricEq may enable at most {MAX_EQ_BANDS} bands, found {enabled}"
            )));
        }
        if !self.preamp_db.is_finite()
            || !(MIN_EQ_PREAMP_DB..=MAX_EQ_PREAMP_DB).contains(&self.preamp_db)
        {
            return Err(Error::InvalidConfig(format!(
                "parametricEq.preampDb must be between {MIN_EQ_PREAMP_DB} and {MAX_EQ_PREAMP_DB} dB, found {}",
                self.preamp_db
            )));
        }
        self.eq_bands().map(|_| ())
    }
}

/// A typed profile stage.
///
/// The tag is the stable public name. A newer document with a stage this build
/// does not know is refused with [`Error::UnsupportedStage`], never applied
/// partially: playing something other than the profile the user saved is worse
/// than saying the profile needs a newer library.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum Stage {
    /// AutoEq parametric correction for one headphone model.
    HeadphoneCorrection(HeadphoneCorrection),
    /// A parametric EQ stored in the profile, for example an imported
    /// Equalizer APO file.
    ParametricEq(ParametricEq),
}

/// The stage `type` names this build understands.
pub const STAGE_TYPES: [&str; 2] = ["headphoneCorrection", "parametricEq"];

impl Stage {
    /// Stable stage name used in diagnostics and the JNI bridge.
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::HeadphoneCorrection(_) => "headphone_correction",
            Self::ParametricEq(_) => "parametric_eq",
        }
    }

    fn validate(&self) -> Result<()> {
        match self {
            Self::HeadphoneCorrection(correction) => correction.validate(),
            Self::ParametricEq(eq) => eq.validate(),
        }
    }
}

/// A user-owned playback profile.
///
/// `enabled = false` is the default and means the driver receives the app's
/// samples unchanged. Disabling a profile keeps its stages so the listener does
/// not lose the settings by turning it off.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PassageProfile {
    #[serde(default = "default_schema")]
    pub schema: String,
    /// App-owned identity, preserved across a JSON round trip. The library does
    /// not generate ids or resolve duplicates.
    #[serde(default)]
    pub id: Option<String>,
    /// App-owned display name, preserved across a JSON round trip.
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub stages: Vec<Stage>,
}

impl Default for PassageProfile {
    fn default() -> Self {
        Self {
            schema: default_schema(),
            id: None,
            name: None,
            enabled: false,
            stages: Vec::new(),
        }
    }
}

impl PassageProfile {
    /// Parses a profile. Unknown stage types are reported with their name; a
    /// malformed document is [`Error::InvalidConfig`]. Unknown *top-level*
    /// fields are ignored so app metadata can live beside the profile.
    pub fn from_json(json: &str) -> Result<Self> {
        let value: serde_json::Value =
            serde_json::from_str(json).map_err(|error| Error::InvalidConfig(error.to_string()))?;
        if let Some(stages) = value.get("stages").and_then(|stages| stages.as_array()) {
            for stage in stages {
                if let Some(kind) = stage.get("type").and_then(|kind| kind.as_str()) {
                    if !STAGE_TYPES.contains(&kind) {
                        return Err(Error::UnsupportedStage(kind.to_string()));
                    }
                }
            }
        }
        let profile: Self = serde_json::from_value(value)
            .map_err(|error| Error::InvalidConfig(error.to_string()))?;
        profile.validate()?;
        Ok(profile)
    }

    /// Serialises the profile as the stable `usbdac.profiles/v1` document.
    pub fn to_json(&self) -> Result<String> {
        serde_json::to_string_pretty(self).map_err(|error| Error::InvalidConfig(error.to_string()))
    }

    /// Structural validation. Catalogue existence is checked when a processor is
    /// built, because a profile can be stored while the catalogue is unavailable.
    pub fn validate(&self) -> Result<()> {
        if self.schema != PROFILE_SCHEMA {
            return Err(Error::InvalidConfig(format!(
                "schema must be {PROFILE_SCHEMA}, found {}",
                self.schema
            )));
        }
        if self.enabled && self.stages.is_empty() {
            return Err(Error::InvalidConfig(
                "an enabled profile needs at least one stage".to_string(),
            ));
        }
        let corrections = self
            .stages
            .iter()
            .filter(|stage| matches!(stage, Stage::HeadphoneCorrection(_)))
            .count();
        if corrections > 1 {
            return Err(Error::InvalidConfig(
                "a profile may contain one headphone correction".to_string(),
            ));
        }
        let equalizers = self
            .stages
            .iter()
            .filter(|stage| matches!(stage, Stage::ParametricEq(_)))
            .count();
        if equalizers > 1 {
            return Err(Error::InvalidConfig(
                "a profile may contain one parametric EQ".to_string(),
            ));
        }
        for stage in &self.stages {
            stage.validate()?;
        }
        Ok(())
    }

    /// The headphone-correction stage, when the profile has one.
    pub fn headphone_correction(&self) -> Option<&HeadphoneCorrection> {
        self.stages.iter().find_map(|stage| match stage {
            Stage::HeadphoneCorrection(correction) => Some(correction),
            Stage::ParametricEq(_) => None,
        })
    }

    /// The parametric-EQ stage, when the profile has one.
    pub fn parametric_eq(&self) -> Option<&ParametricEq> {
        self.stages.iter().find_map(|stage| match stage {
            Stage::ParametricEq(eq) => Some(eq),
            Stage::HeadphoneCorrection(_) => None,
        })
    }

    /// The stage names this build understands, in profile order.
    pub fn stage_kinds(&self) -> Vec<&'static str> {
        self.stages.iter().map(Stage::kind).collect()
    }
}

impl HeadphoneCorrection {
    fn validate(&self) -> Result<()> {
        if self.profile.trim().is_empty() {
            return Err(Error::InvalidConfig(
                "headphoneCorrection.profile must not be empty".to_string(),
            ));
        }
        if !self.extra_headroom_db.is_finite() || !(-24.0..=0.0).contains(&self.extra_headroom_db) {
            return Err(Error::InvalidConfig(format!(
                "headphoneCorrection.extraHeadroomDb must be between -24 and 0 dB, found {}",
                self.extra_headroom_db
            )));
        }
        for (name, value) in [
            ("bassBoostDb", self.bass_boost_db),
            ("trebleBoostDb", self.treble_boost_db),
        ] {
            if !value.is_finite() || !(-MAX_BOOST_DB..=MAX_BOOST_DB).contains(&value) {
                return Err(Error::InvalidConfig(format!(
                    "headphoneCorrection.{name} must be between {} and {} dB, found {value}",
                    -MAX_BOOST_DB, MAX_BOOST_DB
                )));
            }
        }
        if let Some(max_gain) = self.max_gain_db {
            if !max_gain.is_finite() || !(0.0..=MAX_GAIN_CEILING_DB).contains(&max_gain) {
                return Err(Error::InvalidConfig(format!(
                    "headphoneCorrection.maxGainDb must be between 0 and {} dB, found {max_gain}",
                    MAX_GAIN_CEILING_DB
                )));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn minimal_document_round_trips() {
        let profile = PassageProfile::from_json(
            r#"{
                "schema": "usbdac.profiles/v1",
                "enabled": true,
                "stages": [
                    {
                        "type": "headphoneCorrection",
                        "profile": "oratory1990/over-ear/Sennheiser HD 650"
                    }
                ]
            }"#,
        )
        .unwrap();
        assert!(profile.enabled);
        assert_eq!(
            profile.headphone_correction().unwrap().profile,
            "oratory1990/over-ear/Sennheiser HD 650"
        );
        let json = profile.to_json().unwrap();
        let again = PassageProfile::from_json(&json).unwrap();
        assert_eq!(profile, again);
    }

    #[test]
    fn app_metadata_is_preserved() {
        let profile = PassageProfile::from_json(
            r#"{
                "schema": "usbdac.profiles/v1",
                "id": "8d3c1f2e",
                "name": "My HD 650",
                "enabled": false
            }"#,
        )
        .unwrap();
        assert_eq!(profile.id.as_deref(), Some("8d3c1f2e"));
        assert_eq!(profile.name.as_deref(), Some("My HD 650"));
        let again = PassageProfile::from_json(&profile.to_json().unwrap()).unwrap();
        assert_eq!(profile, again);
    }

    #[test]
    fn disabled_profile_keeps_its_stages() {
        let profile = PassageProfile::from_json(
            r#"{
                "schema": "usbdac.profiles/v1",
                "enabled": false,
                "stages": [{"type": "headphoneCorrection", "profile": "x"}]
            }"#,
        )
        .unwrap();
        assert!(!profile.enabled);
        assert_eq!(profile.stages.len(), 1);
    }

    #[test]
    fn enabled_profile_without_a_stage_is_refused() {
        let error =
            PassageProfile::from_json(r#"{"schema": "usbdac.profiles/v1", "enabled": true}"#)
                .unwrap_err();
        assert!(matches!(error, Error::InvalidConfig(_)));
    }

    #[test]
    fn positive_headroom_is_refused() {
        let error = PassageProfile::from_json(
            r#"{
                "schema": "usbdac.profiles/v1",
                "enabled": true,
                "stages": [{"type": "headphoneCorrection", "profile": "x", "extraHeadroomDb": 3.0}]
            }"#,
        )
        .unwrap_err();
        assert!(matches!(error, Error::InvalidConfig(_)));
    }

    #[test]
    fn unknown_stage_is_named() {
        let error = PassageProfile::from_json(
            r#"{
                "schema": "usbdac.profiles/v1",
                "enabled": true,
                "stages": [{"type": "crossfeed", "amount": 0.3}]
            }"#,
        )
        .unwrap_err();
        assert_eq!(error, Error::UnsupportedStage("crossfeed".to_string()));
    }

    #[test]
    fn customization_fields_round_trip() {
        let profile = PassageProfile::from_json(
            r#"{
                "schema": "usbdac.profiles/v1",
                "enabled": true,
                "stages": [{
                    "type": "headphoneCorrection",
                    "profile": "oratory1990/over-ear/Sennheiser HD 650",
                    "bassBoostDb": 4.5,
                    "trebleBoostDb": -2.0,
                    "maxGainDb": 6.0
                }]
            }"#,
        )
        .unwrap();
        let correction = profile.headphone_correction().unwrap();
        assert_eq!(correction.bass_boost_db, 4.5);
        assert_eq!(correction.treble_boost_db, -2.0);
        assert_eq!(correction.max_gain_db, Some(6.0));
        let json = profile.to_json().unwrap();
        assert!(json.contains("\"bassBoostDb\": 4.5"));
        assert!(json.contains("\"maxGainDb\": 6.0"));
        let again = PassageProfile::from_json(&json).unwrap();
        assert_eq!(profile, again);
    }

    #[test]
    fn out_of_range_customization_is_refused() {
        for fragment in [
            r#""bassBoostDb": 13.0"#,
            r#""trebleBoostDb": -13.0"#,
            r#""maxGainDb": -1.0"#,
            r#""maxGainDb": 25.0"#,
        ] {
            let json = format!(
                r#"{{
                    "schema": "usbdac.profiles/v1",
                    "enabled": true,
                    "stages": [{{"type": "headphoneCorrection", "profile": "x", {fragment}}}]
                }}"#
            );
            assert!(
                matches!(
                    PassageProfile::from_json(&json),
                    Err(Error::InvalidConfig(_))
                ),
                "accepted {fragment}"
            );
        }
    }

    #[test]
    fn two_headphone_corrections_are_refused() {
        let error = PassageProfile::from_json(
            r#"{
                "schema": "usbdac.profiles/v1",
                "enabled": true,
                "stages": [
                    {"type": "headphoneCorrection", "profile": "a"},
                    {"type": "headphoneCorrection", "profile": "b"}
                ]
            }"#,
        )
        .unwrap_err();
        assert!(
            matches!(error, Error::InvalidConfig(message) if message.contains("one headphone correction"))
        );
    }

    #[test]
    fn imported_eq_round_trips_through_the_profile_document() {
        let eq = ParametricEq::from_equalizer_apo(
            "Preamp: -6.2 dB\n\
             Filter 1: ON LS 6dB Fc 100 Hz Gain 5 dB\n\
             Filter 2: OFF PK Fc 240 Hz Gain -2.1 dB BW Oct 1.5\n\
             Filter 3: ON LP Fc 18000 Hz\n",
            Some("HD 650".to_string()),
        )
        .unwrap();
        let profile = PassageProfile {
            enabled: true,
            stages: vec![Stage::ParametricEq(eq.clone())],
            ..PassageProfile::default()
        };
        let json = profile.to_json().unwrap();
        assert!(json.contains("\"type\": \"parametricEq\""), "{json}");
        assert!(json.contains("\"cornerFrequency\": true"), "{json}");
        assert!(!json.contains("\"gainDb\": 0.0"), "{json}");
        let again = PassageProfile::from_json(&json).unwrap();
        assert_eq!(again.parametric_eq(), Some(&eq));
        assert!(!again.parametric_eq().unwrap().bands[1].enabled);
    }

    #[test]
    fn stored_bands_need_one_width_and_the_right_gain() {
        for band in [
            r#"{"type": "peaking", "frequencyHz": 1000, "gainDb": 2}"#,
            r#"{"type": "peaking", "frequencyHz": 1000, "gainDb": 2, "q": 1, "slope": 1}"#,
            r#"{"type": "peaking", "frequencyHz": 1000, "q": 1}"#,
            r#"{"type": "lowPass", "frequencyHz": 1000, "gainDb": 2, "q": 0.7}"#,
            r#"{"type": "peaking", "frequencyHz": 1000, "gainDb": 2, "slope": 0.5}"#,
            r#"{"type": "lowShelf", "frequencyHz": 100, "gainDb": 2, "bandwidthOctaves": 1}"#,
            r#"{"type": "peaking", "frequencyHz": -1, "gainDb": 2, "q": 1}"#,
        ] {
            let json = format!(
                r#"{{"schema": "usbdac.profiles/v1", "enabled": true,
                    "stages": [{{"type": "parametricEq", "bands": [{band}]}}]}}"#
            );
            assert!(
                matches!(
                    PassageProfile::from_json(&json),
                    Err(Error::InvalidConfig(_))
                ),
                "accepted {band}"
            );
        }
    }

    #[test]
    fn a_correction_and_an_eq_can_share_a_profile() {
        let profile = PassageProfile::from_json(
            r#"{
                "schema": "usbdac.profiles/v1",
                "enabled": true,
                "stages": [
                    {"type": "headphoneCorrection", "profile": "a"},
                    {"type": "parametricEq", "bands": [
                        {"type": "peaking", "frequencyHz": 1000, "gainDb": -2, "q": 1}
                    ]}
                ]
            }"#,
        )
        .unwrap();
        assert_eq!(
            profile.stage_kinds(),
            ["headphone_correction", "parametric_eq"]
        );
        assert_eq!(profile.headphone_correction().unwrap().profile, "a");
    }

    #[test]
    fn wrong_schema_is_refused() {
        let error =
            PassageProfile::from_json(r#"{"schema": "usbdac.profiles/v2", "enabled": false}"#)
                .unwrap_err();
        assert!(matches!(error, Error::InvalidConfig(_)));
    }

    #[test]
    fn unknown_top_level_fields_are_ignored() {
        let profile = PassageProfile::from_json(
            r#"{
                "schema": "usbdac.profiles/v1",
                "enabled": false,
                "name": "My listening profile"
            }"#,
        )
        .unwrap();
        assert!(!profile.enabled);
        assert!(profile.stage_kinds().is_empty());
    }
}
