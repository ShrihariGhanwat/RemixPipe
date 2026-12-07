use super::wire;
use usbdac_player::{PlaybackError, PlaybackSnapshot, PlaybackState, Result};

pub(crate) fn decode_platform_drm(
    bytes: &[u8],
) -> Result<Option<usbdac_player::PlatformDrmSnapshot>> {
    use usbdac_player::{
        PlatformDrmFallbackReason as F, PlatformDrmOutputRoute as O, PlatformDrmTrust as T,
    };
    let bad = || PlaybackError::BridgeFailed;
    if bytes.len() < 14 || bytes[0] != wire::PLATFORM_DRM_REPORT {
        return Err(bad());
    }
    let n = u32::from_be_bytes(bytes[9..13].try_into().map_err(|_| bad())?) as usize;
    if n == 0 || n > 2048 || n != bytes.len() - 13 {
        return Err(bad());
    }
    let value: serde_json::Value = serde_json::from_slice(&bytes[13..]).map_err(|_| bad())?;
    let map = value.as_object().ok_or_else(bad)?;
    if !map
        .get("active")
        .and_then(|v| v.as_bool())
        .ok_or_else(bad)?
    {
        return if map.len() == 1 { Ok(None) } else { Err(bad()) };
    }
    if map.len() != 16 {
        return Err(bad());
    }
    let occurrence_id = map
        .get("occurrence")
        .and_then(|v| v.as_u64())
        .filter(|v| *v > 0 && *v <= i64::MAX as u64)
        .ok_or_else(bad)?;
    let selection_revision = map
        .get("revision")
        .and_then(|v| v.as_u64())
        .filter(|v| *v > 0 && *v <= i64::MAX as u64)
        .ok_or_else(bad)?;
    let scheme = map.get("scheme").and_then(|v| v.as_str()).ok_or_else(bad)?;
    if !matches!(scheme, "widevine" | "other") {
        return Err(bad());
    }
    let mime = match map.get("mime").ok_or_else(bad)? {
        serde_json::Value::Null => None,
        serde_json::Value::String(v)
            if !v.is_empty()
                && v.len() <= 96
                && v.bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"/.+_-".contains(&c)) =>
        {
            Some(v.clone())
        }
        _ => return Err(bad()),
    };
    let trust = match map.get("trust").and_then(|v| v.as_str()) {
        Some("UNKNOWN") => T::Unknown,
        Some("CLEAR_PCM") => T::ClearPcm,
        Some("SECURE_DECODER_REQUIRED") => T::SecureDecoderRequired,
        _ => return Err(bad()),
    };
    let output = match map.get("output").and_then(|v| v.as_str()) {
        Some("PENDING") => O::Pending,
        Some("DIRECT_USB") => O::DirectUsb,
        Some("ANDROID") => O::Android,
        Some("HANDING_BACK") => O::HandingBack,
        _ => return Err(bad()),
    };
    let fallback_reason = match map.get("fallback_reason").ok_or_else(bad)? {
        serde_json::Value::Null => None,
        serde_json::Value::String(v) => Some(match v.as_str() {
            "secure_decoder_required" => F::SecureDecoderRequired,
            "session_unavailable" => F::SessionUnavailable,
            "direct_format_unsupported" => F::DirectFormatUnsupported,
            "direct_open_failed" => F::DirectOpenFailed,
            "direct_write_failed" => F::DirectWriteFailed,
            "usb_detached" => F::UsbDetached,
            "route_unavailable" => F::RouteUnavailable,
            "other" => F::Other,
            _ => return Err(bad()),
        }),
        _ => return Err(bad()),
    };
    let accepted_direct_frames = map
        .get("accepted_direct_frames")
        .and_then(|v| v.as_u64())
        .filter(|v| *v <= i64::MAX as u64)
        .ok_or_else(bad)?;
    let nullable_text = |key: &str, limit: usize, allowed: &[u8]| -> Result<Option<String>> {
        match map.get(key).ok_or_else(bad)? {
            serde_json::Value::Null => Ok(None),
            serde_json::Value::String(v)
                if !v.is_empty()
                    && v.len() <= limit
                    && v.bytes()
                        .all(|c| c.is_ascii_alphanumeric() || allowed.contains(&c)) =>
            {
                Ok(Some(v.clone()))
            }
            _ => Err(bad()),
        }
    };
    let nullable_number = |key: &str, max: u64| -> Result<Option<u64>> {
        match map.get(key).ok_or_else(bad)? {
            serde_json::Value::Null => Ok(None),
            v => v
                .as_u64()
                .filter(|n| *n > 0 && *n <= max)
                .map(Some)
                .ok_or_else(bad),
        }
    };
    let decoder_name = nullable_text("decoder", 128, b"._-")?;
    let pcm_encoding = nullable_number("pcm_encoding", i32::MAX as u64)?.map(|v| v as u32);
    let pcm_rate = nullable_number("pcm_rate", 768_000)?.map(|v| v as u32);
    let pcm_channels = nullable_number("pcm_channels", 32)?.map(|v| v as u8);
    let hand_back = nullable_text("hand_back", 32, b"_")?;
    let android_route = nullable_text("android_route", 32, b"_")?;
    let volume_continuity = nullable_text("volume_continuity", 32, b"_")?;
    if hand_back
        .as_deref()
        .is_some_and(|v| !matches!(v, "pending" | "released" | "detached" | "failed" | "other"))
        || android_route
            .as_deref()
            .is_some_and(|v| !matches!(v, "same_usb" | "other" | "unknown"))
        || volume_continuity.as_deref().is_some_and(|v| {
            !matches!(
                v,
                "retained_hardware"
                    | "limited_hardware_gain"
                    | "best_effort_other_route"
                    | "unknown"
                    | "other"
            )
        })
    {
        return Err(bad());
    }
    Ok(Some(usbdac_player::PlatformDrmSnapshot {
        occurrence_id,
        selection_revision,
        scheme: scheme.into(),
        mime_type: mime,
        trust,
        output,
        accepted_direct_frames,
        fallback_reason,
        decoder_name,
        pcm_encoding,
        pcm_rate,
        pcm_channels,
        hand_back,
        android_route,
        volume_continuity,
    }))
}

