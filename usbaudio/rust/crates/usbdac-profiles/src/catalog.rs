//! The shipped correction catalogue.
//!
//! The catalogue is a compact binary built from AutoEq's recommended
//! `ParametricEQ.txt` results. It is embedded in the library so an app can list
//! and search headphones without network access, files or a second asset pipeline.
//! The binary contains only the fitted parameters and a little attribution text;
//! it does not contain the measurement CSVs or target curves.

use std::sync::OnceLock;

use crate::biquad::Filter;
use crate::{Error, Result};

const MAGIC: &[u8; 4] = b"UPR1";
const FORMAT_VERSION: u16 = 1;
const ENTRY_SIZE: usize = 166;
const MAX_FILTERS: usize = 10;
const MAX_RESULTS: usize = 200;

/// What kind of headphone a correction was measured on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ProfileKind {
    OverEar,
    InEar,
    Earbud,
    Other,
}

impl ProfileKind {
    pub const fn code(self) -> &'static str {
        match self {
            Self::OverEar => "over_ear",
            Self::InEar => "in_ear",
            Self::Earbud => "earbud",
            Self::Other => "other",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::OverEar => "Over-ear",
            Self::InEar => "In-ear",
            Self::Earbud => "Earbud",
            Self::Other => "Headphone",
        }
    }

    fn from_byte(value: u8) -> Result<Self> {
        match value {
            0 => Ok(Self::OverEar),
            1 => Ok(Self::InEar),
            2 => Ok(Self::Earbud),
            3 => Ok(Self::Other),
            _ => Err(Error::CatalogCorrupt("unknown profile kind")),
        }
    }
}

/// The fields a search/list UI needs, without loading filters.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CorrectionProfileSummary<'a> {
    /// Stable catalogue id. Store this in the app's profile document.
    pub id: &'a str,
    /// The headphone model as AutoEq names it.
    pub name: &'a str,
    /// The measurement source, for example `oratory1990` or `crinacle`.
    pub source: &'a str,
    /// The rig/type part of the path, for example `711 in-ear`.
    pub rig: &'a str,
    pub kind: ProfileKind,
    /// AutoEq's own preamp. The processor may lower it further for safety.
    pub preamp_db: f32,
    /// Number of bands (AutoEq 4.x emits ten).
    pub filter_count: u8,
    /// The sample rate the profile was fitted at (44.1 kHz in AutoEq 4.x).
    pub design_rate_hz: u32,
    /// The largest boost of the cascade at the design rate, in dB.
    pub max_gain_db: f32,
}

impl<'a> CorrectionProfileSummary<'a> {
    /// One line for a search result, with the source to disambiguate variants
    /// that share a model name.
    pub fn subtitle(&self) -> String {
        format!("{} · {} ({})", self.kind.label(), self.source, self.rig)
    }
}

/// A catalogue entry with its bands.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CorrectionProfile<'a> {
    pub summary: CorrectionProfileSummary<'a>,
    filters: [Filter; MAX_FILTERS],
}

impl<'a> CorrectionProfile<'a> {
    /// The bands, in AutoEq order.
    pub fn filters(&self) -> &[Filter] {
        &self.filters[..self.summary.filter_count as usize]
    }

    /// The cascade magnitude at `freq_hz`, in dB (preamp excluded).
    pub fn response_db(&self, freq_hz: f64) -> f64 {
        self.filters()
            .iter()
            .map(|filter| filter.magnitude_db(self.summary.design_rate_hz, freq_hz))
            .sum()
    }

    /// A log-spaced curve from 20 Hz to 20 kHz for a UI graph, preamp excluded.
    /// `points` is clamped to 2..=512.
    pub fn curve(&self, points: usize) -> Vec<f32> {
        let points = points.clamp(2, 512);
        (0..points)
            .map(|index| {
                let fraction = index as f64 / (points - 1) as f64;
                self.response_db(20.0 * 1000f64.powf(fraction)) as f32
            })
            .collect()
    }

