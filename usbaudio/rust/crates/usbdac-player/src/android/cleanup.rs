//! Strict per-playback, sealed-participant cleanup proof. No result is inferred from a timer.
use crate::{PlaybackError, Result};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};

pub(crate) fn validate(
    bytes: &[u8],
    runtime: i64,
    playback: i64,
    close: i64,
    cleanup: i64,
) -> Result<()> {
    let bad = || PlaybackError::BridgeFailed;
    if bytes.is_empty()
        || bytes.len() > 65536
        || runtime <= 0
        || playback <= 0
        || close <= 0
        || cleanup <= close
    {
        return Err(bad());
    }
    let value: serde_json::Value = serde_json::from_slice(bytes).map_err(|_| bad())?;
    let map = value.as_object().ok_or_else(bad)?;
    let expected_fields = [
        "magic",
        "version",
        "runtime",
        "playback",
        "close_sequence",
        "cleanup_sequence",
        "lifecycle_generation",
        "manifest",
        "manifest_id",
        "expected",
        "completed",
        "records",
    ];
    if map.len() != expected_fields.len()
        || map.keys().any(|k| !expected_fields.contains(&k.as_str()))
        || map.get("magic").and_then(|v| v.as_str()) != Some("USBDAC_CLEANUP")
        || map.get("version").and_then(|v| v.as_u64()) != Some(1)
        || map.get("manifest").and_then(|v| v.as_str()) != Some("usbdac-core-retirement-v1")
        || map.get("runtime").and_then(|v| v.as_i64()) != Some(runtime)
        || map.get("playback").and_then(|v| v.as_i64()) != Some(playback)
        || map.get("close_sequence").and_then(|v| v.as_i64()) != Some(close)
        || map.get("cleanup_sequence").and_then(|v| v.as_i64()) != Some(cleanup)
        || map
            .get("lifecycle_generation")
            .and_then(|v| v.as_u64())
            .unwrap_or(0)
            == 0
    {
        return Err(bad());
    }
    let expected = map
        .get("expected")
        .and_then(|v| v.as_array())
        .ok_or_else(bad)?;
    let completed = map
        .get("completed")
        .and_then(|v| v.as_array())
        .ok_or_else(bad)?;
    let records = map
        .get("records")
        .and_then(|v| v.as_array())
        .ok_or_else(bad)?;
    if expected.len() != records.len() || expected.len() > 64 || completed.len() > 64 {
        return Err(bad());
    }
    fn valid_kind(kind: &str) -> bool {
        matches!(
            kind,
            "PLAYER_RELEASE"
                | "COMMAND_CALLBACKS"
                | "STOCK_SOURCE"
                | "RENDERER_SINK"
                | "AUDIO_OUTPUT"
                | "PLAYBACK_LOOP"
                | "EXTENSION_BINDING"
                | "CLEANUP_CALLS"
                | "AUDIO_PROVIDER"
                | "AUDIO_PROVIDER_CONSTRUCTION"
                | "AUDIO_PROVIDER_INSTALL"
                | "AUDIO_TRACK"
                | "AUDIO_SINK"
                | "AUDIO_RENDERER"
                | "STOCK_LOADER"
                | "STOCK_PERIOD"
                | "STOCK_DATA_SOURCE"
                | "RECORDING_PAYLOAD"
                | "ROUTING_HOST_ROOT"
                | "ROUTING_PREFLIGHT_LOADER"
                | "NATIVE_PERIOD_LOADER"
                | "NATIVE_DECODER_WORKER"
                | "WAVPACK_CONTEXT"
                | "DST_CONTEXT"
                | "FFMPEG_DEMUX_CONTEXT"
                | "FFMPEG_DECODER_CONTEXT"
                | "NATIVE_DEMUX_CONTEXT"
                | "MUSEPACK_CONTEXT"
                | "USAC_DECODER_CONTEXT"
                | "ARCHIVE_DSD_SOURCE"
                | "DSD_PCM_CONVERTER"
                | "DSD_OUTPUT_WORKER"
                | "DSD_SELECTED_OUTPUT"
        )
    }
    let generation = map
        .get("lifecycle_generation")
        .and_then(|v| v.as_u64())
        .ok_or_else(bad)?;
    let mut identities = HashMap::new();
    let mut kinds = HashSet::new();
    let mut canonical_ids = Vec::new();
    let mut canonical_summaries = Vec::new();
    for item in expected {
        let m = item.as_object().ok_or_else(bad)?;
        if m.len() != 3 {
            return Err(bad());
        }
        let id = m
            .get("id")
            .and_then(|v| v.as_u64())
            .filter(|v| *v > 0)
            .ok_or_else(bad)?;
        let generation = m
            .get("generation")
            .and_then(|v| v.as_u64())
            .ok_or_else(bad)?;
        let kind = m
            .get("kind")
            .and_then(|v| v.as_str())
            .filter(|v| valid_kind(v))
            .ok_or_else(bad)?;
        if identities.insert(id, (generation, kind)).is_some() {
            return Err(bad());
        }
        kinds.insert(kind.to_owned());
        canonical_ids.push((id, generation, kind.to_owned()));
    }
    let mut seen = HashSet::new();
    for item in records {
        let m = item.as_object().ok_or_else(bad)?;
        if m.len() != 7 {
            return Err(bad());
        }
        let id = m.get("id").and_then(|v| v.as_u64()).ok_or_else(bad)?;
        let generation = m
            .get("generation")
            .and_then(|v| v.as_u64())
            .ok_or_else(bad)?;
        let kind = m.get("kind").and_then(|v| v.as_str()).ok_or_else(bad)?;
        if identities.get(&id) != Some(&(generation, kind))
            || !seen.insert(id)
            || !matches!(
                m.get("state").and_then(|v| v.as_str()),
                Some("QUIESCENT" | "NOT_APPLICABLE")
            )
            || m.get("failure").and_then(|v| v.as_bool()).is_none()
            || m.get("loop_pending").and_then(|v| v.as_bool()) != Some(false)
        {
            return Err(bad());
        }
        if let Some(reason) = m.get("reason") {
            if !reason.is_null() && reason.as_str().map_or(true, |s| s.len() > 1024) {
                return Err(bad());
            }
        } else {
            return Err(bad());
        }
    }
    let mut summary_kinds = HashSet::new();
    for item in completed {
        let m = item.as_object().ok_or_else(bad)?;
        if m.len() != 5 {
            return Err(bad());
        }
        let kind = m
            .get("kind")
            .and_then(|v| v.as_str())
            .filter(|v| valid_kind(v))
            .ok_or_else(bad)?;
        let q = m
            .get("quiescent")
            .and_then(|v| v.as_u64())
            .ok_or_else(bad)?;
        let na = m
            .get("not_applicable")
            .and_then(|v| v.as_u64())
            .ok_or_else(bad)?;
        let failed = m.get("failed").and_then(|v| v.as_u64()).ok_or_else(bad)?;
        let count = q.checked_add(na).ok_or_else(bad)?;
        let digest = m.get("digest").and_then(|v| v.as_str()).ok_or_else(bad)?;
        if count == 0
            || failed > count
            || digest.len() != 64
            || !digest
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            || !summary_kinds.insert(kind)
        {
            return Err(bad());
        }
        kinds.insert(kind.to_owned());
        canonical_summaries.push((kind.to_owned(), q, na, failed, digest.to_owned()));
    }
    canonical_ids.sort_by_key(|entry| entry.0);
    canonical_summaries.sort_by(|a, b| a.0.cmp(&b.0));
    let mut canonical = format!("USBDAC_MANIFEST_V1\n{generation}\n");
    for (id, gen, kind) in canonical_ids {
        canonical.push_str(&format!("I:{id}:{gen}:{kind}\n"));
    }
    for (kind, q, na, failed, digest) in canonical_summaries {
        canonical.push_str(&format!("S:{kind}:{q}:{na}:{failed}:{digest}\n"));
    }
    let digest = Sha256::digest(canonical.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    if map.get("manifest_id").and_then(|v| v.as_str()) != Some(digest.as_str()) {
        return Err(bad());
    }
    for required in [
        "PLAYER_RELEASE",
        "COMMAND_CALLBACKS",
        "STOCK_SOURCE",
        "RENDERER_SINK",
        "AUDIO_OUTPUT",
        "PLAYBACK_LOOP",
        "EXTENSION_BINDING",
    ] {
        if !kinds.contains(required) {
            return Err(bad());
        }
    }
    Ok(())
}