pub(crate) fn decode(bytes: &[u8]) -> Result<PlaybackSnapshot> {
    if bytes.len() != 33 || bytes[0] != wire::STATE {
        return Err(PlaybackError::BridgeFailed);
    }
    fn i64_at(b: &[u8], at: usize) -> i64 {
        i64::from_be_bytes(b[at..at + 8].try_into().expect("length checked"))
    }
    let sequence = u64::try_from(i64_at(bytes, 1)).map_err(|_| PlaybackError::BridgeFailed)?;
    if sequence == 0 {
        return Err(PlaybackError::BridgeFailed);
    }
    let state = match i64_at(bytes, 9) {
        1 => PlaybackState::Idle,
        2 => PlaybackState::Buffering,
        3 => PlaybackState::Ready,
        4 => PlaybackState::Ended,
        _ => return Err(PlaybackError::BridgeFailed),
    };
    let position_ms = u64::try_from(i64_at(bytes, 17)).map_err(|_| PlaybackError::BridgeFailed)?;
    let playing = match i64_at(bytes, 25) {
        0 => false,
        1 => true,
        _ => return Err(PlaybackError::BridgeFailed),
    };
    Ok(PlaybackSnapshot {
        sequence,
        state,
        position_ms,
        playing,
    })
}

/// Decode bounded 1.1 diagnostics. These fields never grant stream-open authority.
pub(crate) fn decode_selected(bytes: &[u8]) -> Result<usbdac_player::SelectedUsbSnapshot> {
    use usbdac_player::{SelectedPcmTuple, SelectedProvenance, SelectedUsbSnapshot};
    if !(10..=8192).contains(&bytes.len()) || bytes[0] != wire::SELECTED {
        return Err(PlaybackError::BridgeFailed);
    }
    struct Reader<'a> {
        bytes: &'a [u8],
        position: usize,
    }
    impl Reader<'_> {
        fn take(&mut self, n: usize) -> Result<&[u8]> {
            let end = self
                .position
                .checked_add(n)
                .ok_or(PlaybackError::BridgeFailed)?;
            let data = self
                .bytes
                .get(self.position..end)
                .ok_or(PlaybackError::BridgeFailed)?;
            self.position = end;
            Ok(data)
        }
        fn byte(&mut self) -> Result<u8> {
            Ok(self.take(1)?[0])
        }
        fn text(&mut self) -> Result<Option<String>> {
            let n = u16::from_be_bytes(
                self.take(2)?
                    .try_into()
                    .map_err(|_| PlaybackError::BridgeFailed)?,
            );
            if n == u16::MAX {
                return Ok(None);
            }
            if n > 4096 {
                return Err(PlaybackError::BridgeFailed);
            }
            let text = std::str::from_utf8(self.take(usize::from(n))?)
                .map_err(|_| PlaybackError::BridgeFailed)?;
            Ok(Some(text.to_owned()))
        }
        fn required(&mut self) -> Result<String> {
            self.text()?.ok_or(PlaybackError::BridgeFailed)
        }
        fn tuple(&mut self) -> Result<SelectedPcmTuple> {
            let rate = u32::from_be_bytes(
                self.take(4)?
                    .try_into()
                    .map_err(|_| PlaybackError::BridgeFailed)?,
            );
            let channels = self.byte()?;
            let valid_bits = self.byte()?;
            let subslot_bytes = self.byte()?;
            let counter = u32::from_be_bytes(
                self.take(4)?
                    .try_into()
                    .map_err(|_| PlaybackError::BridgeFailed)?,
            );
            let encoding = self.required()?;
            if !matches!(encoding.as_str(), "PCM" | "PCM_U8" | "PCM_FLOAT32") {
                return Err(PlaybackError::BridgeFailed);
            }
            let result = SelectedPcmTuple {
                sample_rate: rate,
                channels,
                valid_bits,
                subslot_bytes,
                encoding,
                counter_rate_hz: if counter == 0 { None } else { Some(counter) },
            };
            if result.sample_rate == 0
                || !(1..=8).contains(&result.channels)
                || result.valid_bits == 0
                || result.valid_bits > 32
                || result.subslot_bytes > 4
            {
                return Err(PlaybackError::BridgeFailed);
            }
            Ok(result)
        }
        fn strings(&mut self, max: u8) -> Result<Vec<String>> {
            let count = self.byte()?;
            if count > max {
                return Err(PlaybackError::BridgeFailed);
            }
            (0..count).map(|_| self.required()).collect()
        }
    }
    let mut reader = Reader { bytes, position: 1 };
    let sequence = u64::try_from(i64::from_be_bytes(
        reader
            .take(8)?
            .try_into()
            .map_err(|_| PlaybackError::BridgeFailed)?,
    ))
    .map_err(|_| PlaybackError::BridgeFailed)?;
    if sequence == 0 {
        return Err(PlaybackError::BridgeFailed);
    }
    let provenance = match reader.byte()? {
        1 => SelectedProvenance::NativeSession,
        2 => SelectedProvenance::SoftwareTransport,
        _ => return Err(PlaybackError::BridgeFailed),
    };
    let decision_kind = reader.required()?;
    if decision_kind != "DIRECT_USB" {
        return Err(PlaybackError::BridgeFailed);
    }
    let requested = reader.tuple()?;
    let wire = reader.tuple()?;
    if wire.counter_rate_hz.is_none() {
        return Err(PlaybackError::BridgeFailed);
    }
    let conversion = reader.text()?;
    let reason = reader.required()?;
    let guarantee = reader.required()?;
    let route = reader.text()?;
    let rejections = reader.strings(32)?;
    let source_channels = reader.strings(8)?;
    let producer_channels = reader.strings(8)?;
    let wire_channels = reader.strings(8)?;
    let count = reader.byte()?;
    if count > 8 {
        return Err(PlaybackError::BridgeFailed);
    }
    let wire_to_input = reader.take(usize::from(count))?.to_vec();
    if !wire_to_input.is_empty()
        && (wire_to_input.len() != usize::from(wire.channels)
            || wire_to_input.iter().any(|v| *v >= requested.channels)
            || wire_to_input
                .iter()
                .copied()
                .collect::<std::collections::HashSet<_>>()
                .len()
                != wire_to_input.len())
    {
        return Err(PlaybackError::BridgeFailed);
    }
    let retirement = match reader.byte()? {
        1 => "active",
        2 => "unresolved",
        _ => return Err(PlaybackError::BridgeFailed),
    }
    .to_owned();
    if reader.position != bytes.len() {
        return Err(PlaybackError::BridgeFailed);
    }
    Ok(SelectedUsbSnapshot {
        sequence,
        provenance,
        decision_kind,
        requested,
        wire,
        conversion,
        reason,
        guarantee,
        route,
        rejections,
        source_channels,
        producer_channels,
        wire_channels,
        wire_to_input,
        retirement,
    })
}