    /// The largest boost of the cascade at `sample_rate_hz`, over the audible
    /// band. The processor uses this to guarantee headroom at the rate actually
    /// in use, rather than trusting a value fitted at another rate.
    pub fn max_gain_db_at(&self, sample_rate_hz: u32) -> f64 {
        crate::biquad::cascade_max_gain_db(self.filters(), sample_rate_hz)
    }
}

/// The embedded AutoEq correction catalogue.
#[derive(Debug)]
pub struct Catalog<'a> {
    bytes: &'a [u8],
    count: usize,
    index_offset: usize,
    strings_offset: usize,
    strings_len: usize,
    version: &'a str,
}

impl<'a> Catalog<'a> {
    /// Parses and validates a catalogue. The embedded catalogue uses this too, so
    /// a corrupt asset fails with a named error instead of a panic in the UI.
    pub fn from_bytes(bytes: &'a [u8]) -> Result<Self> {
        if bytes.len() < 30 || &bytes[..4] != MAGIC {
            return Err(Error::CatalogCorrupt("bad magic"));
        }
        let format = read_u16(bytes, 4)?;
        if format != FORMAT_VERSION {
            return Err(Error::CatalogCorrupt("unsupported catalogue version"));
        }
        let count = read_u32(bytes, 8)? as usize;
        let index_offset = read_u32(bytes, 12)? as usize;
        let strings_offset = read_u32(bytes, 16)? as usize;
        let strings_len = read_u32(bytes, 20)? as usize;
        let version_len = read_u16(bytes, 28)? as usize;
        let version_start = 30usize;
        let version_end = version_start
            .checked_add(version_len)
            .ok_or(Error::CatalogCorrupt("version length overflow"))?;
        if version_end > bytes.len() {
            return Err(Error::CatalogCorrupt("version out of bounds"));
        }
        let version = std::str::from_utf8(&bytes[version_start..version_end])
            .map_err(|_| Error::CatalogCorrupt("version is not UTF-8"))?;
        let index_end = index_offset
            .checked_add(count.saturating_mul(ENTRY_SIZE))
            .ok_or(Error::CatalogCorrupt("index length overflow"))?;
        if index_end > bytes.len() {
            return Err(Error::CatalogCorrupt("index out of bounds"));
        }
        let strings_end = strings_offset
            .checked_add(strings_len)
            .ok_or(Error::CatalogCorrupt("string table overflow"))?;
        if strings_end > bytes.len() {
            return Err(Error::CatalogCorrupt("string table out of bounds"));
        }

        let catalog = Self {
            bytes,
            count,
            index_offset,
            strings_offset,
            strings_len,
            version,
        };
        for index in 0..count {
            catalog.entry(index)?;
        }
        Ok(catalog)
    }

    /// The catalogue compiled into the library.
    pub fn embedded() -> &'static Catalog<'static> {
        static EMBEDDED: OnceLock<Catalog<'static>> = OnceLock::new();
        EMBEDDED.get_or_init(|| {
            Catalog::from_bytes(include_bytes!("../assets/catalog.bin"))
                .expect("the embedded Passage Profiles catalogue is corrupt")
        })
    }

