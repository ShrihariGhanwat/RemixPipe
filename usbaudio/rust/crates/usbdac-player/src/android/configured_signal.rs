use crate::*;
use serde::de::{Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Number, Value};
use std::fmt;

struct Unique(Value);
impl<'de> Deserialize<'de> for Unique {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Unique;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("unique bounded JSON")
            }
            fn visit_bool<E: serde::de::Error>(self, v: bool) -> std::result::Result<Unique, E> {
                Ok(Unique(Value::Bool(v)))
            }
            fn visit_i64<E: serde::de::Error>(self, v: i64) -> std::result::Result<Unique, E> {
                Ok(Unique(Value::Number(v.into())))
            }
            fn visit_u64<E: serde::de::Error>(self, v: u64) -> std::result::Result<Unique, E> {
                Ok(Unique(Value::Number(v.into())))
            }
            fn visit_f64<E: serde::de::Error>(self, v: f64) -> std::result::Result<Unique, E> {
                Number::from_f64(v)
                    .map(|n| Unique(Value::Number(n)))
                    .ok_or_else(|| E::custom("nonfinite"))
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> std::result::Result<Unique, E> {
                Ok(Unique(Value::String(v.to_owned())))
            }
            fn visit_string<E: serde::de::Error>(
                self,
                v: String,
            ) -> std::result::Result<Unique, E> {
                Ok(Unique(Value::String(v)))
            }
            fn visit_none<E: serde::de::Error>(self) -> std::result::Result<Unique, E> {
                Ok(Unique(Value::Null))
            }
            fn visit_unit<E: serde::de::Error>(self) -> std::result::Result<Unique, E> {
                Ok(Unique(Value::Null))
            }
            fn visit_some<D2: Deserializer<'de>>(
                self,
                d: D2,
            ) -> std::result::Result<Unique, D2::Error> {
                Unique::deserialize(d)
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut a: A,
            ) -> std::result::Result<Unique, A::Error> {
                let mut v = Vec::new();
                while let Some(x) = a.next_element::<Unique>()? {
                    v.push(x.0);
                }
                Ok(Unique(Value::Array(v)))
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut a: A,
            ) -> std::result::Result<Unique, A::Error> {
                let mut m = Map::new();
                while let Some((k, v)) = a.next_entry::<String, Unique>()? {
                    if m.insert(k, v.0).is_some() {
                        return Err(serde::de::Error::custom("duplicate key"));
                    }
                }
                Ok(Unique(Value::Object(m)))
            }
        }
        d.deserialize_any(V)
    }
}
fn bad() -> PlaybackError {
    PlaybackError::BridgeFailed
}
fn object<'a>(v: &'a Value, keys: &[&str]) -> Result<&'a Map<String, Value>> {
    let m = v.as_object().ok_or_else(bad)?;
    if m.len() != keys.len() || keys.iter().any(|k| !m.contains_key(*k)) {
        return Err(bad());
    }
    Ok(m)
}
fn u(v: &Value, min: u64, max: u64) -> Result<u64> {
    v.as_u64()
        .filter(|n| *n >= min && *n <= max)
        .ok_or_else(bad)
}
fn n(m: &Map<String, Value>, k: &str, min: u64, max: u64) -> Result<u64> {
    u(m.get(k).ok_or_else(bad)?, min, max)
}
fn optional<T>(v: &Value, f: impl FnOnce(&Value) -> Result<T>) -> Result<Option<T>> {
    if v.is_null() {
        Ok(None)
    } else {
        f(v).map(Some)
    }
}
fn text(v: &Value, max: usize) -> Result<String> {
    let s = v.as_str().ok_or_else(bad)?;
    if s.is_empty() || s.len() > max || s.chars().any(char::is_control) {
        return Err(bad());
    }
    Ok(s.to_owned())
}
fn boolean(v: &Value) -> Result<bool> {
    v.as_bool().ok_or_else(bad)
}
fn number(v: &Value, min: f64, max: f64) -> Result<f64> {
    let x = v
        .as_f64()
        .filter(|x| x.is_finite() && *x >= min && *x <= max)
        .ok_or_else(bad)?;
    if v.to_string().len() > 32 {
        return Err(bad());
    }
    Ok(x)
}
macro_rules! en { ($v:expr,$t:ident,{$($s:literal=>$x:ident),+ $(,)?}) => { match $v.as_str() { $(Some($s)=>Ok($t::$x),)+ _=>Err(bad()) } }; }
const ROLES: &[&str] = &[
    "FRONT_LEFT",
    "FRONT_RIGHT",
    "FRONT_CENTER",
    "LOW_FREQUENCY",
    "BACK_LEFT",
    "BACK_RIGHT",
    "FRONT_LEFT_OF_CENTER",
    "FRONT_RIGHT_OF_CENTER",
    "BACK_CENTER",
    "SIDE_LEFT",
    "SIDE_RIGHT",
    "TOP_CENTER",
    "TOP_FRONT_LEFT",
    "TOP_FRONT_CENTER",
    "TOP_FRONT_RIGHT",
    "TOP_BACK_LEFT",
    "TOP_BACK_CENTER",
    "TOP_BACK_RIGHT",
    "TOP_FRONT_LEFT_OF_CENTER",
    "TOP_FRONT_RIGHT_OF_CENTER",
    "LEFT_LOW_FREQUENCY",
    "RIGHT_LOW_FREQUENCY",
    "TOP_SIDE_LEFT",
    "TOP_SIDE_RIGHT",
    "BOTTOM_CENTER",
    "BACK_LEFT_OF_CENTER",
    "BACK_RIGHT_OF_CENTER",
    "SURROUND_DIRECT_LEFT",
    "SURROUND_DIRECT_RIGHT",
    "WIDE_LEFT",
    "WIDE_RIGHT",
    "LOW_FREQUENCY_2",
];
const LIMITATIONS: &[&str] = &[
    "source_precision_unknown",
    "source_precision_not_preserved",
    "layout_unknown",
    "output_tuple_unavailable",
    "route_not_observed",
    "physical_acceptance_unknown",
    "accepted_tail_presentation_unknown",
    "presentation_counter_estimate",
    "source_to_wire_not_invertible",
    "gain_limited",
    "hardware_readback_unknown",
    "restoration_deferred",
    "retirement_unresolved",
    "summary_omitted",
    "receiver_rendering_unknown",
    "report_fact_unavailable",
    "report_detail_omitted",
];
fn layout(v: &Value, channels: u8) -> Result<Vec<String>> {
    let a = v.as_array().ok_or_else(bad)?;
    if a.len() != channels as usize || a.len() > 32 {
        return Err(bad());
    }
    let mut r = Vec::new();
    for x in a {
        let s = x.as_str().ok_or_else(bad)?;
        if !ROLES.contains(&s) || r.iter().any(|e| e == s) {
            return Err(bad());
        }
        r.push(s.to_owned());
    }
    Ok(r)
}
fn range(v: &Value, allowed: &[ConfiguredFrameDomain]) -> Result<ConfiguredSignalRange> {
    let m = object(v, &["domain", "epoch", "start", "endExclusive"])?;
    let domain = en!(&m["domain"],ConfiguredFrameDomain,{"SOURCE"=>Source,"PLAYABLE"=>Playable,"TRANSFORM"=>Transform,"WIRE"=>Wire,"ANDROID"=>Android})?;
    if !allowed.contains(&domain) {
        return Err(bad());
    }
    let epoch = n(m, "epoch", 0, i64::MAX as u64)?;
    let start = n(m, "start", 0, i64::MAX as u64)?;
    let end_exclusive = n(m, "endExclusive", start, i64::MAX as u64)?;
    Ok(ConfiguredSignalRange {
        domain,
        epoch,
        start,
        end_exclusive,
    })
}
fn pcm(v: &Value) -> Result<ConfiguredRequestedPcm> {
    en!(v,ConfiguredRequestedPcm,{"ANDROID_SYSTEM"=>AndroidSystem,"SELECTED_DIGITAL"=>SelectedDigital,"USB_PREFERRED"=>UsbPreferred,"USB_REQUIRED"=>UsbRequired})
}
fn security(v: &Value) -> Result<ConfiguredSecurity> {
    en!(v,ConfiguredSecurity,{"PLATFORM_DEFAULT"=>PlatformDefault,"PREFER_L3"=>PreferL3})
}
fn depth(v: &Value, n: usize) -> bool {
    if n > 6 {
        return false;
    }
    match v {
        Value::Array(a) => a.iter().all(|x| depth(x, n + 1)),
        Value::Object(m) => m.values().all(|x| depth(x, n + 1)),
        _ => true,
    }
}

