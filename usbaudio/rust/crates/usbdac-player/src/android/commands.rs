use super::wire;
use usbdac_player::{CommandId, PlaybackError, Result, SourceSpec};

pub(crate) fn encode(
    kind: u8,
    id: CommandId,
    source: Option<&SourceSpec>,
    value: Option<u64>,
) -> Result<Vec<u8>> {
    let mut bytes = Vec::with_capacity(32);
    bytes.push(kind);
    bytes.extend_from_slice(&id.get().to_be_bytes());
    match kind {
        wire::SET_URI => {
            let uri = source.ok_or(PlaybackError::InvalidInput)?.uri().as_bytes();
            if uri.is_empty() || uri.len() > wire::MAX_URI_BYTES {
                return Err(PlaybackError::InvalidInput);
            }
            bytes.extend_from_slice(&(uri.len() as u32).to_be_bytes());
            bytes.extend_from_slice(uri);
        }
        wire::SEEK_MS => {
            let position = value.ok_or(PlaybackError::InvalidInput)?;
            let position = i64::try_from(position).map_err(|_| PlaybackError::InvalidInput)?;
            bytes.extend_from_slice(&position.to_be_bytes());
        }
        wire::CREATE => {
            let output = value.ok_or(PlaybackError::InvalidInput)?;
            if output > 1 {
                return Err(PlaybackError::InvalidInput);
            }
            bytes.push(output as u8);
        }
        wire::CREATE_STANDARD => {
            let flags = value.ok_or(PlaybackError::InvalidInput)?;
            if flags > 15 || flags & 1 == 0 && flags != 0 {
                return Err(PlaybackError::InvalidInput);
            }
            bytes.push(flags as u8);
        }
        wire::CREATE_DSD_STANDARD => {
            let intent = value.ok_or(PlaybackError::InvalidInput)?;
            if intent > 127
                || !(1..=4).contains(&(intent & 7))
                || intent & 8 == 0 && intent & 112 != 0
            {
                return Err(PlaybackError::InvalidInput);
            }
            bytes.push(intent as u8);
        }
        wire::CREATE_SELECTED => {
            let flags = value.ok_or(PlaybackError::InvalidInput)?;
            if flags > 7 {
                return Err(PlaybackError::InvalidInput);
            }
            bytes.push(flags as u8);
        }
        wire::PREPARE | wire::PLAY | wire::PAUSE | wire::STOP => (),
        _ => return Err(PlaybackError::InvalidInput),
    }
    Ok(bytes)
}