    /// The AutoEq revision the catalogue was built from, for diagnostics.
    pub fn version(&self) -> &'a str {
        self.version
    }

    /// Number of correction profiles in this build.
    pub fn profile_count(&self) -> usize {
        self.count
    }

    /// Searches model names. The query is normalised by removing case and
    /// punctuation, so `hd650`, `HD 650` and `Sennheiser HD-650` all match.
    /// Every token in a multi-word query must occur in the name. An empty query
    /// returns the first page in name order.
    ///
    /// Results are deterministic: exact name first, then prefix, then substring;
    /// ties are ordered by name and id. `limit` is clamped to 1..=200.
    pub fn search(&self, query: &str, limit: usize) -> Vec<CorrectionProfileSummary<'a>> {
        let limit = limit.clamp(1, MAX_RESULTS);
        let normalized_query = normalize(query);
        if normalized_query.is_empty() {
            return self.browse(0, limit);
        }
        let tokens: Vec<String> = query
            .split_whitespace()
            .map(normalize)
            .filter(|token| !token.is_empty())
            .collect();
        let token_refs: Vec<&str> = tokens.iter().map(String::as_str).collect();

        let mut matches: Vec<(u32, CorrectionProfileSummary<'a>)> = Vec::new();
        for index in 0..self.count {
            let Ok(summary) = self.summary(index) else {
                continue;
            };
            let search_text = self.search_text(index).unwrap_or("");
            let Some(score) = score(search_text, &normalized_query, &token_refs) else {
                continue;
            };
            matches.push((score, summary));
        }
        matches.sort_by(|left, right| {
            left.0
                .cmp(&right.0)
                .then_with(|| left.1.name.cmp(right.1.name))
                .then_with(|| left.1.id.cmp(right.1.id))
        });
        matches
            .into_iter()
            .take(limit)
            .map(|(_, summary)| summary)
            .collect()
    }

    /// A page of the catalogue in name order, for a browse list that has no query.
    pub fn browse(&self, offset: usize, limit: usize) -> Vec<CorrectionProfileSummary<'a>> {
        let limit = limit.clamp(1, MAX_RESULTS);
        (offset..self.count)
            .take(limit)
            .filter_map(|index| self.summary(index).ok())
            .collect()
    }

    /// Looks up one entry by its stable id.
    pub fn correction(&self, id: &str) -> Option<CorrectionProfile<'a>> {
        (0..self.count)
            .filter_map(|index| self.entry(index).ok())
            .find(|profile| profile.summary.id == id)
    }

    fn entry(&self, index: usize) -> Result<CorrectionProfile<'a>> {
        let summary = self.summary(index)?;
        let base = self.index_offset + index * ENTRY_SIZE;
        let filter_count = summary.filter_count as usize;
        if filter_count > MAX_FILTERS {
            return Err(Error::CatalogCorrupt("too many filters"));
        }
        let mut filters = [Filter::peaking(1_000.0, 0.0, 1.0); MAX_FILTERS];
        for (filter_index, slot) in filters.iter_mut().take(filter_count).enumerate() {
            let offset = base + 36 + filter_index * 13;
            // AutoEq writes PK, LSC and HSC: shelves at their midpoint frequency.
            let make = match self.bytes[offset] {
                0 => Filter::peaking,
                1 => Filter::low_shelf,
                2 => Filter::high_shelf,
                _ => return Err(Error::CatalogCorrupt("unknown filter kind")),
            };
            let freq_hz = read_f32(self.bytes, offset + 1)?;
            let gain_db = read_f32(self.bytes, offset + 5)?;
            let q = read_f32(self.bytes, offset + 9)?;
            if !freq_hz.is_finite() || freq_hz <= 0.0 {
                return Err(Error::CatalogCorrupt("invalid filter frequency"));
            }
            if !gain_db.is_finite() {
                return Err(Error::CatalogCorrupt("invalid filter gain"));
            }
            if !q.is_finite() || q <= 0.0 {
                return Err(Error::CatalogCorrupt("invalid filter Q"));
            }
            *slot = make(f64::from(freq_hz), f64::from(gain_db), f64::from(q));
        }
        Ok(CorrectionProfile { summary, filters })
    }

    fn summary(&self, index: usize) -> Result<CorrectionProfileSummary<'a>> {
        if index >= self.count {
            return Err(Error::CatalogCorrupt("index out of range"));
        }
        let base = self.index_offset + index * ENTRY_SIZE;
        let id = self.string(read_u32(self.bytes, base)? as usize)?;
        let name = self.string(read_u32(self.bytes, base + 4)? as usize)?;
        let _search = read_u32(self.bytes, base + 8)?;
        let source = self.string(read_u32(self.bytes, base + 12)? as usize)?;
        let rig = self.string(read_u32(self.bytes, base + 16)? as usize)?;
        let kind = ProfileKind::from_byte(self.bytes[base + 20])?;
        let filter_count = self.bytes[base + 21];
        let design_rate_hz = read_u32(self.bytes, base + 24)?;
        let preamp_db = read_f32(self.bytes, base + 28)?;
        let max_gain_db = read_f32(self.bytes, base + 32)?;
        if !preamp_db.is_finite() || !max_gain_db.is_finite() {
            return Err(Error::CatalogCorrupt("invalid profile gain"));
        }
        if design_rate_hz == 0 {
            return Err(Error::CatalogCorrupt("invalid design rate"));
        }
        Ok(CorrectionProfileSummary {
            id,
            name,
            source,
            rig,
            kind,
            preamp_db,
            filter_count,
            design_rate_hz,
            max_gain_db,
        })
    }

    fn search_text(&self, index: usize) -> Result<&'a str> {
        let base = self.index_offset + index * ENTRY_SIZE;
        self.string(read_u32(self.bytes, base + 8)? as usize)
    }

    fn string(&self, offset: usize) -> Result<&'a str> {
        if offset >= self.strings_len {
            return Err(Error::CatalogCorrupt("string offset out of range"));
        }
        let start = self.strings_offset + offset;
        let end_of_table = self.strings_offset + self.strings_len;
        let tail = self
            .bytes
            .get(start..end_of_table)
            .ok_or(Error::CatalogCorrupt("string out of bounds"))?;
        let length = tail
            .iter()
            .position(|byte| *byte == 0)
            .ok_or(Error::CatalogCorrupt("unterminated string"))?;
        std::str::from_utf8(&tail[..length])
            .map_err(|_| Error::CatalogCorrupt("string is not UTF-8"))
    }
}