/// Decode bounded original-DSD evidence; output counters are estimates only.
pub(crate) fn decode_dsd(bytes: &[u8]) -> Result<Option<usbdac_player::OriginalDsdSnapshot>> {
    use usbdac_player::{
        DsdCounterExactness, DsdOutputCounter, DsdSelectedTransport, OriginalDsdSnapshot,
    };
    let bad = || PlaybackError::BridgeFailed;
    if bytes.len() < 14 || bytes[0] != wire::DSD_EVIDENCE {
        return Err(bad());
    }
    let sequence = u64::try_from(i64::from_be_bytes(
        bytes[1..9].try_into().map_err(|_| bad())?,
    ))
    .map_err(|_| bad())?;
    let n = u32::from_be_bytes(bytes[9..13].try_into().map_err(|_| bad())?) as usize;
    if sequence == 0 || n == 0 || n > 8192 || n != bytes.len() - 13 {
        return Err(bad());
    }
    let v: serde_json::Value = serde_json::from_slice(&bytes[13..]).map_err(|_| bad())?;
    let map = v.as_object().ok_or_else(bad)?;
    let active = map
        .get("active")
        .and_then(|v| v.as_bool())
        .ok_or_else(bad)?;
    if !active {
        return if map.len() == 1 { Ok(None) } else { Err(bad()) };
    }
    let text = |name: &str| -> Result<String> {
        let value = map.get(name).and_then(|v| v.as_str()).ok_or_else(bad)?;
        if value.is_empty() || value.len() > 1024 {
            return Err(bad());
        }
        Ok(value.to_owned())
    };
    let number =
        |name: &str| -> Result<u64> { map.get(name).and_then(|v| v.as_u64()).ok_or_else(bad) };
    let array = |name: &str| -> Result<Vec<String>> {
        let list = map.get(name).and_then(|v| v.as_array()).ok_or_else(bad)?;
        if list.len() > 8 {
            return Err(bad());
        }
        list.iter()
            .map(|v| {
                let s = v.as_str().ok_or_else(bad)?;
                if s.is_empty() || s.len() > 64 {
                    return Err(bad());
                }
                Ok(s.to_owned())
            })
            .collect()
    };
    let channels = array("channels")?;
    let valid_bits = number("valid_bits")?;
    let first_bit = number("first_bit")?;
    let consumed_bits = number("consumed_bits")?;
    let bit_rate_hz = u32::try_from(number("bit_rate_hz")?).map_err(|_| bad())?;
    let tail = u8::try_from(number("tail_bits")?).map_err(|_| bad())?;
    let source_ended = map
        .get("source_ended")
        .and_then(|v| v.as_bool())
        .ok_or_else(bad)?;
    let presentation_ended = map
        .get("presentation_ended")
        .and_then(|v| v.as_bool())
        .ok_or_else(bad)?;
    if presentation_ended && !source_ended {
        return Err(bad());
    }
    if channels.is_empty()
        || channels
            .iter()
            .collect::<std::collections::HashSet<_>>()
            .len()
            != channels.len()
        || bit_rate_hz == 0
        || bit_rate_hz % 8 != 0
        || valid_bits == 0
        || first_bit > valid_bits
        || consumed_bits > valid_bits - first_bit
        || tail > 7
        || source_ended && consumed_bits != valid_bits - first_bit
        || !source_ended && tail != 0
    {
        return Err(bad());
    }
    let transport = if map.get("target").is_some_and(|v| !v.is_null()) {
        let target = text("target")?;
        if target != "NATIVE" && target != "DOP" {
            return Err(bad());
        }
        let wire_order = array("wire_order")?;
        let mapping = map
            .get("wire_to_source")
            .and_then(|v| v.as_array())
            .ok_or_else(bad)?;
        let wire_to_source = mapping
            .iter()
            .map(|v| {
                v.as_u64()
                    .and_then(|n| u8::try_from(n).ok())
                    .ok_or_else(bad)
            })
            .collect::<Result<Vec<_>>>()?;
        let rate = u32::try_from(number("wire_rate_hz")?).map_err(|_| bad())?;
        let slot = u8::try_from(number("wire_slot_bytes")?).map_err(|_| bad())?;
        if wire_order.len() != channels.len()
            || wire_to_source.len() != channels.len()
            || rate == 0
            || slot == 0
            || wire_to_source
                .iter()
                .any(|i| usize::from(*i) >= channels.len())
            || wire_to_source
                .iter()
                .copied()
                .collect::<std::collections::HashSet<_>>()
                .len()
                != channels.len()
        {
            return Err(bad());
        }
        if wire_to_source
            .iter()
            .enumerate()
            .any(|(i, lane)| wire_order[i] != channels[usize::from(*lane)])
            || (target == "NATIVE"
                && (!matches!(slot, 1 | 2 | 4 | 8)
                    || u64::from(rate) * u64::from(slot) * 8 != u64::from(bit_rate_hz)))
            || (target == "DOP"
                && (!matches!(slot, 3 | 4) || u64::from(rate) * 16 != u64::from(bit_rate_hz)))
        {
            return Err(bad());
        }
        Some(DsdSelectedTransport {
            target,
            wire_rate_hz: rate,
            wire_slot_bytes: slot,
            wire_order,
            wire_to_source,
        })
    } else {
        None
    };
    let output_counter = if map.get("counter_rate_hz").is_some_and(|v| !v.is_null()) {
        if text("counter_exactness")? != "OUTPUT_COUNTER_ESTIMATE" {
            return Err(bad());
        }
        let rate = u32::try_from(number("counter_rate_hz")?).map_err(|_| bad())?;
        if rate != bit_rate_hz / 8 || transport.is_none() {
            return Err(bad());
        }
        let accepted = number("accepted_producer_byte_frames")?;
        let played = number("played_byte_frames")?;
        if played > accepted || accepted > (valid_bits - first_bit) / 8 {
            return Err(bad());
        }
        Some(DsdOutputCounter {
            accepted_producer_byte_frames: accepted,
            played_byte_frames: played,
            counter_rate_hz: rate,
            exactness: DsdCounterExactness::OutputCounterEstimate,
        })
    } else {
        None
    };
    let seek_generation = number("seek_generation")?;
    let source_epoch = number("source_epoch")?;
    if seek_generation.checked_add(1) != Some(source_epoch) {
        return Err(bad());
    }
    Ok(Some(OriginalDsdSnapshot {
        sequence,
        occurrence: text("occurrence")?,
        queue_occurrence: text("queue_occurrence")?,
        observer: text("observer")?,
        period_window_sequence: map
            .get("period_window_sequence")
            .and_then(|v| v.as_i64())
            .ok_or_else(bad)?,
        track: text("track")?,
        descriptor_revision: number("descriptor_revision")?,
        seek_generation,
        source_identity: text("source_identity")?,
        source_epoch,
        plan_revision: number("plan_revision")?,
        bit_rate_hz,
        channels,
        valid_bits,
        first_bit,
        consumed_bits,
        non_source_tail_bits: tail,
        source_ended,
        presentation_ended,
        transport,
        output_counter,
    }))
}