/// Encode the canonical configured create request. The opaque token is scoped by Kotlin.
pub(crate) fn encode_configured(
    id: CommandId,
    options: &usbdac_player::ConfiguredPlaybackOptions,
    token: i64,
) -> Result<Vec<u8>> {
    use usbdac_player::{
        AndroidDigitalPolicy as Digital, AndroidPcmEndpointIntent as Endpoint,
        ConfiguredDrmRoute as Route, ConfiguredDsdInputIntent as Dsd, ConfiguredIecCodec as Codec,
        ConfiguredIecSelection as Selection, ConfiguredPcmOutput as Pcm,
        DigitalConfirmation as Confirmation, DigitalFallback as Fallback,
        DigitalPreservation as Preservation, PlatformDrmBinding as Binding,
    };
    if token <= 0 {
        return Err(PlaybackError::InvalidInput);
    }
    let (pcm, flags) = match options.pcm {
        Pcm::Android(Endpoint::SystemDefault) => (0, 0),
        Pcm::Android(Endpoint::SelectedDigital) => (2, 0),
        Pcm::Android(Endpoint::SelectedDigitalWithPcm16Conversion) => (2, 1),
        Pcm::SelectedUsb(p) => (
            1,
            (p.allow_conversion as u8)
                | ((p.allow_widening as u8) << 1)
                | ((p.require_hardware_volume as u8) << 2),
        ),
        Pcm::PreferredUsb(p) => (
            3,
            (p.allow_conversion as u8)
                | ((p.allow_widening as u8) << 1)
                | ((p.require_hardware_volume as u8) << 2),
        ),
    };
    let (digital, confirmation, preservation, fallback) = match &options.digital {
        Digital::Disabled => (0, options.pcm_confirmation, 0, 0),
        Digital::Encoded(p) => {
            if pcm == 2 && p.confirmation != options.pcm_confirmation {
                return Err(PlaybackError::InvalidInput);
            }
            let mut mask = 0;
            for f in &p.fallbacks {
                let bit = match f {
                    Fallback::DecodedPcm => 1,
                    Fallback::Core => 2,
                    Fallback::Downmix => 4,
                };
                if mask & bit != 0 {
                    return Err(PlaybackError::InvalidInput);
                }
                mask |= bit;
            }
            let preservation = match p.preservation {
                Preservation::RequireOriginal => 0,
                Preservation::AllowListedFallbacks => 1,
            };
            if preservation == 0 && mask != 0 {
                return Err(PlaybackError::InvalidInput);
            }
            (
                1,
                p.confirmation,
                preservation,
                mask | if p.allow_pcm16_conversion { 8 } else { 0 },
            )
        }
    };
    if digital == 0 && pcm != 2 && confirmation != Confirmation::Strict {
        return Err(PlaybackError::InvalidInput);
    }
    let codec_mask = |codecs: &[Codec]| -> Result<u32> {
        let mut mask = 0;
        for c in codecs {
            let bit = match c {
                Codec::Ac3 => 1,
                Codec::Eac3Base => 2,
            };
            if mask & bit != 0 {
                return Err(PlaybackError::InvalidInput);
            }
            mask |= bit;
        }
        Ok(mask)
    };
    let authorization = codec_mask(&options.custom_iec.codecs)?;
    if options.custom_iec.enabled != (authorization != 0) {
        return Err(PlaybackError::InvalidInput);
    }
    let (selection, selection_mask) = match &options.iec_selection {
        Selection::Disabled => (0, 0),
        Selection::PreferPlatformThenIec(c) => (1, codec_mask(c)?),
        Selection::PreferIecThenPlatform(c) => (2, codec_mask(c)?),
        Selection::RequireIec(c) => (3, codec_mask(c)?),
    };
    if selection != 0 && (selection_mask == 0 || selection_mask & !authorization != 0) {
        return Err(PlaybackError::InvalidInput);
    }
    let input = &options.input;
    let dsd = match input.dsd {
        Dsd::StandardPcmDefault => 0,
        Dsd::ConvertPcm => 1,
        Dsd::Preserve => 2,
        Dsd::NativeOnly => 3,
        Dsd::DopOnly => 4,
    };
    let route = match input.drm_route {
        Route::FollowPcm => 0,
        Route::DirectUsbPreferPlatformSecurity => 1,
        Route::DirectUsbPreferL3 => 2,
        Route::Android => 3,
    };
    let binding = match input.drm_binding {
        Binding::Media3Default => 0,
        Binding::ApplicationHost => 1,
    };
    let p = input.drm_pcm_policy;
    let drm_flags = (p.allow_conversion as u8)
        | ((p.allow_widening as u8) << 1)
        | ((p.require_hardware_volume as u8) << 2)
        | ((p.allow_float_to_24 as u8) << 3);
    let mut mimes = input.direct_audio_mime_types.clone();
    if mimes.len() > 32 || ((route == 0 || route == 3) && (drm_flags != 0 || !mimes.is_empty())) {
        return Err(PlaybackError::InvalidInput);
    }
    for mime in &mimes {
        if mime.len() > 128
            || !mime.starts_with("audio/")
            || !mime
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"/._+-".contains(&b))
        {
            return Err(PlaybackError::InvalidInput);
        }
    }
    mimes.sort_unstable();
    if mimes.windows(2).any(|w| w[0] == w[1]) {
        return Err(PlaybackError::InvalidInput);
    }
    let mut bytes = Vec::new();
    bytes.push(wire::CREATE_CONFIGURED);
    bytes.extend_from_slice(&id.get().to_be_bytes());
    bytes.extend_from_slice(&[
        pcm,
        flags,
        digital,
        if confirmation == Confirmation::Strict {
            0
        } else {
            1
        },
        preservation,
        fallback,
        options.custom_iec.enabled as u8,
    ]);
    bytes.extend_from_slice(&authorization.to_be_bytes());
    bytes.push(selection);
    bytes.extend_from_slice(&selection_mask.to_be_bytes());
    bytes.extend_from_slice(&[dsd, route, binding, drm_flags, mimes.len() as u8]);
    for mime in mimes {
        bytes.extend_from_slice(&(mime.len() as u16).to_be_bytes());
        bytes.extend_from_slice(mime.as_bytes());
    }
    bytes.extend_from_slice(&token.to_be_bytes());
    Ok(bytes)
}

