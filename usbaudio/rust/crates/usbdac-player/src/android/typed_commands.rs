use super::wire;
use crate::{CommandId, PlaybackError, Result};

pub(crate) fn encode_platform_drm(id: CommandId, flags: u8, token: i64) -> Result<Vec<u8>> {
    if flags > 63 || token < 0 || (flags & 1 == 0 && flags != 0) {
        return Err(PlaybackError::InvalidInput);
    }
    let mut bytes = Vec::with_capacity(18);
    bytes.push(wire::CREATE_PLATFORM_DRM);
    bytes.extend_from_slice(&id.get().to_be_bytes());
    bytes.push(flags);
    bytes.extend_from_slice(&token.to_be_bytes());
    Ok(bytes)
}

pub(crate) fn encode_typed_source(id: CommandId, source: &crate::TypedSource) -> Result<Vec<u8>> {
    let uri = source.uri().as_bytes();
    if uri.is_empty() || uri.len() > wire::MAX_URI_BYTES {
        return Err(PlaybackError::InvalidInput);
    }
    let mut bytes = Vec::with_capacity(15 + uri.len());
    bytes.push(wire::SET_TYPED_SOURCE);
    bytes.extend_from_slice(&id.get().to_be_bytes());
    bytes.push(source.kind());
    bytes.push(source.media_hint().wire());
    bytes.extend_from_slice(&(uri.len() as u32).to_be_bytes());
    bytes.extend_from_slice(uri);
    Ok(bytes)
}