pub(crate) fn decode_dsd_conversion(
    bytes: &[u8],
) -> Result<Option<usbdac_player::DsdConvertedPcmSnapshot>> {
    use usbdac_player::{
        DsdConversionExactness, DsdConversionPhase, DsdConversionSpanSnapshot,
        DsdConvertedPcmSnapshot,
    };
    let bad = || PlaybackError::BridgeFailed;
    if bytes.len() < 14 || bytes[0] != wire::DSD_CONVERSION {
        return Err(bad());
    }
    let size = u32::from_be_bytes(bytes[9..13].try_into().map_err(|_| bad())?) as usize;
    if size == 0 || size > 8192 || size != bytes.len() - 13 {
        return Err(bad());
    }
    let value: serde_json::Value = serde_json::from_slice(&bytes[13..]).map_err(|_| bad())?;
    let map = value.as_object().ok_or_else(bad)?;
    if !map
        .get("active")
        .and_then(|v| v.as_bool())
        .ok_or_else(bad)?
    {
        return if map.len() == 1 { Ok(None) } else { Err(bad()) };
    }
    let source_bytes = serde_json::to_vec(map.get("source").ok_or_else(bad)?).map_err(|_| bad())?;
    if source_bytes.len() > 8192 {
        return Err(bad());
    }
    let mut source_event = Vec::with_capacity(13 + source_bytes.len());
    source_event.push(wire::DSD_EVIDENCE);
    source_event.extend_from_slice(&bytes[1..9]);
    source_event.extend_from_slice(&(source_bytes.len() as u32).to_be_bytes());
    source_event.extend_from_slice(&source_bytes);
    let source = decode_dsd(&source_event)?.ok_or_else(bad)?;
    let number =
        |key: &str| -> Result<u64> { map.get(key).and_then(|v| v.as_u64()).ok_or_else(bad) };
    let text = |key: &str| -> Result<String> {
        let value = map.get(key).and_then(|v| v.as_str()).ok_or_else(bad)?;
        if value.is_empty() || value.len() > 1024 {
            return Err(bad());
        }
        Ok(value.to_owned())
    };
    let source_epoch = number("source_epoch")?;
    if source_epoch != source.source_epoch {
        return Err(bad());
    }
    let source_bit_rate_hz = u32::try_from(number("source_rate")?).map_err(|_| bad())?;
    let pcm_rate_hz = u32::try_from(number("pcm_rate")?).map_err(|_| bad())?;
    let algorithmic_delay_byte_frames =
        u32::try_from(number("delay_byte_frames")?).map_err(|_| bad())?;
    let pcm_frame_count = u32::try_from(number("pcm_count")?).map_err(|_| bad())?;
    let pcm_start_frame = number("pcm_start")?;
    let source_start = number("source_start")?;
    let source_end = number("source_end")?;
    let start_remainder = number("start_remainder")?;
    let end_remainder = number("end_remainder")?;
    let replay_origin_bit = number("replay_origin_bit")?;
    let discarded_pcm_prefix = number("discarded_pcm_prefix")?;
    if source_bit_rate_hz != source.bit_rate_hz
        || pcm_rate_hz == 0
        || pcm_frame_count == 0
        || pcm_start_frame
            .checked_add(u64::from(pcm_frame_count))
            .is_none()
        || source_start > source_end
        || source_end > source.valid_bits
        || replay_origin_bit > source.valid_bits
        || pcm_start_frame < discarded_pcm_prefix
        || start_remainder >= u64::from(pcm_rate_hz)
        || end_remainder >= u64::from(pcm_rate_hz)
    {
        return Err(bad());
    }
    let phase = match text("phase")?.as_str() {
        "REPLAY_HISTORY" => DsdConversionPhase::ReplayHistory,
        "PRESENTATION" => DsdConversionPhase::Presentation,
        "CONVERTER_DRAIN" => DsdConversionPhase::ConverterDrain,
        _ => return Err(bad()),
    };
    if text("exactness")? != "UNAVAILABLE" {
        return Err(bad());
    }
    let optional_count = |name: &str| -> Result<Option<u32>> {
        match map.get(name).ok_or_else(bad)? {
            serde_json::Value::Null => Ok(None),
            v => Ok(Some(
                u32::try_from(v.as_u64().ok_or_else(bad)?).map_err(|_| bad())?,
            )),
        }
    };
    let accepted = optional_count("accepted_pcm_frames")?;
    let discarded = optional_count("discarded_pcm_frames")?;
    if accepted.is_some() != discarded.is_some()
        || accepted
            .zip(discarded)
            .is_some_and(|(a, d)| a.checked_add(d) != Some(pcm_frame_count))
    {
        return Err(bad());
    }
    let span_retired = map
        .get("span_retired")
        .and_then(|v| v.as_bool())
        .ok_or_else(bad)?;
    let conversion_ended = map
        .get("conversion_ended")
        .and_then(|v| v.as_bool())
        .ok_or_else(bad)?;
    if conversion_ended && !source.source_ended {
        return Err(bad());
    }
    let span = DsdConversionSpanSnapshot {
        source_epoch,
        span_id: number("span_id")?,
        converter_settings: text("settings")?,
        source_bit_rate_hz,
        pcm_rate_hz,
        algorithmic_delay_byte_frames,
        replay_origin_bit,
        discarded_pcm_prefix,
        pcm_start_frame,
        pcm_frame_count,
        source_valid_bit_start: source_start,
        source_valid_bit_end_exclusive: source_end,
        start_remainder,
        end_remainder,
        phase,
        exactness: DsdConversionExactness::Unavailable,
    };
    Ok(Some(DsdConvertedPcmSnapshot {
        source,
        span,
        accepted_producer_pcm_frames: accepted,
        discarded_pcm_frames: discarded,
        span_retired,
        conversion_ended,
    }))
}

