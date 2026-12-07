//! Named PCM identities for the constrained, permutation-only transport path.

use crate::{
    ChannelMap, ChannelPosition, Encoding, Error, RatePolicy, StreamFormat, StreamRequest,
};
use std::sync::Arc;

/// How the producer's named positions may relate to the USB wire order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PcmLayoutPolicy {
    ExactOrder,
    Permutation,
}

/// Producer order and required speaker identities. This does not remix samples.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PcmChannelConstraint {
    positions: Vec<ChannelPosition>,
    policy: PcmLayoutPolicy,
}

impl PcmChannelConstraint {
    pub fn new(positions: Vec<ChannelPosition>, policy: PcmLayoutPolicy) -> Result<Self, Error> {
        if positions.is_empty()
            || positions.len() > 8
            || positions
                .iter()
                .enumerate()
                .any(|(i, p)| !conventional(*p) || positions[..i].contains(p))
        {
            return Err(Error::InvalidArgument(
                "PCM layout needs 1..8 unique conventional positions".into(),
            ));
        }
        Ok(Self { positions, policy })
    }

    pub fn positions(&self) -> &[ChannelPosition] {
        &self.positions
    }
    pub fn policy(&self) -> PcmLayoutPolicy {
        self.policy
    }

    pub(crate) fn validate_request(&self, request: &StreamRequest) -> Result<(), Error> {
        if !(request.encoding == Encoding::Pcm
            || (request.encoding == Encoding::PcmFloat32 && request.bit_depth == 32))
            || request.rate_policy != RatePolicy::Exact
            || request.sample_rate == 0
            || !matches!(request.bit_depth, 16 | 24 | 32)
            || usize::from(request.channels) != self.positions.len()
        {
            return Err(Error::InvalidArgument(
                "constrained layout requires exact-rate signed PCM or float32 and matching channels".into(),
            ));
        }
        Ok(())
    }

    /// Return each wire channel's index in the producer order, if bijective.
    pub(crate) fn permutation(&self, map: &ChannelMap) -> Option<Vec<usize>> {
        if map.positions().len() != self.positions.len() {
            return None;
        }
        let mut result = Vec::with_capacity(self.positions.len());
        for (wire, position) in map.positions().iter().enumerate() {
            let source = self.positions.iter().position(|p| p == position)?;
            if result.contains(&source)
                || (self.policy == PcmLayoutPolicy::ExactOrder && source != wire)
            {
                return None;
            }
            result.push(source);
        }
        Some(result)
    }

    pub(crate) fn matches_pinned_map(&self, pinned: &ChannelMap, actual: &ChannelMap) -> bool {
        pinned == actual && self.permutation(actual).is_some()
    }
}

fn conventional(position: ChannelPosition) -> bool {
    use ChannelPosition::*;
    matches!(
        position,
        FrontLeft
            | FrontRight
            | FrontCenter
            | LowFrequency
            | BackLeft
            | BackRight
            | FrontLeftOfCenter
            | FrontRightOfCenter
            | BackCenter
            | SideLeft
            | SideRight
    )
}

/// Diagnostic view and one-time authority belonging to one DAC session.
#[derive(Clone)]
pub struct ConstrainedPcmFormat {
    pub(crate) token: Arc<()>,
    pub(crate) generation: u64,
    pub(crate) owner: usize,
    pub(crate) constraint: PcmChannelConstraint,
    pub(crate) format: StreamFormat,
    pub(crate) wire_to_source: Vec<usize>,
}

impl std::fmt::Debug for ConstrainedPcmFormat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConstrainedPcmFormat")
            .field("format", &self.format)
            .field("wire_to_source", &self.wire_to_source)
            .finish_non_exhaustive()
    }
}