pub(crate) fn decode(bytes: &[u8]) -> Result<ConfiguredSignalSnapshot> {
    if bytes.len() < 14 || bytes[0] != super::wire::CONFIGURED_SIGNAL_SNAPSHOT {
        return Err(bad());
    }
    let seq = u64::from_be_bytes(bytes[1..9].try_into().map_err(|_| bad())?);
    if seq == 0 || seq > i64::MAX as u64 {
        return Err(bad());
    }
    let len = u32::from_be_bytes(bytes[9..13].try_into().map_err(|_| bad())?) as usize;
    if len == 0 || len > 8192 || bytes.len() != 13 + len {
        return Err(bad());
    }
    let mut d = serde_json::Deserializer::from_slice(&bytes[13..]);
    let value = Unique::deserialize(&mut d).map_err(|_| bad())?.0;
    d.end().map_err(|_| bad())?;
    if !depth(&value, 0) {
        return Err(bad());
    }
    let root = value.as_object().ok_or_else(bad)?;
    if n(root, "schemaVersion", 1, 1)? != 1 {
        return Err(bad());
    }
    let active = boolean(root.get("active").ok_or_else(bad)?)?;
    if !active {
        let m = object(&value, &["schemaVersion", "active", "revision", "terminal"])?;
        if boolean(&m["terminal"])? {
            return Err(bad());
        }
        return Ok(ConfiguredSignalSnapshot {
            revision: n(m, "revision", 1, i64::MAX as u64)?,
            active: false,
            terminal: false,
            binding: None,
            routing: None,
            decoded: None,
            target: None,
            progress: None,
            volume: None,
            codec: None,
            limitations: None,
        });
    }
    let m = object(
        &value,
        &[
            "schemaVersion",
            "active",
            "revision",
            "terminal",
            "binding",
            "routing",
            "decoded",
            "target",
            "progress",
            "volume",
            "codec",
            "limitations",
        ],
    )?;
    let b = object(
        &m["binding"],
        &[
            "visit",
            "selectionRevision",
            "configurationRevision",
            "ledgerEpoch",
            "outputEpoch",
            "volumeGeneration",
        ],
    )?;
    let binding = ConfiguredSignalBinding {
        visit: n(b, "visit", 1, i64::MAX as u64)?,
        selection_revision: n(b, "selectionRevision", 1, i64::MAX as u64)?,
        configuration_revision: optional(&b["configurationRevision"], |v| {
            u(v, 1, i64::MAX as u64)
        })?,
        ledger_epoch: optional(&b["ledgerEpoch"], |v| u(v, 0, i64::MAX as u64))?,
        output_epoch: optional(&b["outputEpoch"], |v| u(v, 0, i64::MAX as u64))?,
        volume_generation: optional(&b["volumeGeneration"], |v| u(v, 1, i64::MAX as u64))?,
    };
    let r = object(
        &m["routing"],
        &[
            "requestedPcm",
            "requestedDrm",
            "requestedSecurity",
            "effectivePcm",
            "effectiveDrmTarget",
            "effectiveSecurity",
            "sessionTrust",
            "actualOutput",
            "phase",
        ],
    )?;
    let routing = ConfiguredSignalRouting {
        requested_pcm: pcm(&r["requestedPcm"])?,
        requested_drm: en!(&r["requestedDrm"],ConfiguredRequestedDrm,{"FOLLOW_PCM"=>FollowPcm,"ANDROID"=>Android,"USB_PLATFORM_SECURITY"=>UsbPlatformSecurity,"USB_PREFER_L3"=>UsbPreferL3})?,
        requested_security: security(&r["requestedSecurity"])?,
        effective_pcm: optional(&r["effectivePcm"], pcm)?,
        effective_drm_target: optional(
            &r["effectiveDrmTarget"],
            |v| en!(v,ConfiguredDrmTarget,{"ANDROID"=>Android,"SELECTED_DIGITAL"=>SelectedDigital,"USB_PREFERRED"=>UsbPreferred,"USB_REQUIRED"=>UsbRequired}),
        )?,
        effective_security: optional(&r["effectiveSecurity"], security)?,
        session_trust: optional(
            &r["sessionTrust"],
            |v| en!(v,ConfiguredSessionTrust,{"UNKNOWN"=>Unknown,"READABLE_PCM"=>ReadablePcm,"SECURE_DECODER_REQUIRED"=>SecureDecoderRequired}),
        )?,
        actual_output: optional(
            &r["actualOutput"],
            |v| en!(v,ConfiguredActualOutput,{"DIRECT_USB"=>DirectUsb,"ANDROID_SYSTEM"=>AndroidSystem,"SELECTED_DIGITAL"=>SelectedDigital}),
        )?,
        phase: en!(&r["phase"],ConfiguredSignalPhase,{"PENDING"=>Pending,"ACTIVE"=>Active,"DRAINING"=>Draining,"RETIRING"=>Retiring,"WAITING"=>Waiting,"ENDED"=>Ended,"FAILED"=>Failed,"UNRESOLVED"=>Unresolved})?,
    };
    let decoded = optional(&m["decoded"], |v| {
        let x = object(
            v,
            &[
                "kind",
                "containerBits",
                "validBits",
                "sourceValidBits",
                "rateHz",
                "channels",
                "layout",
                "layoutEvidence",
            ],
        )?;
        let kind = en!(&x["kind"],ConfiguredPcmKind,{"SIGNED_INTEGER"=>SignedInteger,"IEEE_FLOAT"=>IeeeFloat})?;
        let bits = n(x, "containerBits", 8, 64)? as u8;
        if ![8, 16, 24, 32, 64].contains(&bits) {
            return Err(bad());
        }
        let valid = optional(&x["validBits"], |v| u(v, 1, bits as u64).map(|x| x as u8))?;
        if kind == ConfiguredPcmKind::IeeeFloat && valid.is_some() {
            return Err(bad());
        }
        let channels = n(x, "channels", 1, 32)? as u8;
        let layout = optional(&x["layout"], |v| layout(v, channels))?;
        let evidence = optional(
            &x["layoutEvidence"],
            |v| en!(v,ConfiguredLayoutEvidence,{"SOURCE_HEADER"=>SourceHeader,"DECODER_LAYOUT"=>DecoderLayout,"TRUSTED_CALLER"=>TrustedCaller,"UNKNOWN"=>Unknown}),
        )?;
        if layout.is_some()
            && (evidence.is_none() || evidence == Some(ConfiguredLayoutEvidence::Unknown))
        {
            return Err(bad());
        }
        Ok(ConfiguredSignalDecoded {
            kind,
            container_bits: bits,
            valid_bits: valid,
            source_valid_bits: optional(&x["sourceValidBits"], |v| u(v, 1, 64).map(|n| n as u8))?,
            rate_hz: n(x, "rateHz", 1, 768000)? as u32,
            channels,
            layout,
            layout_evidence: evidence,
        })
    })?;
    let target = optional(&m["target"], |v| {
        let x = object(
            v,
            &[
                "encoding",
                "rateHz",
                "counterRateHz",
                "channels",
                "slotBytes",
                "validBits",
                "layout",
                "observedRoute",
                "routeEvidence",
            ],
        )?;
        let encoding = en!(&x["encoding"],ConfiguredTargetEncoding,{"PCM_SIGNED"=>PcmSigned,"PCM_UNSIGNED8"=>PcmUnsigned8,"PCM_FLOAT32"=>PcmFloat32,"DOP"=>Dop,"NATIVE_DSD"=>NativeDsd,"PLATFORM_ENCODED"=>PlatformEncoded})?;
        let channels = n(x, "channels", 1, 32)? as u8;
        let valid = optional(&x["validBits"], |v| u(v, 1, 64).map(|n| n as u8))?;
        let slot = optional(&x["slotBytes"], |v| u(v, 1, 8).map(|n| n as u8))?;
        let rate = optional(&x["rateHz"], |v| u(v, 1, 12288000).map(|n| n as u32))?;
        let counter = optional(&x["counterRateHz"], |v| u(v, 1, 12288000).map(|n| n as u32))?;
        if encoding == ConfiguredTargetEncoding::PcmFloat32
            && (valid.is_some() || slot.is_some_and(|n| n != 4))
        {
            return Err(bad());
        }
        if matches!(
            encoding,
            ConfiguredTargetEncoding::PcmSigned
                | ConfiguredTargetEncoding::PcmUnsigned8
                | ConfiguredTargetEncoding::PcmFloat32
        ) && valid
            .zip(slot)
            .is_some_and(|(bits, bytes)| bits > bytes * 8)
        {
            return Err(bad());
        }
        if matches!(
            encoding,
            ConfiguredTargetEncoding::PcmSigned
                | ConfiguredTargetEncoding::PcmUnsigned8
                | ConfiguredTargetEncoding::PcmFloat32
        ) && rate.zip(counter).is_some_and(|(a, b)| a != b)
        {
            return Err(bad());
        }
        Ok(ConfiguredSignalTarget {
            encoding,
            rate_hz: rate,
            counter_rate_hz: counter,
            channels,
            slot_bytes: slot,
            valid_bits: valid,
            layout: optional(&x["layout"], |v| layout(v, channels))?,
            observed_route: optional(&x["observedRoute"], |v| text(v, 64))?,
            route_evidence: optional(
                &x["routeEvidence"],
                |v| en!(v,ConfiguredRouteEvidence,{"DIRECT_ATTACHMENT"=>DirectAttachment,"OBSERVED_AUDIO_TRACK"=>ObservedAudioTrack,"REQUEST_ONLY"=>RequestOnly,"UNKNOWN"=>Unknown}),
            )?,
        })
    })?;
    let progress = optional(&m["progress"], |v| {
        let x = object(
            v,
            &[
                "source",
                "playable",
                "generated",
                "accepted",
                "presented",
                "pendingFrames",
                "certainty",
                "summaries",
            ],
        )?;
        let src = |v: &Value| range(v, &[ConfiguredFrameDomain::Source]);
        let play = |v: &Value| range(v, &[ConfiguredFrameDomain::Playable]);
        let gen = |v: &Value| range(v, &[ConfiguredFrameDomain::Transform]);
        let phys = |v: &Value| {
            range(
                v,
                &[ConfiguredFrameDomain::Wire, ConfiguredFrameDomain::Android],
            )
        };
        let a = x["summaries"].as_array().ok_or_else(bad)?;
        if a.len() > 2 {
            return Err(bad());
        }
        let mut summaries = Vec::new();
        for item in a {
            let q = object(
                item,
                &[
                    "source",
                    "playable",
                    "generated",
                    "accepted",
                    "sharedDependencies",
                    "terminal",
                ],
            )?;
            summaries.push(ConfiguredDependencySummary {
                source: optional(&q["source"], src)?,
                playable: optional(&q["playable"], play)?,
                generated: optional(&q["generated"], gen)?,
                accepted: optional(&q["accepted"], phys)?,
                shared_dependencies: boolean(&q["sharedDependencies"])?,
                terminal: boolean(&q["terminal"])?,
            });
        }
        let accepted = optional(&x["accepted"], phys)?;
        let presented = optional(&x["presented"], phys)?;
        if (accepted.is_some() || presented.is_some()) && binding.output_epoch.is_none() {
            return Err(bad());
        }
        if let Some(epoch) = binding.output_epoch {
            if accepted.as_ref().is_some_and(|v| v.epoch != epoch)
                || presented.as_ref().is_some_and(|v| v.epoch != epoch)
            {
                return Err(bad());
            }
        }
        if let (Some(a), Some(p)) = (&accepted, &presented) {
            if a.domain != p.domain
                || a.epoch != p.epoch
                || p.start < a.start
                || p.end_exclusive > a.end_exclusive
            {
                return Err(bad());
            }
        }
        Ok(ConfiguredSignalProgress {
            source: optional(&x["source"], src)?,
            playable: optional(&x["playable"], play)?,
            generated: optional(&x["generated"], gen)?,
            accepted,
            presented,
            pending_frames: optional(&x["pendingFrames"], |v| u(v, 0, i64::MAX as u64))?,
            certainty: en!(&x["certainty"],ConfiguredProgressCertainty,{"EXACT_ACCEPTANCE"=>ExactAcceptance,"ACCEPTANCE_UNKNOWN"=>AcceptanceUnknown,"PRESENTATION_ESTIMATE"=>PresentationEstimate,"PRESENTATION_UNKNOWN"=>PresentationUnknown,"UNAVAILABLE"=>Unavailable})?,
            summaries,
        })
    })?;
    let volume = optional(&m["volume"], |v| {
        let x = object(
            v,
            &[
                "playerGain",
                "deviceLevel",
                "muted",
                "duck",
                "desiredDb",
                "observedDb",
                "continuity",
                "restoration",
            ],
        )?;
        Ok(ConfiguredSignalVolume {
            player_gain: optional(&x["playerGain"], |v| number(v, 0., 1.))?,
            device_level: optional(&x["deviceLevel"], |v| number(v, 0., 1.))?,
            muted: optional(&x["muted"], boolean)?,
            duck: optional(&x["duck"], |v| number(v, 0., 1.))?,
            desired_db: optional(&x["desiredDb"], |v| number(v, -256., 64.))?,
            observed_db: optional(&x["observedDb"], |v| number(v, -256., 64.))?,
            continuity: optional(
                &x["continuity"],
                |v| en!(v,ConfiguredVolumeContinuity,{"RETAINED_HARDWARE"=>RetainedHardware,"LIMITED_HARDWARE_GAIN"=>LimitedHardwareGain,"BEST_EFFORT_OTHER_ROUTE"=>BestEffortOtherRoute}),
            )?,
            restoration: optional(
                &x["restoration"],
                |v| en!(v,ConfiguredRestoration,{"NOT_REQUESTED"=>NotRequested,"KEPT"=>Kept,"OWNED_SESSION"=>OwnedSession,"DEFERRED"=>Deferred,"COMPLETE"=>Complete,"UNAVAILABLE"=>Unavailable,"UNRESOLVED"=>Unresolved}),
            )?,
        })
    })?;
    let codec = optional(&m["codec"], |v| {
        let x = object(
            v,
            &[
                "inputMime",
                "decoder",
                "engineVersion",
                "settings",
                "processing",
                "payload",
                "jocMetadataPresent",
                "receiverAtmos",
            ],
        )?;
        if !x["receiverAtmos"].is_null() {
            return Err(bad());
        }
        let mime = optional(&x["inputMime"], |v| text(v, 96))?;
        if mime.as_ref().is_some_and(|s| {
            !s.starts_with("audio/")
                || !s
                    .bytes()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"/._+-".contains(&c))
        }) {
            return Err(bad());
        }
        Ok(ConfiguredSignalCodec {
            input_mime: mime,
            decoder: optional(&x["decoder"], |v| text(v, 128))?,
            engine_version: optional(&x["engineVersion"], |v| text(v, 96))?,
            settings: optional(&x["settings"], |v| text(v, 128))?,
            processing: optional(
                &x["processing"],
                |v| en!(v,ConfiguredProcessing,{"NONE"=>None,"BIT_EXACT_REPACK"=>BitExactRepack,"LOSSLESS_CONVERSION"=>LosslessConversion,"LOSSY_CONVERSION"=>LossyConversion,"UNKNOWN"=>Unknown}),
            )?,
            payload: optional(
                &x["payload"],
                |v| en!(v,ConfiguredPayload,{"DECODED_CHANNEL_PCM"=>DecodedChannelPcm,"PLATFORM_ENCODED_ORIGINAL"=>PlatformEncodedOriginal,"CUSTOM_IEC"=>CustomIec}),
            )?,
            joc_metadata_present: optional(&x["jocMetadataPresent"], boolean)?,
            receiver_atmos: None,
        })
    })?;
    let x = object(
        &m["limitations"],
        &[
            "codes",
            "omittedSummaryCount",
            "acceptedPresentationUnknown",
            "sourceRangeMapping",
        ],
    )?;
    let a = x["codes"].as_array().ok_or_else(bad)?;
    if a.len() > 17 {
        return Err(bad());
    }
    let mut codes = Vec::new();
    for item in a {
        let s = item.as_str().ok_or_else(bad)?;
        if !LIMITATIONS.contains(&s) || codes.last().is_some_and(|p: &String| p.as_str() >= s) {
            return Err(bad());
        }
        codes.push(s.to_owned());
    }
    let limitations = ConfiguredSignalLimitations {
        codes,
        omitted_summary_count: n(x, "omittedSummaryCount", 0, i64::MAX as u64)?,
        accepted_presentation_unknown: optional(&x["acceptedPresentationUnknown"], boolean)?,
        source_range_mapping: optional(
            &x["sourceRangeMapping"],
            |v| en!(v,ConfiguredSourceRangeMapping,{"FRAME_PRESERVING"=>FramePreserving,"COOBSERVED_SHARED_DEPENDENCIES"=>CoobservedSharedDependencies,"UNAVAILABLE"=>Unavailable}),
        )?,
    };
    if let Some(d) = &decoded {
        let lost = d.source_valid_bits.is_some_and(|source| {
            let decoded_loss = match d.kind {
                ConfiguredPcmKind::IeeeFloat => source > 24,
                ConfiguredPcmKind::SignedInteger => {
                    source > d.valid_bits.unwrap_or(d.container_bits)
                }
            };
            let target_loss = target.as_ref().is_some_and(|t| match t.encoding {
                ConfiguredTargetEncoding::PcmFloat32 => source > 24,
                ConfiguredTargetEncoding::PcmSigned => {
                    t.valid_bits.is_some_and(|bits| source > bits)
                }
                ConfiguredTargetEncoding::PcmUnsigned8 => source > 8,
                _ => false,
            });
            decoded_loss || target_loss
        });
        if lost
            && (!limitations
                .codes
                .iter()
                .any(|v| v == "source_precision_not_preserved")
                || codec.as_ref().and_then(|c| c.processing)
                    != Some(ConfiguredProcessing::LossyConversion))
        {
            return Err(bad());
        }
    }
    Ok(ConfiguredSignalSnapshot {
        revision: n(m, "revision", 1, i64::MAX as u64)?,
        active: true,
        terminal: boolean(&m["terminal"])?,
        binding: Some(binding),
        routing: Some(routing),
        decoded,
        target,
        progress,
        volume,
        codec,
        limitations: Some(limitations),
    })
}