fn normalize(value: &str) -> String {
    let mut normalized = String::with_capacity(value.len());
    for character in value.chars() {
        if character.is_alphanumeric() {
            for lower in character.to_lowercase() {
                normalized.push(lower);
            }
        }
    }
    normalized
}

/// `search_text` is the catalogue's pre-normalised, punctuation-free, lower-case
/// name. A query matches when it is a substring, or when every word of the query
/// is a substring (so `sony xm5` finds `Sony WH-1000XM5`).
fn score(search_text: &str, query: &str, tokens: &[&str]) -> Option<u32> {
    if query.is_empty() {
        return Some(0);
    }
    let base = if search_text == query {
        0
    } else if search_text.starts_with(query) {
        1_000
    } else if let Some(position) = search_text.find(query) {
        2_000 + position as u32
    } else {
        if !tokens.iter().all(|token| search_text.contains(token)) {
            return None;
        }
        let position = tokens
            .iter()
            .map(|token| search_text.find(token).unwrap_or(999) as u32)
            .sum::<u32>();
        3_000 + position.min(999)
    };
    Some(base)
}

fn read_u16(bytes: &[u8], offset: usize) -> Result<u16> {
    let slice = bytes
        .get(offset..offset + 2)
        .ok_or(Error::CatalogCorrupt("read past end"))?;
    Ok(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32(bytes: &[u8], offset: usize) -> Result<u32> {
    let slice = bytes
        .get(offset..offset + 4)
        .ok_or(Error::CatalogCorrupt("read past end"))?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn read_f32(bytes: &[u8], offset: usize) -> Result<f32> {
    Ok(f32::from_bits(read_u32(bytes, offset)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalization_folds_case_and_punctuation() {
        assert_eq!(normalize("Sennheiser HD 650"), "sennheiserhd650");
        assert_eq!(normalize("HD-650"), "hd650");
        assert_eq!(normalize("7Hz Salnotes Zero"), "7hzsalnoteszero");
    }

    #[test]
    fn score_prefers_exact_then_prefix_then_contains() {
        let tokens = ["hd", "650"];
        assert!(score("hd 650", "hd 650", &tokens) < score("sennheiser hd 650", "hd 650", &tokens));
        assert!(
            score("hd 650 pro", "hd 650", &tokens) < score("something hd 650", "hd 650", &tokens)
        );
        assert!(score("sony wh1000xm5", "hd 650", &tokens).is_none());
    }
}