pub(crate) fn decode_control_result(bytes: &[u8]) -> Result<usbdac_player::ControlResult> {
    use usbdac_player::{ControlKind as K, ControlOutcome as O};
    if bytes.len() != 27 || bytes[0] != wire::CONTROL_RESULT {
        return Err(PlaybackError::BridgeFailed);
    }
    let command = i64::from_be_bytes(
        bytes[9..17]
            .try_into()
            .map_err(|_| PlaybackError::BridgeFailed)?,
    );
    let revision = i64::from_be_bytes(
        bytes[17..25]
            .try_into()
            .map_err(|_| PlaybackError::BridgeFailed)?,
    );
    let control = match bytes[25] {
        1 => K::PlayerGain,
        2 => K::PlayerMute,
        3 => K::DeviceLevel,
        4 => K::DeviceMute,
        _ => return Err(PlaybackError::BridgeFailed),
    };
    let outcome = match bytes[26] {
        0 => O::Applied,
        1 => O::Unsupported,
        2 => O::Unavailable,
        3 => O::Rejected,
        4 => O::Stale,
        _ => return Err(PlaybackError::BridgeFailed),
    };
    if revision <= 0 {
        return Err(PlaybackError::BridgeFailed);
    }
    Ok(usbdac_player::ControlResult {
        command_id: usbdac_player::CommandId::new(command)
            .map_err(|_| PlaybackError::BridgeFailed)?,
        intent_revision: revision as u64,
        control,
        outcome,
    })
}

