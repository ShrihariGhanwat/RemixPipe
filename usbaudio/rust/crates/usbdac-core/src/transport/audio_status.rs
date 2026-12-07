//! In-stream audio status notifications, scoped to the owning AC endpoint.

use super::alternate_controls::advisory_controls;
use super::class_gap::{device_class_gap, ClassGap};
use super::iso::InterruptTransferSlot;
use super::uac1_status::{StreamWatch, Uac1Status};
use super::usbfs::{source_control, ClaimedHandle, UsbfsControlTransfer};
use super::{ClockChoice, Direction, Error, TransferType, UsageType};
use crate::clock_resolution::{ClockHopKind, ClockResolution};
use crate::descriptors::DescriptorIter;
use libusb1_sys::constants::{LIBUSB_TRANSFER_COMPLETED, LIBUSB_TRANSFER_NO_DEVICE};
use log::{info as log_info, warn as log_warn};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

// ADC3 Appendix A.22 (Table A-22): CUR = 0x01. The interrupt source
// attribute uses the same code as the class-specific Get Control request.
const CURRENT_ATTRIBUTE: u8 = 0x01;
const VERIFICATION_BUDGET: Duration = Duration::from_millis(50);

#[derive(Clone, Debug)]
pub(super) struct StreamStatusTarget {
    protocol: u8,
    control: u8,
    streaming: Vec<(u8, u8)>,
    reads: Vec<ExpectedRead>,
    data_endpoints: Vec<(u8, u8, u8)>,
    uac1_stream: Option<(Option<u32>, Option<u8>)>,
}

impl StreamStatusTarget {
    pub(super) fn new(
        protocol: u8,
        control: u8,
        interface: u8,
        alternate: u8,
        clock: Option<(&ClockChoice, u32)>,
    ) -> Self {
        let mut target = Self {
            protocol,
            control,
            streaming: vec![(interface, alternate)],
            reads: Vec::new(),
            data_endpoints: Vec::new(),
            uac1_stream: None,
        };
        if let Some((choice, rate)) = clock.filter(|(choice, _)| {
            choice.resolution == ClockResolution::Resolved && choice.control_interface == control
        }) {
            target.reads.push(ExpectedRead::new(
                control,
                choice.source_id,
                1,
                &rate.to_le_bytes(),
            ));
            target
                .reads
                .push(ExpectedRead::new(control, choice.source_id, 2, &[1]));
            for hop in &choice.path {
                match hop.kind {
                    ClockHopKind::Selector { selected_pin, .. } => {
                        target
                            .reads
                            .push(ExpectedRead::new(control, hop.id, 1, &[selected_pin]));
                    }
                    ClockHopKind::RateMultiplier {
                        numerator,
                        denominator,
                    } => {
                        target.reads.push(ExpectedRead::new(
                            control,
                            hop.id,
                            1,
                            &numerator.to_le_bytes(),
                        ));
                        target.reads.push(ExpectedRead::new(
                            control,
                            hop.id,
                            2,
                            &denominator.to_le_bytes(),
                        ));
                    }
                    _ => {}
                }
            }
        }
        target
    }

    pub(super) fn uac1(
        control: u8,
        interface: u8,
        alternate: u8,
        address: u8,
        expected_rate: Option<u32>,
        terminal: Option<u8>,
    ) -> Self {
        Self {
            protocol: 0,
            control,
            streaming: vec![(interface, alternate)],
            reads: Vec::new(),
            data_endpoints: vec![(interface, alternate, address)],
            uac1_stream: Some((expected_rate, terminal)),
        }
    }

    pub(super) fn add_streaming_alt(&mut self, interface: u8, alternate: u8) {
        if !self.streaming.contains(&(interface, alternate)) {
            self.streaming.push((interface, alternate));
        }
    }