pub(crate) fn encode_control(
    kind: u8,
    id: CommandId,
    revision: i64,
    value: f64,
) -> Result<Vec<u8>> {
    if revision <= 0 || !value.is_finite() {
        return Err(PlaybackError::InvalidInput);
    }
    let mut bytes = Vec::with_capacity(26);
    bytes.push(kind);
    bytes.extend_from_slice(&id.get().to_be_bytes());
    bytes.extend_from_slice(&revision.to_be_bytes());
    match kind {
        wire::SET_PLAYER_GAIN if (0.0..=1.0).contains(&value) => {
            bytes.extend_from_slice(&(value as f32).to_bits().to_be_bytes())
        }
        wire::SET_PLAYER_MUTE | wire::SET_DEVICE_MUTE if value == 0.0 || value == 1.0 => {
            bytes.push(value as u8)
        }
        wire::SET_DEVICE_LEVEL if (0.0..=1.0).contains(&value) => {
            bytes.push(0);
            bytes.extend_from_slice(&value.to_bits().to_be_bytes());
        }
        wire::REVOKE_CUSTOM_IEC if value == 0.0 => (),
        _ => return Err(PlaybackError::InvalidInput),
    }
    Ok(bytes)
}
pub(crate) fn encode_device_db(id: CommandId, revision: i64, db: f64) -> Result<Vec<u8>> {
    if revision <= 0 || !db.is_finite() {
        return Err(PlaybackError::InvalidInput);
    }
    let mut bytes = Vec::with_capacity(26);
    bytes.push(wire::SET_DEVICE_LEVEL);
    bytes.extend_from_slice(&id.get().to_be_bytes());
    bytes.extend_from_slice(&revision.to_be_bytes());
    bytes.push(1);
    bytes.extend_from_slice(&db.to_bits().to_be_bytes());
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn create_encodes_distinct_output_modes() {
        let id = CommandId::new(1).unwrap();
        let a = encode(wire::CREATE, id, None, Some(0)).unwrap();
        let b = encode(wire::CREATE, id, None, Some(1)).unwrap();
        assert_eq!(a.len(), 10);
        assert_eq!(a[9], 0);
        assert_eq!(b[9], 1);
        assert_eq!(
            encode(wire::CREATE, id, None, Some(2)),
            Err(PlaybackError::InvalidInput)
        );
    }
    #[test]
    fn selected_policy_is_distinct_and_rejects_unknown_flags() {
        let id = CommandId::new(1).unwrap();
        for flags in 0..=7 {
            assert_eq!(
                encode(wire::CREATE_SELECTED, id, None, Some(flags)).unwrap()[9],
                flags as u8
            );
        }
        assert_eq!(
            encode(wire::CREATE_SELECTED, id, None, Some(8)),
            Err(PlaybackError::InvalidInput)
        );
    }
    #[test]
    fn seek_rejects_values_outside_signed_wire_domain() {
        assert_eq!(
            encode(
                wire::SEEK_MS,
                CommandId::new(2).unwrap(),
                None,
                Some(u64::MAX)
            ),
            Err(PlaybackError::InvalidInput)
        );
    }
}