pub(crate) fn decode_platform_drm_visit_detail(
    bytes: &[u8],
) -> Result<Option<usbdac_player::PlatformDrmVisitDetail>> {
    let bad = || PlaybackError::BridgeFailed;
    if bytes.len() < 14 || bytes[0] != wire::PLATFORM_DRM_VISIT_DETAIL {
        return Err(bad());
    }
    let n = u32::from_be_bytes(bytes[9..13].try_into().map_err(|_| bad())?) as usize;
    if n == 0 || n > 4096 || n != bytes.len() - 13 {
        return Err(bad());
    }
    let value: serde_json::Value = serde_json::from_slice(&bytes[13..]).map_err(|_| bad())?;
    let map = value.as_object().ok_or_else(bad)?;
    if map.get("schemaVersion").and_then(|v| v.as_u64()) != Some(1) {
        return Err(bad());
    }
    let active = map
        .get("active")
        .and_then(|v| v.as_bool())
        .ok_or_else(bad)?;
    if !active {
        return if map.len() == 2 { Ok(None) } else { Err(bad()) };
    }
    if map.len() != 9 {
        return Err(bad());
    }
    let number = |key: &str| -> Result<u64> {
        map.get(key)
            .and_then(|v| v.as_u64())
            .filter(|v| *v > 0 && *v <= i64::MAX as u64)
            .ok_or_else(bad)
    };
    let optional = |key: &str, zero: bool| -> Result<Option<u64>> {
        match map.get(key).ok_or_else(bad)? {
            serde_json::Value::Null => Ok(None),
            v => v
                .as_u64()
                .filter(|n| *n <= i64::MAX as u64 && (zero || *n > 0))
                .map(Some)
                .ok_or_else(bad),
        }
    };
    let reason = match map.get("reasonCode").ok_or_else(bad)? {
        serde_json::Value::Null => None,
        serde_json::Value::String(v)
            if matches!(
                v.as_str(),
                "unknown"
                    | "secure_decoder_required"
                    | "session_unavailable"
                    | "direct_format_unsupported"
                    | "direct_open_failed"
                    | "direct_write_failed"
                    | "usb_detached"
                    | "route_unavailable"
                    | "direct_gain_unavailable"
                    | "direct_gain_discontinuity"
                    | "direct_gain_discontinuity_unknown"
                    | "direct_gain_discontinuity_mute_unknown"
                    | "handback_close_failed"
                    | "handoff_mute_unknown"
            ) =>
        {
            Some(v.clone())
        }
        _ => return Err(bad()),
    };
    // No position-continuity categories are emitted until their source is authoritative.
    if !map.get("positionContinuity").ok_or_else(bad)?.is_null() {
        return Err(bad());
    }
    Ok(Some(usbdac_player::PlatformDrmVisitDetail {
        occurrence: number("occurrence")?,
        selection_revision: number("selectionRevision")?,
        visit_revision: optional("visitRevision", false)?,
        physical_leg_revision: optional("physicalLegRevision", false)?,
        reason_code: reason,
        unplayed_direct_frames: optional("unplayedDirectFrames", true)?,
        position_continuity: None,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn state_is_millisecond_precision_and_validated() {
        let mut event = vec![wire::STATE];
        for value in [1_i64, 3, 123, 1] {
            event.extend_from_slice(&value.to_be_bytes());
        }
        let state = decode(&event).unwrap();
        assert_eq!(state.sequence, 1);
        assert_eq!(state.position_ms, 123);
        assert_eq!(state.state, PlaybackState::Ready);
        assert!(state.playing);
        event[32] = 2;
        assert_eq!(decode(&event), Err(PlaybackError::BridgeFailed));
    }
}
