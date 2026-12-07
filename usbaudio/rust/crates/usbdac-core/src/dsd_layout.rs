//! Strict original DSD lane identities. This does not reuse a PCM receipt as
//! evidence for a native alternate, and never implies a DoP decoder exists.
use crate::{ChannelMap, ChannelPosition, Error, PcmChannelConstraint, PcmLayoutPolicy};

/// Required source order; the selected wire order may permute whole lanes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DsdChannelConstraint {
    pub(crate) lanes: PcmChannelConstraint,
}
impl DsdChannelConstraint {
    pub fn new(positions: Vec<ChannelPosition>) -> Result<Self, Error> {
        Ok(Self {
            lanes: PcmChannelConstraint::new(positions, PcmLayoutPolicy::Permutation)?,
        })
    }
    pub fn positions(&self) -> &[ChannelPosition] {
        self.lanes.positions()
    }
    pub(crate) fn permutation(&self, wire: &ChannelMap) -> Option<Vec<usize>> {
        self.lanes.permutation(wire)
    }
}

/// Single-use, session-bound native DSD receipt. Its lane proof belongs to
/// this native alternate and cannot be used as a PCM layout receipt.
#[derive(Clone, Debug)]
pub struct ConstrainedDsdFormat {
    pub(crate) inner: crate::ConstrainedPcmFormat,
    pub(crate) constraint: DsdChannelConstraint,
}
impl ConstrainedDsdFormat {
    pub fn format(&self) -> &crate::StreamFormat {
        self.inner.format()
    }
    pub fn wire_to_source(&self) -> &[usize] {
        self.inner.wire_to_source()
    }
    pub fn constraint(&self) -> &DsdChannelConstraint {
        &self.constraint
    }
}