    /// Register an advertised ADC3 active format already confirmed at activation.
    pub(super) fn add_adc3_active_format(&mut self, interface: u8, expected_mask: u64) {
        if self.protocol == 0x30 {
            // ADC3 5.2.2.1.3 and Table A-38: AS_AUDIO_DATA_FORMAT_CONTROL
            // selects the eight-byte active format bitmap.
            let mut read = ExpectedRead::new(interface, 0, 3, &expected_mask.to_le_bytes());
            read.recheck_on_alternate_change = true;
            self.reads.push(read);
        }
    }
    pub(super) fn add_data_endpoint(&mut self, interface: u8, alternate: u8, address: u8) {
        self.add_streaming_alt(interface, alternate);
        if !self
            .data_endpoints
            .contains(&(interface, alternate, address))
        {
            self.data_endpoints.push((interface, alternate, address));
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Recipient {
    Interface,
    Endpoint,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Address {
    recipient: Recipient,
    interface: u8,
    entity: u8,
    selector: u8,
}

impl Address {
    fn request_type(self) -> u8 {
        match self.recipient {
            Recipient::Interface => 0xa1,
            Recipient::Endpoint => 0xa2,
        }
    }

    fn index(self) -> u16 {
        u16::from(self.interface) | (u16::from(self.entity) << 8)
    }

    fn notification(record: &[u8]) -> Option<Self> {
        // bInfo bit 1 identifies an endpoint recipient; all other bits must be clear.
        if record.len() != 6 || record[1] != CURRENT_ATTRIBUTE || record[2] != 0 {
            return None;
        }
        let (recipient, interface, entity) = match record[0] {
            0 => (Recipient::Interface, record[4], record[5]),
            2 if record[5] == 0 && valid_endpoint_address(record[4]) => {
                (Recipient::Endpoint, record[4], 0)
            }
            _ => return None,
        };
        Some(Self {
            recipient,
            interface,
            entity,
            selector: record[3],
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ExpectedRead {
    address: Address,
    expected: Vec<u8>,
    recheck_on_alternate_change: bool,
    /// A read that only a well-formed reply can act on (LIFE-3): a stall, a
    /// failed transfer or a short reply is logged and tells nothing.
    advisory: bool,
}

impl ExpectedRead {
    fn new(interface: u8, entity: u8, selector: u8, expected: &[u8]) -> Self {
        Self {
            address: Address {
                recipient: Recipient::Interface,
                interface,
                entity,
                selector,
            },
            expected: expected.to_vec(),
            recheck_on_alternate_change: false,
            advisory: false,
        }
    }

    /// The Active Alternate Setting Control (AS_ACT_ALT_SETTING_CONTROL,
    /// UAC2 §5.2.6.1.1, uac2_audio20.txt:6408-6424) of a streaming interface:
    /// CUR is the alternate this stream set, or zero once the device has
    /// dropped it.
    ///
    /// Advisory, as the Valid Alternate Settings read is
    /// (`alternate_controls::live_availability`): Linux never sends it
    /// (references/linux/sound/usb/format.c:556-561 reads the alternate
    /// controls only for QUIRK_FLAG_VALIDATE_RATES; endpoint.c:920-955 reads
    /// nothing after SET_INTERFACE), so an unanswered read is no proof the
    /// alternate changed. Only a well-formed CUR naming another alternate is.
    fn active_alternate(interface: u8, alternate: u8) -> Self {
        Self {
            advisory: true,
            ..Self::new(interface, 0, 1, &[alternate])
        }
    }

    fn triggered_by(&self, address: Address) -> bool {
        self.address == address
            || (self.address.entity == 0
                && self.address.selector == 1
                && address
                    == Address {
                        selector: 2,
                        ..self.address
                    })
            || (self.recheck_on_alternate_change
                && matches!(address.selector, 1 | 2)
                && address
                    == Address {
                        selector: address.selector,
                        ..self.address
                    })
    }
}

fn add_read(reads: &mut Vec<ExpectedRead>, read: ExpectedRead) -> Result<(), Error> {
    if let Some(previous) = reads
        .iter_mut()
        .find(|previous| previous.address == read.address)
    {
        if previous.expected != read.expected {
            return Err(Error::Control(format!(
                "Contradictory audio status expectations for {:?}",
                read.address
            )));
        }
        previous.recheck_on_alternate_change |= read.recheck_on_alternate_change;
        // A strict expectation of the same control keeps its strict contract.
        previous.advisory &= read.advisory;
    } else {
        reads.push(read);
    }
    Ok(())
}

#[derive(Clone, Debug)]
struct EndpointFault {
    address: Address,
    armed: bool,
}

#[derive(Clone)]
struct RawExpectedRead {
    request_type: u8,
    request: u8,
    value: u16,
    index: u16,
    expected: Vec<u8>,
    fallback_index: Option<u16>,
}

#[derive(Debug, PartialEq, Eq)]
enum RawCheck {
    Match,
    RetryAlternate,
    Changed,
}
fn classify_raw_check(
    read: &RawExpectedRead,
    fallback: bool,
    result: Option<(usize, &[u8])>,
) -> RawCheck {
    if let Some((length, response)) = result {
        if length == read.expected.len() && response == read.expected {
            return RawCheck::Match;
        }
        if read.fallback_index.is_some() && length == 3 && response.len() == 3 {
            let value = u32::from_le_bytes([response[0], response[1], response[2], 0]);
            if (1..=0x7f_ffff).contains(&value) {
                return RawCheck::Changed;
            }
        }
    }
    if !fallback && read.fallback_index.is_some() {
        RawCheck::RetryAlternate
    } else {
        RawCheck::Changed
    }
}

struct Revalidation {
    deadline: Instant,
    next: usize,
    fallback: bool,
}

impl Revalidation {
    fn begin(existing: bool, now: Instant) -> Result<Self, Error> {
        if existing {
            return Err(Error::Transfer(
                "AudioControl status failed again during revalidation".into(),
            ));
        }
        Ok(Self {
            deadline: now + VERIFICATION_BUDGET,
            next: 0,
            fallback: false,
        })
    }
    fn complete_read(&mut self, total: usize) -> bool {
        self.next = self.next.saturating_add(1);
        self.fallback = false;
        self.next >= total
    }
}

/// The gap a `QUIRK_FLAG_CTL_MSG_DELAY*` device needs after every class
/// request (`references/linux/sound/usb/quirks.c:2221-2236`,
/// `snd_usb_ctl_msg_quirk`, run after each `snd_usb_ctl_msg` at
/// `helper.c:101`: 20 ms, 1 ms or 5 ms after a class request, failed ones
/// included) (LIFE2-3).
///
/// The monitor runs on the USB event owner, whose bus queue is 16 ms deep
/// (`iso_packet_scheduler::DEFAULT_BUS_QUEUE_MS`), so it cannot sleep 20 ms
/// the way Linux's process context does. It keeps the same spacing without
/// blocking: on a delay row it sends at most one status request per poll,
/// none before the gap after the previous reply has passed, and the
/// verification budget grows by one gap per request sent.
///
/// A stream's pacer shares the device's [`ClassGap`] with the blocking
/// control paths, among them the volume re-read a Feature Unit change notice
/// starts (VOL-10), so the gap holds between their requests and the
/// monitor's too.
#[derive(Debug)]
struct ClassPacer {
    delay: Duration,
    next: Option<Instant>,
    shared: Option<Arc<ClassGap>>,
}

impl ClassPacer {
    /// A pacer of its own requests only.
    fn new(delay: Duration) -> Self {
        Self {
            delay,
            next: None,
            shared: None,
        }
    }
    /// A stream's pacer: its gap is also kept against the same device's
    /// other class requests, through the record of the session that owns
    /// it (`class_gap::device_class_gap`), never another device's.
    fn device(delay: Duration) -> Self {
        if delay.is_zero() {
            return Self::new(delay);
        }
        Self::shared_with(delay, device_class_gap())
    }
    fn shared_with(delay: Duration, gap: Arc<ClassGap>) -> Self {
        Self {
            shared: (!delay.is_zero()).then_some(gap),
            ..Self::new(delay)
        }
    }
    fn paced(&self) -> bool {
        !self.delay.is_zero()
    }
    /// Whether a class request may go out at `now`. On a shared pacer `true`
    /// also claims the device's turn, which [`Self::sent`] releases: every
    /// caller sends exactly one request after a `true`.
    fn ready(&self, now: Instant) -> bool {
        let own = self.next.map_or(true, |next| now >= next);
        match &self.shared {
            Some(gap) if own => gap.monitor_claim(now),
            Some(gap) => {
                // The monitor has a request to send: no blocking request
                // takes the turn from it when its own gap ends.
                gap.monitor_wait(now);
                false
            }
            None => own,
        }
    }
    /// Record that a class request completed at `at`, successfully or not.
    fn sent(&mut self, at: Instant) {
        if self.paced() {
            self.next = Some(at + self.delay);
        }
        if let Some(gap) = &self.shared {
            gap.monitor_release(at, self.delay);
        }
    }
    /// Wait out the gap before a request that must go out now (arming,
    /// before the endpoint's first data submission), and claim the turn.
    fn wait(&self) {
        if let Some(remaining) = self
            .next
            .and_then(|next| next.checked_duration_since(Instant::now()))
        {
            std::thread::sleep(remaining);
        }
        if let Some(gap) = &self.shared {
            while !gap.monitor_claim(Instant::now()) {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }
}

/// A status interrupt on a delay row, checked one request per poll
/// ([`ClassPacer`]). The check is a pure function of the packet and the
/// replies, so each poll replays it from the start with the replies already
/// received and sends only the next request.
struct PacedNotification {
    packet: Vec<u8>,
    replies: Vec<Result<(usize, Vec<u8>), Error>>,
    started: Instant,
}

struct EndpointStatus {
    control: u8,
    disabled: bool,
    capture_only: bool,
    endpoint: u8,
    slot: InterruptTransferSlot,
    reads: Vec<ExpectedRead>,
    faults: Vec<EndpointFault>,
    uac1: Option<Uac1Status>,
    uac1_reads: Vec<RawExpectedRead>,
    revalidation: Option<Revalidation>,
    paced: Option<PacedNotification>,
}

pub(super) struct AudioStatus {
    endpoints: Vec<EndpointStatus>,
    fault_capture_control: Option<u8>,
    /// VOL-10: (AudioControl interface, unit) of each Feature Unit change
    /// notice since the last `take_control_notifications`.
    control_notifications: Vec<(u8, u8)>,
    pacer: ClassPacer,
}

/// VOL-10 of the 2026-11-28 grounding review: the (interface, entity) of each
/// UAC2/UAC3 interrupt message that says a Feature Unit's mute (CS 0x01) or
/// volume (CS 0x02) changed (bAttribute CUR). ALSA drops vendor and endpoint
/// messages (bInfo D0, D1; mixer.c:3787-3794), then invalidates the cached
/// value of the unit's controls and notifies them (mixer.c:3737-3785,
/// snd_usb_mixer_interrupt_v2). Every channel counts. A trailing partial
/// record is ignored, as ALSA's loop does.
fn feature_unit_notifications(packet: &[u8]) -> Vec<(u8, u8)> {
    packet
        .chunks_exact(6)
        .filter(|record| {
            record[0] & 0x03 == 0
                && record[1] == CURRENT_ATTRIBUTE
                && matches!(record[3], 0x01 | 0x02)
                && record[5] != 0
        })
        .map(|record| (record[4], record[5]))
        .collect()
}

/// Whether an AudioStreaming alternate is one of a `protocol` status target,
/// with its protocol byte read as the open reads it: DESC-12 plays an unknown
/// byte as UAC1 (`references/linux/sound/usb/stream.c:1178-1184`).
fn is_status_streaming_alt(class: u8, subclass: u8, raw_protocol: u8, protocol: u8) -> bool {
    class == 1 && subclass == 2 && super::scan::alsa_as_protocol(raw_protocol) == protocol
}

/// Whether an AudioControl alternate serves a `protocol` status target, with
/// its protocol byte read as Linux's mixer reads it: an unknown byte is UAC1
/// (`references/linux/sound/usb/mixer.c:3916-3926`, "case UAC_VERSION_1:
/// default:"), and the mixer's status interrupt is parsed by that protocol
/// (mixer.c:3813-3828).
fn is_status_control_alt(class: u8, subclass: u8, raw_protocol: u8, protocol: u8) -> bool {
    class == 1 && subclass == 1 && super::scan::alsa_ac_protocol(raw_protocol) == protocol
}

fn capture_only_scope<'a>(
    targets: impl Iterator<Item = &'a StreamStatusTarget>,
    control: u8,
) -> bool {
    let targets: Vec<_> = targets.filter(|target| target.control == control).collect();
    !targets.is_empty()
        && targets.iter().all(|target| {
            !target.data_endpoints.is_empty()
                && target
                    .data_endpoints
                    .iter()
                    .all(|(_, _, address)| address & 0x80 != 0)
        })
}

impl AudioStatus {
    pub(super) fn is_active(&self) -> bool {
        !self.endpoints.is_empty()
    }

    pub(super) fn start(
        claimed: &ClaimedHandle,
        targets: &[StreamStatusTarget],
    ) -> Result<Self, Error> {
        let targets: Vec<_> = targets
            .iter()
            .filter(|target| matches!(target.protocol, 0 | 0x20 | 0x30))
            .collect();
        if targets.is_empty() {
            return Ok(Self {
                endpoints: Vec::new(),
                fault_capture_control: None,
                control_notifications: Vec::new(),
                pacer: ClassPacer::device(Duration::ZERO),
            });
        }
        let config = claimed
            .handle
            .device()
            .active_config_descriptor()
            .map_err(descriptor_error)?;
        let mut endpoints = Vec::new();
        let mut owners = HashSet::new();
        let mut addresses = HashSet::new();
        let mut watched_data = HashSet::new();
        for target in &targets {
            if !owners.insert(target.control)
                || !claimed.claimed_interfaces.contains(&target.control)
            {
                continue;
            }
            let Some(owner) = config
                .interfaces()
                .find(|interface| interface.number() == target.control)
            else {
                continue;
            };
            let Some(ac) = owner.descriptors().find(|descriptor| {
                descriptor.setting_number() == 0
                    && is_status_control_alt(
                        descriptor.class_code(),
                        descriptor.sub_class_code(),
                        descriptor.protocol_code(),
                        target.protocol,
                    )
            }) else {
                continue;
            };
            // Unknown or mixed directions remain shared. A control endpoint
            // exclusively serving capture does not degrade playback proof.
            let capture_only = capture_only_scope(targets.iter().copied(), target.control);
            let mut status_endpoints = ac.endpoint_descriptors().filter(|endpoint| {
                endpoint.direction() == Direction::In
                    && endpoint.transfer_type() == TransferType::Interrupt
            });
            let Some(endpoint) = status_endpoints.next() else {
                continue;
            };
            if target.protocol == 0 {
                // UAC1 notifications are two-byte status words, with their own
                // originator semantics and GET_STAT/GET_CUR request formats.
                // Optional or ambiguous descriptors leave this owner unwatched.
                if owner
                    .descriptors()
                    .filter(|d| d.setting_number() == 0)
                    .count()
                    != 1
                    || status_endpoints.next().is_some()
                    || !(2..=1024).contains(&endpoint.max_packet_size())
                    || endpoint.interval() == 0
                    || !valid_endpoint_address(endpoint.address())
                {
                    continue;
                }
                // Resolve aliases before arming any slot, including aliases
                // owned by an AC target encountered later in this loop.
                let aliases_control = config.interfaces().any(|interface| {
                    interface.number() != target.control
                        && interface.descriptors().any(|descriptor| {
                            descriptor.class_code() == 1
                                && descriptor.sub_class_code() == 1
                                && descriptor.setting_number() == 0
                                && descriptor.endpoint_descriptors().any(|ep| {
                                    ep.transfer_type() == TransferType::Interrupt
                                        && ep.direction() == Direction::In
                                        && ep.address() == endpoint.address()
                                })
                        })
                });
                let aliases_stream = targets.iter().any(|other| {
                    other.streaming.iter().any(|&(interface, alternate)| {
                        config.interfaces().any(|candidate| {
                            candidate.number() == interface
                                && candidate.descriptors().any(|descriptor| {
                                    descriptor.setting_number() == alternate
                                        && descriptor
                                            .endpoint_descriptors()
                                            .any(|ep| ep.address() == endpoint.address())
                                })
                        })
                    })
                });
                if aliases_control || aliases_stream {
                    continue;
                }
                let watches = (|| {
                    let mut watches = Vec::new();
                    let mut selected = HashSet::new();
                    for other in targets
                        .iter()
                        .filter(|other| other.control == target.control)
                    {
                        if other.protocol != 0 {
                            return None;
                        }
                        let (rate, terminal) = other.uac1_stream?;
                        for &(interface, alternate, address) in &other.data_endpoints {
                            if !claimed.claimed_interfaces.contains(&interface)
                                || !selected.insert((interface, alternate, address))
                            {
                                return None;
                            }
                            let streaming =
                                config.interfaces().find(|i| i.number() == interface)?;
                            let mut descriptors = streaming
                                .descriptors()
                                .filter(|d| d.setting_number() == alternate);
                            let descriptor = descriptors.next()?;
                            if descriptors.next().is_some()
                                || !is_status_streaming_alt(
                                    descriptor.class_code(),
                                    descriptor.sub_class_code(),
                                    descriptor.protocol_code(),
                                    0,
                                )
                            {
                                return None;
                            }
                            let mut inventory = Vec::new();
                            let mut data = None;
                            for ep in descriptor.endpoint_descriptors() {
                                if !valid_endpoint_address(ep.address())
                                    || ep.transfer_type() != TransferType::Isochronous
                                    || inventory.contains(&ep.address())
                                {
                                    return None;
                                }
                                inventory.push(ep.address());
                                if ep.address() == address {
                                    if !matches!(
                                        ep.usage_type(),
                                        UsageType::Data | UsageType::FeedbackData
                                    ) {
                                        return None;
                                    }
                                    data = Some(ep);
                                }
                            }
                            let data = data?;
                            watches.push(StreamWatch {
                                interface,
                                alternate,
                                endpoint: address,
                                rate: rate.filter(|_| {
                                    uac1_sampling_frequency(data.extra().unwrap_or(&[]))
                                }),
                                terminal,
                                endpoints: inventory,
                            });
                        }
                    }
                    Some(watches)
                })();
                let Some(watches) = watches else { continue };
                let mut uac1_reads = Vec::new();
                for watch in &watches {
                    uac1_reads.push(RawExpectedRead {
                        request_type: 0x81,
                        request: 0x0a,
                        value: 0,
                        index: u16::from(watch.interface),
                        expected: vec![watch.alternate],
                        fallback_index: None,
                    });
                    if let Some(rate) = watch.rate {
                        uac1_reads.push(RawExpectedRead {
                            request_type: 0xa2,
                            request: 0x81,
                            value: 0x0100,
                            index: u16::from(watch.endpoint),
                            expected: rate.to_le_bytes()[..3].to_vec(),
                            fallback_index: (watch.interface != 0).then_some(
                                u16::from(watch.endpoint) | u16::from(watch.interface) << 8,
                            ),
                        });
                    }
                }
                let Some(status) = Uac1Status::new(target.control, ac.extra(), watches) else {
                    continue;
                };
                if addresses.contains(&endpoint.address()) {
                    continue;
                }
                addresses.insert(endpoint.address());
                let mut slot = InterruptTransferSlot::new(usize::from(endpoint.max_packet_size()))
                    .map_err(Error::Transfer)?;
                slot.retain_owner(claimed.transfer_owner());
                endpoints.push(EndpointStatus {
                    control: target.control,
                    disabled: false,
                    capture_only,
                    endpoint: endpoint.address(),
                    slot,
                    reads: Vec::new(),
                    faults: Vec::new(),
                    uac1: Some(status),
                    uac1_reads,
                    revalidation: None,
                    paced: None,
                });
                continue;
            }
            let mut reads = Vec::new();
            let mut faults = Vec::new();
            let mut fault_advertisements = HashMap::new();
            for target in targets
                .iter()
                .filter(|other| other.control == target.control)
            {
                if target.protocol != super::scan::alsa_ac_protocol(ac.protocol_code()) {
                    return Err(Error::Control(
                        "Conflicting AudioControl status protocols".into(),
                    ));
                }
                for read in &target.reads {
                    add_read(&mut reads, read.clone())?;
                }
                for &(interface, alternate) in &target.streaming {
                    let streaming = config
                        .interfaces()
                        .find(|candidate| candidate.number() == interface)
                        .ok_or_else(|| {
                            Error::Control("Status target streaming interface disappeared".into())
                        })?;
                    let descriptor = streaming
                        .descriptors()
                        .find(|descriptor| descriptor.setting_number() == alternate)
                        .ok_or_else(|| {
                            Error::Control("Status target streaming alternate disappeared".into())
                        })?;
                    if !is_status_streaming_alt(
                        descriptor.class_code(),
                        descriptor.sub_class_code(),
                        descriptor.protocol_code(),
                        target.protocol,
                    ) || !claimed.claimed_interfaces.contains(&interface)
                    {
                        return Err(Error::Control(
                            "Invalid audio status streaming target".into(),
                        ));
                    }
                    // A reserved bmControls pair is ignored, not fatal: the
                    // control is optional and Linux never reads it
                    // (`alternate_controls::live_availability`).
                    let controls = advisory_controls(
                        target.protocol,
                        descriptor.extra(),
                        interface,
                        alternate,
                    );
                    for &(_, _, address) in target
                        .data_endpoints
                        .iter()
                        .filter(|&&(i, a, _)| i == interface && a == alternate)
                    {
                        if !valid_endpoint_address(address) {
                            return Err(Error::Control(
                                "Invalid audio status data endpoint address".into(),
                            ));
                        }
                        let mut matches = descriptor
                            .endpoint_descriptors()
                            .filter(|ep| ep.address() == address);
                        let data = matches.next().ok_or_else(|| {
                            Error::Control("Audio status data endpoint disappeared".into())
                        })?;
                        if matches.next().is_some()
                            || data.transfer_type() != TransferType::Isochronous
                            || !matches!(
                                data.usage_type(),
                                UsageType::Data | UsageType::FeedbackData
                            )
                        {
                            return Err(Error::Control(
                                "Invalid audio status data endpoint target".into(),
                            ));
                        }
                        let selectors =
                            endpoint_fault_controls(target.protocol, data.extra().unwrap_or(&[]))
                                .map_err(Error::Control)?;
                        if let Some(previous) =
                            fault_advertisements.insert(address, selectors.clone())
                        {
                            if previous != selectors {
                                return Err(Error::Control(
                                    "Contradictory audio endpoint fault advertisements".into(),
                                ));
                            }
                        }
                        for selector in selectors {
                            let address = Address {
                                recipient: Recipient::Endpoint,
                                interface: address,
                                entity: 0,
                                selector,
                            };
                            if !faults
                                .iter()
                                .any(|fault: &EndpointFault| fault.address == address)
                            {
                                faults.push(EndpointFault {
                                    address,
                                    armed: false,
                                });
                            }
                        }
                    }
                    if controls.active {
                        add_read(
                            &mut reads,
                            ExpectedRead::active_alternate(interface, alternate),
                        )?;
                    }
                }
            }
            if reads.is_empty() && faults.is_empty() {
                continue;
            }
            if status_endpoints.next().is_some() || endpoint.max_packet_size() < 6 {
                return Err(Error::Control(format!(
                    "Invalid AudioControl status endpoint on interface {}",
                    target.control
                )));
            }
            if !addresses.insert(endpoint.address()) {
                return Err(Error::Control(format!(
                    "AudioControl status endpoint {:#04x} is shared by multiple watched interfaces",
                    endpoint.address()
                )));
            }
            for &address in fault_advertisements.keys() {
                if !watched_data.insert(address) {
                    return Err(Error::Control(
                        "Audio status data endpoint has multiple AudioControl owners".into(),
                    ));
                }
            }
            let mut slot = InterruptTransferSlot::new(usize::from(endpoint.max_packet_size()))
                .map_err(Error::Transfer)?;
            slot.retain_owner(claimed.transfer_owner());
            endpoints.push(EndpointStatus {
                control: target.control,
                disabled: false,
                capture_only,
                endpoint: endpoint.address(),
                slot,
                reads,
                faults,
                uac1: None,
                uac1_reads: Vec::new(),
                revalidation: None,
                paced: None,
            });
        }
        // Resolve contradictory targets before arming any endpoint.
        for endpoint in &mut endpoints {
            endpoint.slot.submit(&claimed.handle, endpoint.endpoint)?;
        }
        Ok(Self {
            endpoints,
            fault_capture_control: None,
            control_notifications: Vec::new(),
            pacer: ClassPacer::device(Duration::from_micros(
                crate::settings::settings().control_delay_us(),
            )),
        })
    }

    /// VOL-10: the Feature Unit change notices seen since the last call.
    pub(super) fn take_control_notifications(&mut self) -> Vec<(u8, u8)> {
        std::mem::take(&mut self.control_notifications)
    }

    /// Clear pre-stream sticky state immediately before this endpoint's first data submission.
    pub(super) fn arm_endpoint(
        &mut self,
        claimed: &ClaimedHandle,
        address: u8,
    ) -> Result<(), Error> {
        let mut deadline = Instant::now() + VERIFICATION_BUDGET;
        for endpoint in &mut self.endpoints {
            for fault in &mut endpoint.faults {
                if fault.address.interface == address && !fault.armed {
                    // LIFE2-3: before this endpoint's first data submission a
                    // delay row's gap (quirks.c:2221-2236) is waited out, and
                    // the budget grows by it.
                    self.pacer.wait();
                    // Reading clears the sticky flag. A valid old true value is intentionally ignored.
                    let result = read_fault(claimed, fault.address, deadline);
                    self.pacer.sent(Instant::now());
                    deadline += self.pacer.delay;
                    result?;
                    fault.armed = true;
                }
            }
        }
        Ok(())
    }

    /// Used only after admission proved the capture AC function is separate.
    /// Keep the submitted interrupt owned until its callback or pair teardown.
    pub(super) fn disable_capture_control(&mut self, control: u8) {
        for endpoint in &mut self.endpoints {
            if endpoint.control == control {
                endpoint.disabled = true;
                endpoint.revalidation = None;
                endpoint.paced = None;
            }
        }
    }

    pub(super) fn is_revalidating(&self) -> bool {
        self.endpoints
            .iter()
            .any(|endpoint| endpoint.revalidation.is_some())
    }

    pub(super) fn is_degraded(&self) -> bool {
        self.endpoints
            .iter()
            .any(|endpoint| !endpoint.capture_only && endpoint.revalidation.is_some())
    }

    pub(super) fn capture_fault_control(&self) -> Option<u8> {
        self.fault_capture_control
    }

    pub(super) fn poll(&mut self, claimed: &ClaimedHandle) -> Result<(), Error> {
        let result = self.poll_inner(claimed);
        if result.is_ok() {
            self.fault_capture_control = None;
        }
        result
    }

    fn poll_inner(&mut self, claimed: &ClaimedHandle) -> Result<(), Error> {
        let mut revalidation_attempted = false;
        for endpoint in &mut self.endpoints {
            self.fault_capture_control = endpoint.capture_only.then_some(endpoint.control);
            if endpoint.disabled {
                if let Some((status, _)) = endpoint.slot.take_completion() {
                    if status == LIBUSB_TRANSFER_NO_DEVICE {
                        return Err(Error::DeviceLost);
                    }
                }
                continue;
            }
            if endpoint
                .revalidation
                .as_ref()
                .is_some_and(|r| Instant::now() >= r.deadline)
            {
                return Err(verification_expired());
            }
            if let Some((status, bytes)) = endpoint.slot.take_completion() {
                if status == LIBUSB_TRANSFER_NO_DEVICE {
                    return Err(Error::DeviceLost);
                }
                if status == LIBUSB_TRANSFER_COMPLETED {
                    // VOL-10: a knob or button on the DAC; the stream's
                    // proofs below are not affected by it. Kept once per
                    // unit until taken, so a stream that never takes them
                    // (capture) holds a bounded list.
                    let notified: Vec<(u8, u8)> = if endpoint.uac1.is_some() {
                        let control = endpoint.control;
                        super::uac1_status::uac1_entity_notifications(bytes)
                            .into_iter()
                            .map(|unit| (control, unit))
                            .collect()
                    } else {
                        feature_unit_notifications(bytes)
                    };
                    for unit in notified {
                        if !self.control_notifications.contains(&unit) {
                            self.control_notifications.push(unit);
                        }
                    }
                }
                if status != LIBUSB_TRANSFER_COMPLETED {
                    let recovery =
                        Revalidation::begin(endpoint.revalidation.is_some(), Instant::now())?;
                    // Rearm exactly once; the deadline includes that attempt.
                    endpoint.slot.submit(&claimed.handle, endpoint.endpoint)?;
                    endpoint.revalidation = Some(recovery);
                    log_warn!(
                        "[USB] AudioControl status monitor degraded on {:#04x}; revalidating",
                        endpoint.endpoint
                    );
                } else if endpoint.revalidation.is_some() {
                    // A notification can invalidate any check already performed.
                    // Restart the proof without extending its original deadline.
                    let recovery = endpoint.revalidation.as_mut().expect("checked");
                    recovery.next = 0;
                    recovery.fallback = false;
                    endpoint.slot.submit(&claimed.handle, endpoint.endpoint)?;
                } else if self.pacer.paced() {
                    // LIFE2-3: a delay row checks the packet over several
                    // polls; the interrupt is rearmed once the check is done.
                    endpoint.paced = Some(PacedNotification {
                        packet: bytes.to_vec(),
                        replies: Vec::new(),
                        started: Instant::now(),
                    });
                } else {
                    let deadline = Instant::now() + VERIFICATION_BUDGET;
                    check_notification(
                        endpoint.uac1.as_ref(),
                        &endpoint.reads,
                        &endpoint.faults,
                        bytes,
                        &mut |request_type, request, value, index, length| {
                            raw_read_control(
                                claimed,
                                request_type,
                                request,
                                value,
                                index,
                                length,
                                deadline,
                            )
                        },
                    )?;
                    endpoint.slot.submit(&claimed.handle, endpoint.endpoint)?;
                }
            }
            if let Some(paced) = endpoint.paced.as_mut() {
                let (uac1, reads, faults) = (&endpoint.uac1, &endpoint.reads, &endpoint.faults);
                let outcome = poll_paced(
                    paced,
                    &mut self.pacer,
                    Instant::now(),
                    |packet, request| {
                        check_notification(uac1.as_ref(), reads, faults, packet, request)
                    },
                    |request_type, request, value, index, length, deadline| {
                        raw_read_control(
                            claimed,
                            request_type,
                            request,
                            value,
                            index,
                            length,
                            deadline,
                        )
                    },
                );
                if let Some(outcome) = outcome {
                    endpoint.paced = None;
                    outcome?;
                    endpoint.slot.submit(&claimed.handle, endpoint.endpoint)?;
                }
                continue;
            }
            let Some(recovery) = endpoint.revalidation.as_ref() else {
                continue;
            };
            if revalidation_attempted {
                continue;
            }
            let deadline = recovery.deadline;
            let index = recovery.next;
            let raw_count = endpoint.uac1_reads.len();
            let read_count = endpoint.reads.len();
            let armed_faults: Vec<_> = endpoint.faults.iter().filter(|fault| fault.armed).collect();
            let total = raw_count + read_count + armed_faults.len();
            // LIFE2-3: a delay row's gap after the previous class request
            // (quirks.c:2221-2236); this endpoint tries again next poll.
            if index < total && !self.pacer.ready(Instant::now()) {
                continue;
            }
            // Each request gets the budget plus the gap it waited.
            let pacer = &mut self.pacer;
            let mut paced_request = |revalidation: Option<&mut Revalidation>| {
                pacer.sent(Instant::now());
                if let Some(revalidation) = revalidation {
                    revalidation.deadline += pacer.delay;
                }
            };
            if index < raw_count {
                let read = &endpoint.uac1_reads[index];
                let using_fallback = recovery.fallback;
                let request_index = if using_fallback {
                    read.fallback_index.expect("fallback selected")
                } else {
                    read.index
                };
                let result = raw_read_control(
                    claimed,
                    read.request_type,
                    read.request,
                    read.value,
                    request_index,
                    read.expected.len(),
                    deadline,
                );
                revalidation_attempted = true;
                paced_request(endpoint.revalidation.as_mut());
                let observation = match &result {
                    Ok((length, response)) => Some((*length, response.as_slice())),
                    Err(Error::DeviceLost) => return Err(Error::DeviceLost),
                    Err(_) => None,
                };
                match classify_raw_check(read, using_fallback, observation) {
                    RawCheck::Match => (),
                    RawCheck::RetryAlternate => {
                        endpoint
                            .revalidation
                            .as_mut()
                            .expect("revalidation active")
                            .fallback = true;
                        continue;
                    }
                    RawCheck::Changed => {
                        return Err(Error::Control(
                            "AudioControl revalidation changed or returned invalid data".into(),
                        ))
                    }
                }
            } else if index < raw_count + read_count {
                let result = read_expected(claimed, &endpoint.reads[index - raw_count], deadline);
                paced_request(endpoint.revalidation.as_mut());
                result?;
                revalidation_attempted = true;
            } else if index < total {
                let fault = armed_faults[index - raw_count - read_count];
                let result = read_fault(claimed, fault.address, deadline);
                paced_request(endpoint.revalidation.as_mut());
                if result? {
                    return Err(Error::Transfer(format!(
                        "Confirmed audio endpoint {:#04x} fault",
                        fault.address.interface
                    )));
                }
                revalidation_attempted = true;
            }
            let complete = if index < total {
                endpoint
                    .revalidation
                    .as_mut()
                    .expect("revalidation active")
                    .complete_read(total)
            } else {
                true
            };
            if complete {
                endpoint.revalidation = None;
                log_info!(
                    "[USB] AudioControl status monitor revalidated on {:#04x}",
                    endpoint.endpoint
                );
            }
        }
        Ok(())
    }
}

fn triggered_reads(reads: &[ExpectedRead], packet: &[u8]) -> Vec<usize> {
    if packet.len() % 6 != 0 {
        return Vec::new();
    }
    let addresses: HashSet<_> = packet
        .chunks_exact(6)
        .filter_map(Address::notification)
        .collect();
    reads
        .iter()
        .enumerate()
        .filter_map(|(index, read)| {
            addresses
                .iter()
                .any(|address| read.triggered_by(*address))
                .then_some(index)
        })
        .collect()
}

fn descriptor_error(error: rusb::Error) -> Error {
    if error == rusb::Error::NoDevice {
        Error::DeviceLost
    } else {
        Error::Control(format!("Audio status descriptors: {error}"))
    }
}

/// The reads a status interrupt `packet` names, each checked against what
/// this stream set up (`check_expected`).
fn notified_reads(
    reads: &[ExpectedRead],
    packet: &[u8],
    mut read: impl FnMut(&ExpectedRead) -> Result<(usize, Vec<u8>), Error>,
) -> Result<(), Error> {
    for index in triggered_reads(reads, packet) {
        check_expected(&reads[index], read(&reads[index]))?;
    }
    Ok(())
}

/// A class request: request type, request, value, index and length, answered
/// with the reply length and data.
type ClassRequest<'a> = dyn FnMut(u8, u8, u16, u16, usize) -> Result<(usize, Vec<u8>), Error> + 'a;

/// Everything a status interrupt `packet` asks to be checked: the UAC1
/// GET_STAT and route reads, or the UAC2/ADC3 expected reads and endpoint
/// faults, each sent through `request` in a fixed order.
fn check_notification(
    uac1: Option<&Uac1Status>,
    reads: &[ExpectedRead],
    faults: &[EndpointFault],
    packet: &[u8],
    request: &mut ClassRequest<'_>,
) -> Result<(), Error> {
    if let Some(status) = uac1 {
        return status.poll(packet, |request_type, code, value, index, length| {
            request(request_type, code, value, index, length).map(|(_, response)| response)
        });
    }
    notified_reads(reads, packet, |read| {
        let address = read.address;
        request(
            address.request_type(),
            CURRENT_ATTRIBUTE,
            u16::from(address.selector) << 8,
            address.index(),
            read.expected.len(),
        )
    })?;
    for index in triggered_faults(faults, packet) {
        let address = faults[index].address;
        let reply = request(
            address.request_type(),
            CURRENT_ATTRIBUTE,
            u16::from(address.selector) << 8,
            address.index(),
            1,
        );
        if fault_reply(reply)? {
            let name = if address.selector == 2 {
                "overrun"
            } else {
                "underrun"
            };
            return Err(Error::Transfer(format!(
                "Confirmed audio endpoint {:#04x} {name}",
                address.interface
            )));
        }
    }
    Ok(())
}

/// One poll of a paced status check (LIFE2-3, [`ClassPacer`]). `check` runs
/// the whole check from the start; replies already received are replayed,
/// and at most one new request goes out through `send`, only once the
/// pacer's gap has passed, with a deadline of the budget plus one gap per
/// request sent before it. Returns `None` while the check needs another
/// poll, and its outcome once it has every reply it asks for.
fn poll_paced(
    paced: &mut PacedNotification,
    pacer: &mut ClassPacer,
    now: Instant,
    check: impl FnOnce(&[u8], &mut ClassRequest<'_>) -> Result<(), Error>,
    mut send: impl FnMut(u8, u8, u16, u16, usize, Instant) -> Result<(usize, Vec<u8>), Error>,
) -> Option<Result<(), Error>> {
    let PacedNotification {
        packet,
        replies,
        started,
    } = paced;
    let mut cursor = 0;
    let mut sent = false;
    let mut deferred = false;
    let outcome = check(packet, &mut |request_type,
                                      request,
                                      value,
                                      index,
                                      length| {
        if let Some(reply) = replies.get(cursor) {
            cursor += 1;
            return reply.clone();
        }
        if sent || !pacer.ready(now) {
            deferred = true;
            // Every check returns a gone device at once, with no log and
            // no fallback, so this unwinds the replay. It is discarded.
            return Err(Error::DeviceLost);
        }
        let gaps = u32::try_from(replies.len()).unwrap_or(u32::MAX);
        let deadline = *started + VERIFICATION_BUDGET + pacer.delay.saturating_mul(gaps);
        let reply = send(request_type, request, value, index, length, deadline);
        pacer.sent(Instant::now());
        sent = true;
        replies.push(reply.clone());
        cursor += 1;
        reply
    });
    (!deferred).then_some(outcome)
}

fn fault_reply(reply: Result<(usize, Vec<u8>), Error>) -> Result<bool, Error> {
    let (length, response) = reply?;
    if length != 1 {
        return Err(Error::Control(
            "Invalid audio endpoint fault CUR length".into(),
        ));
    }
    parse_fault(&response)
}

fn read_expected(
    claimed: &ClaimedHandle,
    read: &ExpectedRead,
    deadline: Instant,
) -> Result<(), Error> {
    check_expected(
        read,
        read_control(claimed, read.address, read.expected.len(), deadline),
    )
}

/// Whether a status read still says what this stream set up. A strict read
/// fails on anything but the exact value. An advisory read fails only on a
/// well-formed reply (exactly the expected length) with another value; a
/// failed transfer or a short reply is logged as no information. A gone
/// device is an error either way.
fn check_expected(
    read: &ExpectedRead,
    reply: Result<(usize, Vec<u8>), Error>,
) -> Result<(), Error> {
    let reply = match reply {
        Err(Error::DeviceLost) => return Err(Error::DeviceLost),
        Ok((length, _)) if read.advisory && length != read.expected.len() => {
            Err(format!("{length}-byte reply"))
        }
        Err(error) if read.advisory => Err(error.to_string()),
        other => Ok(other?),
    };
    let (result, response) = match reply {
        Ok(reply) => reply,
        Err(reason) => {
            log_warn!(
                "[USB] Active Alternate Setting of interface {} unavailable after a status interrupt ({reason}); streaming continues",
                read.address.interface
            );
            return Ok(());
        }
    };
    if result != read.expected.len() || response[..read.expected.len()] != read.expected {
        return Err(Error::Control(format!(
            "Audio status changed or invalid readback for {:?}: expected {:?}, received {:?}",
            read.address,
            read.expected,
            &response[..result.min(response.len())]
        )));
    }
    Ok(())
}

fn read_control(
    claimed: &ClaimedHandle,
    address: Address,
    length: usize,
    deadline: Instant,
) -> Result<(usize, Vec<u8>), Error> {
    raw_read_control(
        claimed,
        address.request_type(),
        CURRENT_ATTRIBUTE,
        u16::from(address.selector) << 8,
        address.index(),
        length,
        deadline,
    )
}

fn raw_read_control(
    claimed: &ClaimedHandle,
    request_type: u8,
    request: u8,
    value: u16,
    index: u16,
    length: usize,
    deadline: Instant,
) -> Result<(usize, Vec<u8>), Error> {
    let remaining = deadline
        .checked_duration_since(Instant::now())
        .filter(|remaining| !remaining.is_zero())
        .ok_or_else(verification_expired)?;
    // usbfs takes integer milliseconds: a positive sub-millisecond remainder
    // must round up instead of becoming an unbounded zero-timeout request.
    let timeout_ms = remaining.as_nanos().div_ceil(1_000_000) as u32;
    let mut response = vec![0; length];
    let transfer = UsbfsControlTransfer {
        request_type,
        request,
        value,
        index,
        length: response.len() as u16,
        timeout_ms,
        data: response.as_mut_ptr().cast(),
    };
    // Use the owning usbfs fd: synchronous control I/O must not become a second
    // consumer of libusb's isochronous completion queue.
    let result = source_control(claimed.device_fd, Some(&claimed.handle), &transfer);
    let result = result.map_err(|error| {
        if matches!(
            error.raw_os_error(),
            Some(libc::ENODEV) | Some(libc::ESHUTDOWN)
        ) {
            return Error::DeviceLost;
        }
        Error::Control(format!(
            "Audio status read ({request_type:#04x}, {request:#04x}, {value:#06x}, {index:#06x}): {error}"
        ))
    })?;
    if Instant::now() >= deadline {
        return Err(verification_expired());
    }
    response.truncate((result as usize).min(response.len()));
    Ok((result as usize, response))
}

fn parse_fault(response: &[u8]) -> Result<bool, Error> {
    match response {
        [0] => Ok(false),
        [1] => Ok(true),
        _ => Err(Error::Control(
            "Audio endpoint fault CUR must be exactly one byte containing 0 or 1".into(),
        )),
    }
}

fn read_fault(claimed: &ClaimedHandle, address: Address, deadline: Instant) -> Result<bool, Error> {
    fault_reply(read_control(claimed, address, 1, deadline))
}

// UAC1 EP_GENERAL is exactly seven bytes. Duplicate advertisements,
// including identical copies, do not establish a unique endpoint control.
fn uac1_sampling_frequency(extra: &[u8]) -> bool {
    let mut remaining = extra;
    let mut advertised = None;
    while !remaining.is_empty() {
        let length = usize::from(remaining[0]);
        if length < 2 || length > remaining.len() {
            return false;
        }
        let descriptor = &remaining[..length];
        if descriptor[1] == 0x25 && descriptor.get(2) == Some(&1) {
            if advertised.is_some() || length != 7 {
                return false;
            }
            if descriptor[3] & !0x83 != 0 || descriptor[4] > 2 {
                return false;
            }
            advertised = Some(descriptor[3] & 1 != 0);
        }
        remaining = &remaining[length..];
    }
    advertised == Some(true)
}

fn valid_endpoint_address(address: u8) -> bool {
    address & 0x70 == 0 && address & 0x0f != 0
}

fn triggered_faults(faults: &[EndpointFault], packet: &[u8]) -> Vec<usize> {
    if !faults.iter().any(|fault| fault.armed) {
        return Vec::new();
    }
    if packet.len() % 6 != 0 {
        return Vec::new();
    }
    let addresses: HashSet<_> = packet
        .chunks_exact(6)
        .filter_map(Address::notification)
        .collect();
    faults
        .iter()
        .enumerate()
        .filter_map(|(index, fault)| {
            (fault.armed && addresses.contains(&fault.address)).then_some(index)
        })
        .collect()
}

/// EP_GENERAL: fault selectors 2 and 3 occupy the second and third two-bit fields.
fn endpoint_fault_controls(protocol: u8, extra: &[u8]) -> Result<Vec<u8>, String> {
    let length = match protocol {
        0x20 => 8,
        0x30 => 10,
        _ => return Ok(Vec::new()),
    };
    let mut controls = None;
    for descriptor in DescriptorIter::new(extra) {
        if descriptor.len() != length || descriptor[1] != 0x25 || descriptor[2] != 1 {
            continue;
        }
        let bitmap = if protocol == 0x20 {
            u32::from(descriptor[4])
        } else {
            u32::from_le_bytes(descriptor[3..7].try_into().unwrap())
        };
        let mut selectors = Vec::new();
        for selector in [2, 3] {
            match (bitmap >> (2 * (selector - 1))) & 3 {
                0 => {}
                1 => selectors.push(selector as u8),
                _ => return Err("Audio endpoint fault control must be absent or read-only".into()),
            }
        }
        if let Some(previous) = &controls {
            if previous != &selectors {
                return Err("Contradictory standard EP_GENERAL fault advertisements".into());
            }
        }
        controls = Some(selectors);
    }
    Ok(controls.unwrap_or_default())
}

fn verification_expired() -> Error {
    Error::Control("Audio status verification exceeded its 50 ms poll budget".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock_resolution::{ClockHop, ClockHopKind};

    #[test]
    fn uac1_revalidation_retries_only_unusable_primary_readback() {
        let read = RawExpectedRead {
            request_type: 0xa2,
            request: 0x81,
            value: 0x100,
            index: 0x81,
            expected: vec![0x80, 0xbb, 0],
            fallback_index: Some(0x381),
        };
        assert_eq!(
            classify_raw_check(&read, false, None),
            RawCheck::RetryAlternate
        );
        assert_eq!(
            classify_raw_check(&read, false, Some((3, &[0, 0, 0]))),
            RawCheck::RetryAlternate
        );
        assert_eq!(
            classify_raw_check(&read, false, Some((3, &[0x44, 0xac, 0]))),
            RawCheck::Changed
        );
        assert_eq!(
            classify_raw_check(&read, true, Some((3, &[0x80, 0xbb, 0]))),
            RawCheck::Match
        );
        assert_eq!(classify_raw_check(&read, true, None), RawCheck::Changed);
    }

    #[test]
    fn status_recovery_requires_one_rearm_and_all_reads_before_health() {
        let now = Instant::now();
        let mut recovery = Revalidation::begin(false, now).unwrap();
        assert_eq!(recovery.deadline, now + VERIFICATION_BUDGET);
        assert!(Revalidation::begin(true, now + Duration::from_millis(1)).is_err());
        assert!(!recovery.complete_read(3));
        assert!(!recovery.complete_read(3));
        assert!(recovery.complete_read(3));
        assert_eq!(recovery.deadline, now + VERIFICATION_BUDGET);
    }

    #[test]
    fn capture_scope_requires_all_watches_to_be_capture() {
        let mut capture = StreamStatusTarget::new(0x20, 1, 2, 1, None);
        capture.add_data_endpoint(2, 1, 0x81);
        let mut playback = StreamStatusTarget::new(0x20, 1, 3, 1, None);
        playback.add_data_endpoint(3, 1, 0x01);
        let unknown = StreamStatusTarget::new(0x20, 1, 4, 1, None);
        assert!(capture_only_scope([&capture].into_iter(), 1));
        assert!(!capture_only_scope([&capture, &playback].into_iter(), 1));
        assert!(!capture_only_scope([&capture, &unknown].into_iter(), 1));
        assert!(!capture_only_scope([&capture].into_iter(), 9));
    }

    #[test]
    fn uac1_sampling_readback_needs_one_exact_advertisement() {
        let frequency = [7, 0x25, 1, 1, 0, 0, 0];
        assert!(uac1_sampling_frequency(&frequency));
        assert!(!uac1_sampling_frequency(&[]));
        assert!(!uac1_sampling_frequency(&[7, 0x25, 1, 0, 0, 0, 0]));
        assert!(!uac1_sampling_frequency(&[8, 0x25, 1, 1, 0, 0, 0, 0]));
        assert!(!uac1_sampling_frequency(&frequency.repeat(2)));
        let mut malformed = frequency.to_vec();
        malformed.push(0);
        assert!(!uac1_sampling_frequency(&malformed));
        assert!(!uac1_sampling_frequency(&frequency[..6]));
        assert!(!uac1_sampling_frequency(&[7, 0x25, 1, 5, 0, 0, 0]));
        assert!(!uac1_sampling_frequency(&[7, 0x25, 1, 1, 3, 0, 0]));
        assert!(uac1_sampling_frequency(&[7, 0x25, 1, 0x83, 2, 0, 0]));
        // UAC2 EP_GENERAL must never authorize a UAC1 sampling request.
        assert!(!uac1_sampling_frequency(&general_endpoint(0x20, 1)));
    }

    #[test]
    fn uac1_target_keeps_endpoint_rate_and_terminal_separate_from_clock_reads() {
        let target = StreamStatusTarget::uac1(2, 3, 1, 0x81, Some(48_000), Some(7));
        assert_eq!(target.protocol, 0);
        assert_eq!(target.control, 2);
        assert_eq!(target.streaming, vec![(3, 1)]);
        assert_eq!(target.data_endpoints, vec![(3, 1, 0x81)]);
        assert_eq!(target.uac1_stream, Some((Some(48_000), Some(7))));
        assert!(target.reads.is_empty());
    }

    fn general_endpoint(protocol: u8, bitmap: u32) -> Vec<u8> {
        let mut descriptor = vec![0; if protocol == 0x20 { 8 } else { 10 }];
        descriptor[0] = descriptor.len() as u8;
        descriptor[1] = 0x25;
        descriptor[2] = 1;
        if protocol == 0x20 {
            descriptor[4] = bitmap as u8;
        } else {
            descriptor[3..7].copy_from_slice(&bitmap.to_le_bytes());
        }
        descriptor
    }

    #[test]
    fn endpoint_fault_advertisements_are_exact_and_read_only() {
        for protocol in [0x20, 0x30] {
            for (bitmap, selectors) in [(0, vec![]), (4, vec![2]), (16, vec![3]), (20, vec![2, 3])]
            {
                assert_eq!(
                    endpoint_fault_controls(protocol, &general_endpoint(protocol, bitmap)).unwrap(),
                    selectors
                );
            }
            for bitmap in [8, 12, 32, 48] {
                assert!(
                    endpoint_fault_controls(protocol, &general_endpoint(protocol, bitmap)).is_err()
                );
            }
            assert!(endpoint_fault_controls(protocol, &[]).unwrap().is_empty());
            let mut private = general_endpoint(protocol, 20);
            private.push(0);
            private[0] += 1;
            assert!(endpoint_fault_controls(protocol, &private)
                .unwrap()
                .is_empty());
            let mut duplicate = general_endpoint(protocol, 20);
            duplicate.extend(general_endpoint(protocol, 20));
            assert_eq!(
                endpoint_fault_controls(protocol, &duplicate).unwrap(),
                vec![2, 3]
            );
            duplicate.extend(general_endpoint(protocol, 4));
            assert!(endpoint_fault_controls(protocol, &duplicate).is_err());
            let mut no_faults = general_endpoint(protocol, 0);
            no_faults.extend(general_endpoint(protocol, 0));
            assert!(endpoint_fault_controls(protocol, &no_faults)
                .unwrap()
                .is_empty());
        }
        // ADC3 places bmControls at offset 3, not UAC2's offset 4.
        let mut adc3 = general_endpoint(0x30, 20);
        adc3[4] = 0xff;
        assert_eq!(endpoint_fault_controls(0x30, &adc3).unwrap(), vec![2, 3]);
    }

    #[test]
    fn endpoint_notifications_are_scoped_armed_and_deduplicated() {
        for ep in [1, 0x81] {
            let address = Address {
                recipient: Recipient::Endpoint,
                interface: ep,
                entity: 0,
                selector: 2,
            };
            let mut faults = vec![EndpointFault {
                address,
                armed: false,
            }];
            let record = [2, 1, 0, 2, ep, 0];
            assert!(triggered_faults(&faults, &record).is_empty());
            faults[0].armed = true;
            assert_eq!(triggered_faults(&faults, &record.repeat(2)), vec![0]);
            assert_eq!(address.request_type(), 0xa2);
            assert_eq!(address.index(), u16::from(ep));
            for unrelated in [
                [0, 1, 0, 2, ep, 0],
                [3, 1, 0, 2, ep, 0],
                [2, 2, 0, 2, ep, 0],
                [2, 1, 1, 2, ep, 0],
                [2, 1, 0, 3, ep, 0],
                [2, 1, 0, 2, 0, ep],
                [2, 1, 0, 2, ep ^ 0x80, 0],
                [2, 1, 0, 2, 0, 0],
            ] {
                assert!(triggered_faults(&faults, &unrelated).is_empty());
            }
            let mut malformed = record.to_vec();
            malformed.push(0);
            assert!(triggered_faults(&faults, &malformed).is_empty());
        }
    }

    #[test]
    fn fault_cur_requires_one_boolean_byte() {
        assert!(!parse_fault(&[0]).unwrap());
        assert!(parse_fault(&[1]).unwrap());
        for response in [vec![], vec![2], vec![255], vec![0, 1]] {
            assert!(matches!(parse_fault(&response), Err(Error::Control(_))));
        }
    }

    #[test]
    fn wire_filter_and_burst_reads_are_scoped_and_deduplicated() {
        let reads = vec![
            ExpectedRead::new(3, 0, 1, &[2]),
            ExpectedRead::new(1, 9, 1, &[0, 119, 1, 0]),
        ];
        let mut packet = vec![0, 1, 0, 2, 3, 0, 0, 1, 0, 1, 3, 0, 0, 1, 0, 1, 1, 9];
        assert_eq!(triggered_reads(&reads, &packet), vec![0, 1]);
        for record in [
            [1, 1, 0, 1, 1, 9],
            [2, 1, 0, 1, 1, 9],
            [0, 2, 0, 1, 1, 9],
            [0, 1, 1, 1, 1, 9],
            [0, 1, 0, 1, 2, 9],
            [0, 1, 0, 3, 1, 9],
        ] {
            assert!(triggered_reads(&reads, &record).is_empty());
        }
        packet.push(0);
        assert!(triggered_reads(&reads, &packet).is_empty());
    }

    #[test]
    fn adc3_active_format_registration_is_protocol_scoped_and_exact() {
        for protocol in [0, 0x20, 0x30] {
            for mask in [1u64, 1 << 5] {
                let mut target = StreamStatusTarget::new(protocol, 1, 3, 2, None);
                target.add_adc3_active_format(3, mask);
                if protocol != 0x30 {
                    assert!(target.reads.is_empty());
                    continue;
                }
                assert_eq!(target.reads.len(), 1);
                let read = &target.reads[0];
                assert_eq!(read.address, ExpectedRead::new(3, 0, 3, &[]).address);
                assert_eq!(read.address.request_type(), 0xa1);
                assert_eq!(read.address.index(), 3);
                assert_eq!(read.expected, mask.to_le_bytes());
                // Format and alternate notifications retain the exact DSD/PCM
                // mask selected for this interface, including a PCM sync peer.
                for selector in [1, 2, 3] {
                    assert_eq!(
                        triggered_reads(&target.reads, &[0, 1, 0, selector, 3, 0]),
                        vec![0]
                    );
                }
            }
        }
    }

    #[test]
    fn adc3_format_notifications_recheck_pcm_and_alternate_changes() {
        let mut target = StreamStatusTarget::new(0x30, 1, 3, 2, None);
        target.add_adc3_active_format(3, 1);
        target.reads.push(ExpectedRead::new(3, 0, 1, &[2]));
        for selector in [1, 2, 3] {
            let record = [0, 1, 0, selector, 3, 0];
            assert_eq!(
                triggered_reads(&target.reads, &record.repeat(2)),
                if selector == 3 { vec![0] } else { vec![0, 1] }
            );
        }
        // A format selector on an endpoint, other interface/entity, non-CUR
        // attribute, or malformed notification cannot invalidate this proof.
        for record in [
            [2, 1, 0, 3, 3, 0],
            [2, 1, 0, 1, 3, 0],
            [0, 1, 0, 3, 4, 0],
            [0, 1, 0, 3, 3, 1],
            [0, 2, 0, 3, 3, 0],
            [0, 1, 1, 3, 3, 0],
            [0, 1, 0, 4, 3, 0],
        ] {
            assert!(triggered_reads(&target.reads, &record).is_empty());
        }
        assert!(triggered_reads(&target.reads, &[0, 1, 0, 3, 3]).is_empty());

        // Generic selector 3 reads (including UAC2's distinct namespace)
        // never acquire ADC3 alternate-change invalidation implicitly.
        let generic = [ExpectedRead::new(3, 0, 3, &1u64.to_le_bytes())];
        for selector in [1, 2] {
            assert!(triggered_reads(&generic, &[0, 1, 0, selector, 3, 0]).is_empty());
        }
    }

    #[test]
    fn merged_adc3_format_proofs_retain_alternate_invalidation() {
        let mut target = StreamStatusTarget::new(0x30, 1, 3, 2, None);
        target.add_adc3_active_format(3, 1);
        let mut reads = vec![ExpectedRead::new(3, 0, 3, &1u64.to_le_bytes())];
        add_read(&mut reads, target.reads[0].clone()).unwrap();
        assert_eq!(reads.len(), 1);
        assert_eq!(triggered_reads(&reads, &[0, 1, 0, 1, 3, 0]), vec![0]);
        assert!(add_read(&mut reads, ExpectedRead::new(3, 0, 3, &2u64.to_le_bytes())).is_err());
    }

    #[test]
    fn only_resolved_clock_path_has_exact_clock_expectations() {
        let mut choice = ClockChoice {
            control_interface: 1,
            source_id: 9,
            resolution: ClockResolution::Resolved,
            path: vec![
                ClockHop {
                    id: 8,
                    kind: ClockHopKind::Selector {
                        selected_pin: 2,
                        pin_count: 3,
                    },
                },
                ClockHop {
                    id: 7,
                    kind: ClockHopKind::RateMultiplier {
                        numerator: 2,
                        denominator: 3,
                    },
                },
            ],
        };
        let target = StreamStatusTarget::new(0x30, 1, 3, 2, Some((&choice, 48_000)));
        assert_eq!(target.reads.len(), 5);
        assert_eq!(target.reads[0].expected, 48_000u32.to_le_bytes());
        choice.resolution = ClockResolution::FallbackFirstSource;
        assert!(
            StreamStatusTarget::new(0x30, 1, 3, 2, Some((&choice, 48_000)))
                .reads
                .is_empty()
        );
        choice.resolution = ClockResolution::Resolved;
        assert!(
            StreamStatusTarget::new(0x30, 2, 3, 2, Some((&choice, 48_000)))
                .reads
                .is_empty()
        );
    }

    // LIFE-3: the Active Alternate Setting Control is advisory. Linux never
    // reads it (references/linux/sound/usb/format.c:556-561 sends the
    // alternate-setting requests only for QUIRK_FLAG_VALIDATE_RATES, and
    // endpoint.c:920-955 sends none after SET_INTERFACE). After the device
    // notifies a change of it (UAC2 §5.2.6.1.1, uac2_audio20.txt:6408-6424),
    // a stalled, short or failed read tells nothing: the stream keeps going.
    // Only a well-formed CUR that names another alternate (zero: the device
    // dropped it) stops the stream, as before.
    #[test]
    fn an_active_alternate_interrupt_stops_only_on_a_well_formed_other_alternate() {
        let reads = vec![ExpectedRead::active_alternate(3, 2)];
        let notification = [0, 1, 0, 1, 3, 0];
        let stall = || Err(Error::Control("Audio status read: Broken pipe".into()));
        assert_eq!(notified_reads(&reads, &notification, |_| stall()), Ok(()));
        assert_eq!(
            notified_reads(&reads, &notification, |_| Ok((0, vec![]))),
            Ok(()),
            "a short reply is no information"
        );
        assert_eq!(
            notified_reads(&reads, &notification, |_| Ok((1, vec![2]))),
            Ok(())
        );
        for other in [0, 1] {
            assert!(matches!(
                notified_reads(&reads, &notification, |_| Ok((1, vec![other]))),
                Err(Error::Control(_))
            ));
        }
        assert_eq!(
            notified_reads(&reads, &notification, |_| Err(Error::DeviceLost)),
            Err(Error::DeviceLost)
        );
        // The same during revalidation, which checks every read.
        assert_eq!(check_expected(&reads[0], stall()), Ok(()));
        assert!(check_expected(&reads[0], Ok((1, vec![0]))).is_err());
    }

    // The clock, selector and multiplier expectations keep their strict
    // contract: a stalled read of one of them still stops the stream.
    #[test]
    fn a_stalled_clock_expectation_still_stops_the_stream() {
        let reads = vec![ExpectedRead::new(1, 9, 1, &48_000u32.to_le_bytes())];
        assert!(
            notified_reads(&reads, &[0, 1, 0, 1, 1, 9], |_| Err(Error::Control(
                "stall".into()
            )))
            .is_err()
        );
        // Merged with a strict read of the same address, the strict one wins.
        let mut merged = vec![ExpectedRead::new(3, 0, 1, &[2])];
        add_read(&mut merged, ExpectedRead::active_alternate(3, 2)).unwrap();
        assert!(check_expected(&merged[0], Err(Error::Control("stall".into()))).is_err());
    }

    // LIFE2-3: quirks.c:2221-2236 leaves a gap after every class request on a
    // CTL_MSG_DELAY row. The monitor keeps it without sleeping on the USB
    // event owner: one request per poll, each with the budget plus its gaps.
    fn clock_notification() -> (Vec<ExpectedRead>, Vec<u8>) {
        let reads = vec![
            ExpectedRead::new(1, 9, 1, &48_000u32.to_le_bytes()),
            ExpectedRead::new(1, 9, 2, &[1]),
        ];
        (reads, vec![0, 1, 0, 1, 1, 9, 0, 1, 0, 2, 1, 9])
    }

    fn clock_reply(value: u16) -> Result<(usize, Vec<u8>), Error> {
        Ok(if value >> 8 == 1 {
            (4, 48_000u32.to_le_bytes().to_vec())
        } else {
            (1, vec![1])
        })
    }

    #[test]
    fn a_delay_row_sends_one_status_request_per_poll_after_its_gap() {
        let (reads, packet) = clock_notification();
        let gap = Duration::from_millis(20);
        let mut pacer = ClassPacer::new(gap);
        let started = Instant::now();
        let mut paced = PacedNotification {
            packet,
            replies: Vec::new(),
            started,
        };
        let mut sent = Vec::new();
        let mut poll = |paced: &mut PacedNotification, pacer: &mut ClassPacer, now| {
            poll_paced(
                paced,
                pacer,
                now,
                |packet, request| check_notification(None, &reads, &[], packet, request),
                |_, _, value, _, _, deadline| {
                    sent.push((value, deadline));
                    clock_reply(value)
                },
            )
        };
        assert_eq!(poll(&mut paced, &mut pacer, started), None);
        // The gap has not passed: nothing is sent.
        assert_eq!(poll(&mut paced, &mut pacer, Instant::now()), None);
        let later = Instant::now() + gap + Duration::from_millis(1);
        assert_eq!(poll(&mut paced, &mut pacer, later), Some(Ok(())));
        assert_eq!(
            sent,
            vec![
                (0x0100, started + VERIFICATION_BUDGET),
                (0x0200, started + VERIFICATION_BUDGET + gap),
            ]
        );
    }

    #[test]
    fn a_paced_check_stops_on_the_first_changed_reply() {
        let (reads, packet) = clock_notification();
        let mut pacer = ClassPacer::new(Duration::from_millis(5));
        let mut paced = PacedNotification {
            packet,
            replies: Vec::new(),
            started: Instant::now(),
        };
        let outcome = poll_paced(
            &mut paced,
            &mut pacer,
            Instant::now(),
            |packet, request| check_notification(None, &reads, &[], packet, request),
            |_, _, _, _, _, _| Ok((4, 44_100u32.to_le_bytes().to_vec())),
        );
        assert!(matches!(outcome, Some(Err(Error::Control(_)))));
        // A gone device is never mistaken for the replay's own unwinding.
        let mut paced = PacedNotification {
            packet: paced.packet,
            replies: Vec::new(),
            started: Instant::now(),
        };
        let mut pacer = ClassPacer::new(Duration::from_millis(5));
        let outcome = poll_paced(
            &mut paced,
            &mut pacer,
            Instant::now(),
            |packet, request| check_notification(None, &reads, &[], packet, request),
            |_, _, _, _, _, _| Err(Error::DeviceLost),
        );
        assert_eq!(outcome, Some(Err(Error::DeviceLost)));
    }

    // The CTL_MSG_DELAY gap is one device's (quirks.c:2221-2236 sleeps after
    // a request to that device only): two attachments on delay rows, each with
    // its own session context, never pace each other.
    #[test]
    fn two_attachments_keep_their_own_class_gap() {
        let delay = Duration::from_millis(20);
        let first = super::super::context::SessionContext::unregistered();
        let second = super::super::context::SessionContext::unregistered();
        let mut first_pacer = {
            let _scope = first.enter();
            ClassPacer::device(delay)
        };
        let mut second_pacer = {
            let _scope = second.enter();
            ClassPacer::device(delay)
        };
        let now = Instant::now();
        assert!(first_pacer.ready(now), "the first device's turn is free");
        // The first device's request is in flight; the second's is not held.
        assert!(
            second_pacer.ready(now),
            "one device's class request held another device's"
        );
        let replied = Instant::now();
        first_pacer.sent(replied);
        second_pacer.sent(replied);
        // Within one device the gap still holds.
        let again = {
            let _scope = first.enter();
            ClassPacer::device(delay)
        };
        assert!(!again.ready(replied));
    }

    // LIFE2-3 with VOL-10: a Feature Unit change notice starts the volume
    // re-read on another thread while the monitor checks the same notice
    // (for UAC1, its GET_STAT). Linux's gap follows every class request to the
    // device (quirks.c:2221-2236), so the stream's pacer keeps it against the
    // re-read's blocking requests too, in both directions.
    #[test]
    fn a_stream_pacer_keeps_the_gap_against_a_volume_re_read() {
        let gap = Arc::new(ClassGap::new());
        let delay = Duration::from_millis(20);
        let mut pacer = ClassPacer::shared_with(delay, Arc::clone(&gap));
        // The re-read's GET_CUR is in flight: the monitor's check waits.
        let turn = gap.acquire(delay, None).expect("free");
        assert!(!pacer.ready(Instant::now()));
        drop(turn);
        let replied = Instant::now();
        assert!(!pacer.ready(replied));
        assert!(pacer.ready(replied + delay));
        // The monitor's request is in flight, then its gap runs: the re-read
        // waits for both, and the waiting monitor kept its priority above.
        let limit = Instant::now() + delay;
        assert!(gap.acquire(delay, Some(limit)).is_none());
        let sent = Instant::now();
        pacer.sent(sent);
        let turn = gap.acquire(delay, None).expect("after the gap");
        assert!(Instant::now() >= sent + delay);
        drop(turn);
        // Without a delay row nothing is shared.
        let unpaced = ClassPacer::shared_with(Duration::ZERO, gap);
        assert!(unpaced.shared.is_none() && unpaced.ready(Instant::now()));
    }

    #[test]
    fn without_a_delay_row_a_notification_is_checked_at_once() {
        let pacer = ClassPacer::new(Duration::ZERO);
        assert!(!pacer.paced());
        assert!(pacer.ready(Instant::now()));
        let (reads, packet) = clock_notification();
        let mut sent = Vec::new();
        let outcome = check_notification(None, &reads, &[], &packet, &mut |_, _, value, _, _| {
            sent.push(value);
            clock_reply(value)
        });
        assert_eq!(outcome, Ok(()));
        assert_eq!(sent, vec![0x0100, 0x0200]);
    }

    #[test]
    fn identical_expectations_merge_but_contradictions_fail() {
        let mut reads = Vec::new();
        add_read(&mut reads, ExpectedRead::new(1, 9, 1, &[1])).unwrap();
        add_read(&mut reads, ExpectedRead::new(1, 9, 1, &[1])).unwrap();
        assert_eq!(reads.len(), 1);
        assert!(add_read(&mut reads, ExpectedRead::new(1, 9, 1, &[2])).is_err());
        let mut target = StreamStatusTarget::new(0x20, 1, 3, 2, None);
        target.add_streaming_alt(4, 1);
        target.add_streaming_alt(4, 1);
        target.add_data_endpoint(4, 1, 0x81);
        target.add_data_endpoint(4, 1, 0x81);
        assert_eq!(target.streaming, vec![(3, 2), (4, 1)]);
        assert_eq!(target.data_endpoints, vec![(4, 1, 0x81)]);
    }
}

#[cfg(test)]
mod streaming_protocol_tests {
    use super::*;

    // DESC-12: an AudioStreaming alternate with an unknown protocol byte
    // plays as UAC1 (stream.c:1178-1184), and the open gives its stream a
    // UAC1 status target. The monitor must read the alternate the same way,
    // or it refuses that target and ends the stream.
    #[test]
    fn a_status_target_reads_the_streaming_protocol_as_the_open_does() {
        for raw in [0x00, 0x01, 0x10, 0xff] {
            assert!(is_status_streaming_alt(1, 2, raw, 0), "{raw:#x}");
            assert!(!is_status_streaming_alt(1, 2, raw, 0x20), "{raw:#x}");
        }
        assert!(is_status_streaming_alt(1, 2, 0x20, 0x20));
        assert!(is_status_streaming_alt(1, 2, 0x30, 0x30));
        assert!(!is_status_streaming_alt(1, 2, 0x20, 0));
        assert!(!is_status_streaming_alt(1, 1, 0, 0));
        assert!(!is_status_streaming_alt(0xff, 2, 0, 0));
    }

    // An AudioControl interface with an unknown protocol byte is UAC1 to
    // Linux's mixer (mixer.c:3916-3926), so its status endpoint serves the
    // UAC1 target the open builds for it.
    #[test]
    fn a_status_owner_reads_the_audio_control_protocol_as_linux_does() {
        for raw in [0x00, 0x01, 0x10, 0xff] {
            assert!(is_status_control_alt(1, 1, raw, 0), "{raw:#x}");
            assert!(!is_status_control_alt(1, 1, raw, 0x20), "{raw:#x}");
        }
        assert!(is_status_control_alt(1, 1, 0x20, 0x20));
        assert!(is_status_control_alt(1, 1, 0x30, 0x30));
        assert!(!is_status_control_alt(1, 1, 0x20, 0));
        assert!(!is_status_control_alt(1, 2, 0, 0));
        assert!(!is_status_control_alt(0xff, 1, 0, 0));
    }
}

#[cfg(test)]
mod feature_unit_notification_tests {
    use super::*;

    #[test]
    fn uac2_cur_notices_for_volume_and_mute_name_their_unit() {
        // bInfo, bAttribute, wValue (CN, CS), wIndex (interface, entity).
        let packet = [
            0, 1, 0, 2, 0, 5, // volume, master channel, FU 5
            0, 1, 2, 1, 0, 6, // mute, channel 2, FU 6
            1, 1, 0, 2, 0, 7, // vendor-specific: dropped (mixer.c:3792)
            2, 1, 0, 2, 0x81, 0, // endpoint: dropped
            0, 2, 0, 2, 0, 8, // RANGE: not a level change
            0, 1, 0, 3, 0, 9, // another control selector
            0, 1, 0, 2, 0, 0, // the interface itself
        ];
        assert_eq!(feature_unit_notifications(&packet), vec![(0, 5), (0, 6)]);
        // A trailing partial record is ignored, as ALSA does.
        assert_eq!(feature_unit_notifications(&packet[..8]), vec![(0, 5)]);
    }

    #[test]
    fn uac1_status_words_from_the_control_interface_name_their_unit() {
        // bStatusType (D3..0 originator 0 = AudioControl), bOriginator.
        let packet = [0x80, 5, 0x81, 1, 0xc0, 6, 0x00, 7, 0x80, 0];
        assert_eq!(
            super::super::uac1_status::uac1_entity_notifications(&packet),
            vec![5, 7]
        );
    }
}