impl ConstrainedPcmFormat {
    pub fn format(&self) -> &StreamFormat {
        &self.format
    }
    pub fn wire_to_source(&self) -> &[usize] {
        &self.wire_to_source
    }
    pub fn constraint(&self) -> &PcmChannelConstraint {
        &self.constraint
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Authority {
    Invalid,
    Admitted,
    Opening,
    Active,
}

/// Exact receipt admission observed under the owning DAC's control lock.
#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PcmLayoutAdmission {
    Admitted,
    NotAdmitted,
}

/// Held under the session lock. The Arc token is private and compared by identity.
#[derive(Debug)]
pub(crate) struct LayoutAuthority {
    generation: u64,
    token: Option<Arc<()>>,
    authority: Authority,
    strict: bool,
}

impl Default for LayoutAuthority {
    fn default() -> Self {
        Self {
            generation: 0,
            token: None,
            authority: Authority::Invalid,
            strict: false,
        }
    }
}

impl LayoutAuthority {
    pub(crate) fn begin_strict(&mut self, slot_occupied: bool) -> Result<u64, Error> {
        if slot_occupied {
            return Err(Error::InvalidState("a stream is open or retiring".into()));
        }
        self.transaction(true)
    }
    pub(crate) fn begin_legacy(&mut self) -> Result<(), Error> {
        if matches!(self.authority, Authority::Opening | Authority::Active) {
            return Err(Error::Busy);
        }
        let strict = self.strict;
        self.transaction(strict).map(|_| ())
    }
    pub(crate) fn legacy_success(&mut self) {
        self.strict = false;
    }
    pub(crate) fn transaction(&mut self, strict: bool) -> Result<u64, Error> {
        self.authority = Authority::Invalid;
        self.token = None;
        self.strict = strict;
        self.generation = match self.generation.checked_add(1) {
            Some(next) => next,
            None => {
                self.strict = true;
                return Err(Error::InvalidState("layout generation exhausted".into()));
            }
        };
        Ok(self.generation)
    }
    pub(crate) fn admit(&mut self, generation: u64) -> Result<Arc<()>, Error> {
        if !self.strict || self.generation != generation || self.authority != Authority::Invalid {
            return Err(Error::InvalidState("layout transaction changed".into()));
        }
        let token = Arc::new(());
        self.token = Some(token.clone());
        self.authority = Authority::Admitted;
        Ok(token)
    }
    pub(crate) fn reserve(&mut self, receipt: &ConstrainedPcmFormat) -> Result<(), Error> {
        self.reserve_token(receipt.generation, &receipt.token)
    }
    fn reserve_token(&mut self, generation: u64, token: &Arc<()>) -> Result<(), Error> {
        if !self.is_admitted(generation, token) {
            return Err(Error::InvalidState(
                "stale or consumed layout receipt".into(),
            ));
        }
        self.authority = Authority::Opening;
        Ok(())
    }
    fn is_admitted(&self, generation: u64, token: &Arc<()>) -> bool {
        self.authority == Authority::Admitted
            && self.generation == generation
            && self
                .token
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, token))
    }
    pub(crate) fn admission(&self, receipt: &ConstrainedPcmFormat) -> PcmLayoutAdmission {
        if self.is_admitted(receipt.generation, &receipt.token) {
            PcmLayoutAdmission::Admitted
        } else {
            PcmLayoutAdmission::NotAdmitted
        }
    }
    pub(crate) fn activate(&mut self) {
        if self.authority == Authority::Opening {
            self.authority = Authority::Active;
        }
    }
    pub(crate) fn invalidate(&mut self) {
        self.authority = Authority::Invalid;
        self.token = None;
    }
    pub(crate) fn invalidate_token(&mut self, token: &Arc<()>) {
        if self
            .token
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, token))
        {
            self.invalidate();
        }
    }
    pub(crate) fn failed_open(&mut self, token: &Arc<()>, retained: bool, cause: Error) -> Error {
        self.invalidate_token(token);
        if retained {
            cause
        } else {
            Error::ReconfigureUnusable(format!(
                "constrained PCM open failed and owner retirement is unresolved: {cause}"
            ))
        }
    }
    pub(crate) fn blocks_legacy(&self) -> bool {
        self.strict
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ChannelPosition::*;

    #[test]
    fn admission_uses_the_same_exact_predicate_as_reservation() {
        use crate::fake::{FakeDac, PlaybackDevice};
        let request = StreamRequest::pcm(48_000, 2, 16);
        let fake = FakeDac::new(crate::DeviceInfo::new(1, 2, "test"), vec![request], 16).unwrap();
        let mut state = LayoutAuthority::default();
        let generation = state.begin_strict(false).unwrap();
        let token = state.admit(generation).unwrap();
        let receipt = ConstrainedPcmFormat {
            token: token.clone(),
            generation,
            owner: 0,
            constraint: PcmChannelConstraint::new(
                vec![FrontLeft, FrontRight],
                PcmLayoutPolicy::Permutation,
            )
            .unwrap(),
            format: fake.negotiate(&request).unwrap(),
            wire_to_source: vec![0, 1],
        };
        assert_eq!(state.admission(&receipt), PcmLayoutAdmission::Admitted);
        state.reserve(&receipt).unwrap();
        assert_eq!(state.admission(&receipt), PcmLayoutAdmission::NotAdmitted);
        state.invalidate_token(&token);
        assert_eq!(state.admission(&receipt), PcmLayoutAdmission::NotAdmitted);
    }

    #[test]
    fn speaker_identity_and_permutation_are_exact() {
        let c =
            PcmChannelConstraint::new(vec![FrontRight, FrontLeft], PcmLayoutPolicy::Permutation)
                .unwrap();
        assert_eq!(
            c.permutation(&ChannelMap::from_positions(vec![FrontLeft, FrontRight]).unwrap()),
            Some(vec![1, 0])
        );
        assert_eq!(
            c.permutation(&ChannelMap::from_positions(vec![FrontLeft, FrontLeft]).unwrap()),
            None
        );
        let original = ChannelMap::from_positions(vec![FrontRight, FrontLeft]).unwrap();
        let changed = ChannelMap::from_positions(vec![FrontLeft, FrontRight]).unwrap();
        assert!(c.matches_pinned_map(&original, &original));
        assert!(!c.matches_pinned_map(&original, &changed));
        let side =
            PcmChannelConstraint::new(vec![SideLeft, SideRight], PcmLayoutPolicy::Permutation)
                .unwrap();
        assert_eq!(
            side.permutation(&ChannelMap::from_positions(vec![BackLeft, BackRight]).unwrap()),
            None
        );
        assert!(PcmChannelConstraint::new(
            vec![FrontLeft, FrontLeft],
            PcmLayoutPolicy::Permutation
        )
        .is_err());
        assert!(PcmChannelConstraint::new(
            vec![Unspecified { index: 0 }],
            PcmLayoutPolicy::Permutation
        )
        .is_err());
    }

    #[test]
    fn token_retirement_cannot_revoke_new_generation_and_legacy_failure_keeps_tombstone() {
        let mut state = LayoutAuthority::default();
        let first = state.transaction(true).unwrap();
        let old = state.admit(first).unwrap();
        state.reserve_token(first, &old).unwrap();
        state.activate();
        assert!(state.reserve_token(first, &old).is_err());
        assert!(matches!(state.begin_legacy(), Err(Error::Busy)));
        assert!(state
            .token
            .as_ref()
            .is_some_and(|token| Arc::ptr_eq(token, &old)));
        let next = state.transaction(true).unwrap();
        let current = state.admit(next).unwrap();
        state.invalidate_token(&old);
        assert!(state.reserve_token(next, &current).is_ok());
        assert!(matches!(state.begin_legacy(), Err(Error::Busy)));
        assert_eq!(state.authority, Authority::Opening);
        assert!(state
            .token
            .as_ref()
            .is_some_and(|token| Arc::ptr_eq(token, &current)));
        state.invalidate_token(&current);
        state.begin_legacy().unwrap();
        assert!(state.blocks_legacy());
        // A failed legacy attempt does not call legacy_success; retry explicitly.
        state.begin_legacy().unwrap();
        assert!(state.blocks_legacy());
        state.legacy_success();
        assert!(!state.blocks_legacy());
        assert!(state.reserve_token(next, &current).is_err());
    }

    #[test]
    fn retired_and_failed_open_tokens_cannot_be_reused() {
        let mut state = LayoutAuthority::default();
        let generation = state.transaction(true).unwrap();
        let token = state.admit(generation).unwrap();
        state.reserve_token(generation, &token).unwrap();
        state.invalidate_token(&token);
        state.invalidate_token(&token);
        assert!(state.reserve_token(generation, &token).is_err());
        assert!(state.blocks_legacy());
    }

    #[test]
    fn failed_open_never_reissues_authority_and_unresolved_retirement_is_typed() {
        let mut state = LayoutAuthority::default();
        let generation = state.transaction(true).unwrap();
        let token = state.admit(generation).unwrap();
        state.reserve_token(generation, &token).unwrap();
        let error = state.failed_open(&token, false, Error::Control("restore failed".into()));
        assert!(matches!(error, Error::ReconfigureUnusable(_)));
        assert!(state.reserve_token(generation, &token).is_err());
    }

    #[test]
    fn concurrent_receipt_reservations_admit_one() {
        use std::sync::{Barrier, Mutex};
        let mut initial = LayoutAuthority::default();
        let generation = initial.transaction(true).unwrap();
        let token = initial.admit(generation).unwrap();
        let shared = Arc::new(Mutex::new(initial));
        let barrier = Arc::new(Barrier::new(3));
        let workers: Vec<_> = (0..2)
            .map(|_| {
                let shared = shared.clone();
                let barrier = barrier.clone();
                let token = token.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    shared
                        .lock()
                        .unwrap()
                        .reserve_token(generation, &token)
                        .is_ok()
                })
            })
            .collect();
        barrier.wait();
        assert_eq!(
            workers
                .into_iter()
                .map(|worker| worker.join().unwrap())
                .filter(|ok| *ok)
                .count(),
            1
        );
    }

    #[test]
    fn retiring_slot_prevents_new_transaction_and_old_close_cannot_revoke_new_token() {
        let mut state = LayoutAuthority::default();
        let first = state.begin_strict(false).unwrap();
        let old = state.admit(first).unwrap();
        state.reserve_token(first, &old).unwrap();
        state.activate();
        assert!(state.begin_strict(true).is_err());
        assert!(state
            .token
            .as_ref()
            .is_some_and(|token| Arc::ptr_eq(token, &old)));
        state.invalidate_token(&old);
        let second = state.begin_strict(false).unwrap();
        let current = state.admit(second).unwrap();
        state.invalidate_token(&old);
        assert!(state.reserve_token(second, &current).is_ok());
    }

    #[test]
    fn concurrent_close_and_new_transaction_keep_one_slot_owner() {
        use std::sync::{Barrier, Mutex};
        let mut state = LayoutAuthority::default();
        let generation = state.begin_strict(false).unwrap();
        let old = state.admit(generation).unwrap();
        state.reserve_token(generation, &old).unwrap();
        state.activate();
        let shared = Arc::new(Mutex::new((state, true)));
        let barrier = Arc::new(Barrier::new(3));
        let closer = {
            let shared = shared.clone();
            let barrier = barrier.clone();
            let old = old.clone();
            std::thread::spawn(move || {
                barrier.wait();
                let mut pair = shared.lock().unwrap();
                pair.0.invalidate_token(&old);
                pair.1 = false;
            })
        };
        let opener = {
            let shared = shared.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                let mut pair = shared.lock().unwrap();
                let occupied = pair.1;
                pair.0.begin_strict(occupied).is_ok()
            })
        };
        barrier.wait();
        closer.join().unwrap();
        let admitted = opener.join().unwrap();
        let mut pair = shared.lock().unwrap();
        if admitted {
            assert_eq!(pair.0.generation, generation + 1);
        } else {
            assert_eq!(pair.0.generation, generation);
            pair.0.begin_strict(false).unwrap();
        }
        assert!(!pair.1);
    }
}
