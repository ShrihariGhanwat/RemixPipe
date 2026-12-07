//! The per-session settings the transport consults: the configuration plus the
//! quirks resolved for the open device.
//!
//! Settings are owned by the explicitly scoped DAC context; worker threads and
//! facade calls select that owner for their full operation.

use crate::capabilities::DeviceInfo;
use crate::config::DacConfig;
use crate::quirk::{builtin_quirks, Quirk};
use std::sync::Arc;

/// Default wait after programming the clock.
pub(crate) const DEFAULT_CLOCK_SETTLE_DELAY_MS: u64 = 20;

/// What a device's exact `QUIRK_FLAG_FORCE_IFACE_RESET` row
/// (`references/linux/sound/usb/usbaudio.h:215-217`) makes of a flush that
/// would stop the OUT endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InterfaceResetTier {
    /// No such row: the flush cancels the old position as usual.
    Off,
    /// The row, under the default policy: the flush never stops the OUT
    /// endpoint, so the queue plays out.
    PlayOut,
    /// The row, under `QuirkPolicy::SourceBacked`: alternate 0 and back
    /// around the restart.
    Reset,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Settings {
    pub(crate) config: DacConfig,
    quirks: Vec<Quirk>,
    source_quirks: Vec<Quirk>,
    descriptor_identity: Option<(u16, u16, u16)>,
    device_identity: Option<(u16, u16)>,
    /// The device's manufacturer string, which ALSA's card longname starts
    /// with (references/linux/sound/usb/card.c:665-671).
    manufacturer: Option<String>,
}

impl Settings {
    /// Merges the built-in table and the config's overrides for this device.
    /// Built-in entries come first, so a later override wins for valued quirks.
    pub(crate) fn for_device(config: DacConfig, info: &DeviceInfo) -> Self {
        let mut quirks = builtin_quirks(info.vendor_id, info.product_id, &info.product_name);
        for entry in &config.quirks {
            if entry.vendor_id == info.vendor_id
                && entry.product_id == info.product_id
                && entry
                    .name_contains
                    .as_deref()
                    .map_or(true, |needle| info.product_name.contains(needle))
            {
                quirks.extend_from_slice(&entry.quirks);
            }
        }
        Self {
            config,
            quirks,
            device_identity: Some((info.vendor_id, info.product_id)),
            source_quirks: Vec::new(),
            descriptor_identity: None,
            manufacturer: info.manufacturer_name.clone(),
        }
    }

    /// The manufacturer string of the open device, if the host gave it.
    pub(crate) fn manufacturer(&self) -> Option<&str> {
        self.manufacturer.as_deref()
    }

    pub(crate) fn has(&self, quirk: Quirk) -> bool {
        self.quirks.contains(&quirk) || self.source_quirks.contains(&quirk)
    }

    /// Wire behaviors requiring descriptor-backed identity cannot be enabled
    /// through a caller's generic QuirkOverride. Only for SourceBacked-tier
    /// flags; the default-tier ones are read through `has`.
    pub(crate) fn source_has(&self, quirk: Quirk) -> bool {
        self.config.quirk_policy == crate::quirk::QuirkPolicy::SourceBacked
            && self.source_quirks.contains(&quirk)
    }

    /// The playback endpoint Linux synchronises this device's capture to, and
    /// so starts (with silence when nothing plays) whenever capture runs
    /// (CAP2-3): `capture_implicit_fb_quirks`, an exact identity
    /// (`references/linux/sound/usb/implicit.c:77-81`), made the capture's
    /// sync endpoint by `audioformat_capture_quirk` (`implicit.c:362-371`) and
    /// started by `start_endpoints` (`pcm.c:298-305`). Read from the fd's
    /// descriptor identity only.
    pub(crate) fn capture_sync_output(&self) -> Option<u8> {
        match self.descriptor_identity {
            // Behringer FCA1616: OUT 0x01 on interface 1.
            Some((0x1397, 0x0004, _)) => Some(0x01),
            _ => None,
        }
    }

    /// Linux clears MaxPacketsOnly (bmAttributes D7) on every endpoint of
    /// these devices, which set it wrongly and break when it is honoured
    /// (ISO-6 / DESC-10, `snd_usb_audioformat_attributes_quirk`,
    /// `references/linux/sound/usb/quirks.c:2393-2407`): the MOTU MicroBook
    /// IIc ("noise with all sample rates other than 96 kHz") and the Shanling
    /// UP4 ("silence" at 44.1 kHz). Read from the fd's descriptor identity.
    pub(crate) fn clears_max_packets_only(&self) -> bool {
        matches!(
            self.descriptor_identity,
            Some((0x07fd, 0x0004, _)) | Some((0x0a12, 0x1244, _))
        )
    }

    /// `QUIRK_FLAG_FORCE_IFACE_RESET` for this device: only from the exact
    /// source-backed row (`references/linux/sound/usb/usbaudio.h:215-217`),
    /// wherever that row applies, never from a host override.
    pub(crate) fn force_interface_reset(&self) -> bool {
        self.source_quirks.contains(&Quirk::ForceInterfaceReset)
    }

    /// How this device's exact `FORCE_IFACE_RESET` row shapes a flush
    /// (LIFE2-1). Linux applies the row unconditionally (quirks.c:3052-3053)
    /// and, on every OUT stop, marks the interface for the alt 0 and back
    /// reset (`snd_usb_endpoint_stop`, endpoint.c:1714-1719), because these
    /// devices misbehave after a stop and restart without it
    /// (usbaudio.h:215-217). The reset is a behaviour change that can end a
    /// stream, so it stays `SourceBacked` (ruling 25). Under the default
    /// policy the row instead keeps the OUT endpoint running at a flush: no
    /// stop, so nothing goes unreset, and no request is sent, which is what
    /// `cancel_in_flight_on_flush = false` already does. It cannot make a
    /// working device fail; the cost is up to `bus_queue_ms` of the old
    /// position after a seek on those devices.
    pub(crate) fn interface_reset_tier(&self) -> InterfaceResetTier {
        if self.force_interface_reset() {
            InterfaceResetTier::Reset
        } else if self
            .descriptor_identity
            .is_some_and(|(vendor, product, revision)| {
                crate::quirk::source_row_carries(
                    vendor,
                    product,
                    revision,
                    crate::quirk::AlsaQuirkFlag::FORCE_IFACE_RESET,
                )
            })
        {
            InterfaceResetTier::PlayOut
        } else {
            InterfaceResetTier::Off
        }
    }

    pub(crate) fn control_delay_us(&self) -> u64 {
        self.quirks
            .iter()
            .chain(self.source_quirks.iter())
            .filter_map(|quirk| match quirk {
                Quirk::ControlMessageDelayUs(us) => Some(*us),
                _ => None,
            })
            .max()
            .unwrap_or(0)
    }
    pub(crate) fn interface_delay_ms(&self) -> u64 {
        self.quirks
            .iter()
            .chain(self.source_quirks.iter())
            .filter_map(|quirk| match quirk {
                Quirk::InterfaceDelayMs(ms) => Some(*ms),
                _ => None,
            })
            .max()
            .unwrap_or(0)
    }

    pub(crate) fn skip_clock_validation(&self) -> bool {
        self.has(Quirk::SkipClockValidation)
    }

    pub(crate) fn ignore_invalid_sample_rate(&self) -> bool {
        self.has(Quirk::IgnoreInvalidSampleRate)
    }

    pub(crate) fn allow_unsynchronized_async(&self) -> bool {
        self.config.allow_unsynchronized_async
    }

    pub(crate) fn allow_nominal_uac1(
        &self,
        is_uac1: bool,
        full_speed: bool,
        pcm: bool,
        synch_address: u8,
    ) -> bool {
        self.allow_unsynchronized_async()
            || (!self.disable_feedback()
                && is_uac1
                && full_speed
                && pcm
                && synch_address == 0
                && self.config.async_fallback_policy
                    == crate::config::AsyncFallbackPolicy::FullSpeedUac1)
    }

    pub(crate) fn allow_unusable_clock_readback(
        &self,
        is_uac1: bool,
        set_attempted: bool,
        set_succeeded: bool,
        reported: Option<u32>,
        multiplied: bool,
        dsd: bool,
    ) -> bool {
        set_attempted
            && set_succeeded
            && reported.map_or(true, |rate| rate == 0)
            && !multiplied
            && !dsd
            && !self.has(Quirk::RequireVerifiedRate)
            && (!self.config.require_verified_rate
                || self.skip_clock_validation()
                // Linux never verifies a SWAP_RATES rate (clock.c:672-677).
                || self.source_has(Quirk::SwapBaseRate)
                || (is_uac1 && self.has(Quirk::SkipSampleRateReadback))
                || self.config.clock_readback_policy
                    == crate::config::ClockReadbackPolicy::AllowUnusableAfterSuccessfulSet)
    }

    pub(crate) fn disable_feedback(&self) -> bool {
        self.config.disable_feedback
    }

    pub(crate) fn require_verified_rate(&self) -> bool {
        self.config.require_verified_rate || self.has(Quirk::RequireVerifiedRate)
    }

    pub(crate) fn settle_delay_ms(&self) -> u64 {
        self.config
            .clock_settle_delay_ms
            .or_else(|| {
                self.quirks.iter().rev().find_map(|quirk| match quirk {
                    Quirk::SettleDelayMs(ms) => Some(*ms),
                    _ => None,
                })
            })
            .unwrap_or(DEFAULT_CLOCK_SETTLE_DELAY_MS)
    }

    pub(crate) fn prefer_padded_24bit(&self) -> bool {
        self.config
            .padded_24bit
            .unwrap_or_else(|| self.has(Quirk::PreferPadded24BitTransport))
    }

    /// Device-scoped policy is usable only for the identity read from USB.
    pub(crate) fn native_dsd_policy(
        &self,
        vendor: u16,
        product: u16,
        descriptor_width: u8,
    ) -> Option<(u8, bool, bool)> {
        let scoped = self.device_identity == Some((vendor, product));
        let width = if scoped {
            self.dsd_subslot_override()
        } else {
            self.config.dsd_subslot
        };
        let explicit_order = self.config.dsd_big_endian.is_some()
            || (scoped && (self.has(Quirk::DsdBigEndian) || self.has(Quirk::DsdBitReverse)));
        if width.is_none() && !explicit_order {
            return None;
        }
        Some((
            width.unwrap_or(descriptor_width),
            self.config
                .dsd_big_endian
                .unwrap_or(scoped && self.has(Quirk::DsdBigEndian)),
            scoped && self.dsd_bit_reverse(),
        ))
    }

    pub(crate) fn native_dsd_order(
        &self,
        vendor: u16,
        product: u16,
        big_endian: bool,
    ) -> (bool, bool) {
        let scoped = self.device_identity == Some((vendor, product));
        (
            self.config
                .dsd_big_endian
                .unwrap_or(big_endian || (scoped && self.has(Quirk::DsdBigEndian))),
            scoped && self.dsd_bit_reverse(),
        )
    }

    pub(crate) fn dsd_subslot_override(&self) -> Option<u8> {
        self.config.dsd_subslot.or_else(|| {
            self.quirks.iter().rev().find_map(|quirk| match quirk {
                Quirk::DsdSubslotSize(size) => Some(*size),
                _ => None,
            })
        })
    }

    #[cfg(test)]
    pub(crate) fn dsd_big_endian(&self) -> bool {
        self.config
            .dsd_big_endian
            .unwrap_or_else(|| self.has(Quirk::DsdBigEndian))
    }

    pub(crate) fn dsd_bit_reverse(&self) -> bool {
        self.has(Quirk::DsdBitReverse)
    }
}

/// The settings of the open session, or the defaults when none is open.
pub(crate) fn settings() -> Arc<Settings> {
    crate::transport::context::current().settings.read().clone()
}

pub(crate) fn install(settings: Settings) {
    *crate::transport::context::current().settings.write() = Arc::new(settings);
}

/// Resolve source facts only from the descriptor read through the opened fd.
pub(crate) fn install_descriptor_identity(vendor: u16, product: u16, revision: u16) {
    let context = crate::transport::context::current();
    let mut guard = context.settings.write();
    let mut next = (**guard).clone();
    let first = next.descriptor_identity != Some((vendor, product, revision));
    next.descriptor_identity = Some((vendor, product, revision));
    // Each flag's tier is decided in AlsaQuirkFlag::applies_under (LIFE-1):
    // the default policy takes only an exact row's delays and skipped rate
    // read-back, SourceBacked takes every implemented flag.
    let policy = next.config.quirk_policy;
    next.source_quirks = crate::quirk::source_quirks(vendor, product, revision, policy);
    if first {
        // Only the first exact row counts, as in Linux (quirks.c:3037-3053).
        if let Some(row) = crate::quirk::SOURCE_QUIRKS
            .iter()
            .find(|row| row.matches(vendor, product, revision))
        {
            for flag in row.flags {
                let tier = if flag.applies_under(policy) {
                    "selected"
                } else if *flag == crate::quirk::AlsaQuirkFlag::FORCE_IFACE_RESET {
                    "default tier: flushes play out; the interface reset needs QuirkPolicy::SourceBacked"
                } else {
                    "not selected: needs QuirkPolicy::SourceBacked"
                };
                log::info!("[USB] ALSA quirk row {:04x}:{:04x} bcdDevice={:04x} {:?} ({}): {}; hardware unverified; {}",
                    vendor,product,revision,flag,tier,flag.applicability(),row.source_url());
            }
        }
    }
    *guard = Arc::new(next);
}

pub(crate) fn reset() {
    *crate::transport::context::current().settings.write() = Arc::new(Settings::default());
}

/// Changes the configuration of the installed settings in place, keeping the
/// quirks resolved for the open device.
pub(crate) fn update(change: impl FnOnce(&mut DacConfig)) {
    let context = crate::transport::context::current();
    let mut guard = context.settings.write();
    let mut settings = (**guard).clone();
    change(&mut settings.config);
    *guard = Arc::new(settings);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::QuirkOverride;

    fn info(vendor_id: u16, product_id: u16, name: &str) -> DeviceInfo {
        DeviceInfo::new(vendor_id, product_id, name)
    }

    #[test]
    fn builtin_quirks_resolve_for_the_dawn_pro() {
        let settings = Settings::for_device(
            DacConfig::default(),
            &info(12230, 61546, "MOONDROP Dawn Pro"),
        );
        assert!(settings.require_verified_rate());
        assert_eq!(settings.settle_delay_ms(), 50);
        assert!(settings.prefer_padded_24bit());
        assert!(settings.dsd_big_endian());
        assert_eq!(settings.dsd_subslot_override(), Some(4));
        assert!(!settings.skip_clock_validation());
    }

    #[test]
    fn an_unknown_device_gets_the_defaults() {
        let settings = Settings::for_device(DacConfig::default(), &info(1, 2, "Anything"));
        assert_eq!(settings.settle_delay_ms(), DEFAULT_CLOCK_SETTLE_DELAY_MS);
        assert!(!settings.prefer_padded_24bit());
        assert!(!settings.dsd_big_endian());
        assert_eq!(settings.dsd_subslot_override(), None);
        assert!(settings.require_verified_rate());
    }

    #[test]
    fn config_overrides_are_added_for_the_matching_device_only() {
        let config = DacConfig {
            quirks: vec![QuirkOverride {
                vendor_id: 1,
                product_id: 2,
                name_contains: Some("Foo".to_string()),
                quirks: vec![Quirk::DsdBigEndian, Quirk::SettleDelayMs(80)],
            }],
            ..DacConfig::default()
        };
        let matching = Settings::for_device(config.clone(), &info(1, 2, "A Foo DAC"));
        assert!(matching.dsd_big_endian());
        assert_eq!(matching.settle_delay_ms(), 80);
        let other_name = Settings::for_device(config.clone(), &info(1, 2, "Bar"));
        assert!(!other_name.dsd_big_endian());
        let other_id = Settings::for_device(config, &info(3, 2, "A Foo DAC"));
        assert!(!other_id.dsd_big_endian());
    }

    #[test]
    fn explicit_config_beats_the_quirk_table() {
        let config = DacConfig {
            dsd_big_endian: Some(false),
            dsd_subslot: Some(2),
            padded_24bit: Some(false),
            clock_settle_delay_ms: Some(5),
            ..DacConfig::default()
        };
        let settings = Settings::for_device(config, &info(12230, 61546, "MOONDROP Dawn Pro"));
        assert!(!settings.dsd_big_endian());
        assert_eq!(settings.dsd_subslot_override(), Some(2));
        assert!(!settings.prefer_padded_24bit());
        assert_eq!(settings.settle_delay_ms(), 5);
    }

    #[test]
    fn require_verified_rate_is_forced_by_a_quirk_even_when_the_config_is_off() {
        let config = DacConfig {
            require_verified_rate: false,
            ..DacConfig::default()
        };
        let dawn = Settings::for_device(config.clone(), &info(12230, 61546, "MOONDROP Dawn Pro"));
        assert!(dawn.require_verified_rate());
        let other = Settings::for_device(config, &info(1, 2, "x"));
        assert!(!other.require_verified_rate());
    }
    #[test]
    fn native_policy_uses_actual_usb_identity_and_keeps_order_only_tuning() {
        let dawn = Settings::for_device(
            DacConfig::default(),
            &info(12230, 61546, "MOONDROP Dawn Pro"),
        );
        assert_eq!(
            dawn.native_dsd_policy(12230, 61546, 4),
            Some((4, true, false))
        );
        assert_eq!(dawn.native_dsd_policy(1, 2, 4), None);
        let config = DacConfig {
            dsd_big_endian: Some(true),
            ..DacConfig::default()
        };
        let host = Settings::for_device(config, &info(1, 2, "x"));
        assert_eq!(host.native_dsd_policy(1, 2, 2), Some((2, true, false)));
        let config = DacConfig {
            dsd_big_endian: Some(false),
            dsd_subslot: Some(1),
            ..DacConfig::default()
        };
        let host = Settings::for_device(config, &info(1, 2, "x"));
        assert_eq!(host.native_dsd_order(1, 2, true), (false, false));
        assert_eq!(host.native_dsd_policy(1, 2, 4), Some((1, false, false)));
    }
}

#[cfg(test)]
mod fallback_policy_tests {
    use super::*;
    #[test]
    fn nominal_default_is_only_full_speed_uac1_pcm_without_pipe() {
        let mut settings = Settings::default();
        assert!(settings.allow_nominal_uac1(true, true, true, 0));
        for args in [
            (false, true, true, 0),
            (true, false, true, 0),
            (true, true, false, 0),
            (true, true, true, 0x81),
        ] {
            assert!(!settings.allow_nominal_uac1(args.0, args.1, args.2, args.3));
        }
        settings.config.async_fallback_policy = crate::config::AsyncFallbackPolicy::Forbid;
        assert!(!settings.allow_nominal_uac1(true, true, true, 0));
    }
}

#[cfg(test)]
mod clock_readback_policy_tests {
    use super::*;
    #[test]
    fn only_acknowledged_unreadable_pcm_clock_can_use_fallback() {
        let mut settings = Settings::default();
        assert!(!settings.allow_unusable_clock_readback(false, true, true, None, false, false));
        settings.config.clock_readback_policy =
            crate::config::ClockReadbackPolicy::AllowUnusableAfterSuccessfulSet;
        assert!(settings.allow_unusable_clock_readback(false, true, true, None, false, false));
        assert!(settings.allow_unusable_clock_readback(false, true, true, Some(0), false, false));
        for (attempted, succeeded, reported, multiplied, dsd) in [
            (false, true, None, false, false),
            (true, false, None, false, false),
            (true, true, Some(44_100), false, false),
            (true, true, None, true, false),
            (true, true, None, false, true),
        ] {
            assert!(!settings.allow_unusable_clock_readback(
                false, attempted, succeeded, reported, multiplied, dsd
            ));
        }
        settings.config.clock_readback_policy = crate::config::ClockReadbackPolicy::RequireVerified;
        settings.config.require_verified_rate = false;
        assert!(settings.allow_unusable_clock_readback(false, true, true, None, false, false));
        assert!(!settings.allow_unusable_clock_readback(false, false, true, None, false, false));
        assert!(!settings.allow_unusable_clock_readback(
            false,
            true,
            true,
            Some(44_100),
            false,
            false
        ));
        assert!(!settings.allow_unusable_clock_readback(false, true, true, None, true, false));
        assert!(!settings.allow_unusable_clock_readback(false, true, true, None, false, true));
        settings.config.require_verified_rate = true;
        settings.quirks.push(Quirk::SkipSampleRateReadback);
        assert!(settings.allow_unusable_clock_readback(true, true, true, None, false, false));
        assert!(!settings.allow_unusable_clock_readback(false, true, true, None, false, false));
        settings.quirks.push(Quirk::RequireVerifiedRate);
        assert!(!settings.allow_unusable_clock_readback(true, true, true, None, false, false));
    }
}

#[cfg(test)]
mod source_delay_tests {
    use super::*;
    use crate::config::QuirkOverride;
    #[test]
    fn host_delay_overrides_have_bounded_identity_and_deterministic_resolution() {
        let config = DacConfig {
            quirks: vec![QuirkOverride {
                vendor_id: 1,
                product_id: 2,
                name_contains: None,
                quirks: vec![
                    Quirk::ControlMessageDelayUs(1_000),
                    Quirk::ControlMessageDelayUs(5_000),
                    Quirk::InterfaceDelayMs(50),
                ],
            }],
            ..DacConfig::default()
        };
        let selected = Settings::for_device(config.clone(), &DeviceInfo::new(1, 2, "DAC"));
        assert_eq!(selected.control_delay_us(), 5_000);
        assert_eq!(selected.interface_delay_ms(), 50);
        let other = Settings::for_device(config, &DeviceInfo::new(1, 3, "DAC"));
        assert_eq!(other.control_delay_us(), 0);
        assert_eq!(other.interface_delay_ms(), 0);
    }
}

#[cfg(test)]
mod default_policy_tests {
    use super::*;
    use crate::quirk::QuirkPolicy;

    /// The settings installed for `vendor:product` once the fd's descriptor
    /// identity is known, as `usbfs` does at open.
    fn resolved(config: DacConfig, vendor: u16, product: u16) -> Arc<Settings> {
        let context = crate::transport::context::SessionContext::unregistered();
        let _entered = context.enter();
        install(Settings::for_device(
            config,
            &DeviceInfo::new(vendor, product, "DAC"),
        ));
        install_descriptor_identity(vendor, product, 0x0100);
        settings()
    }

    // LIFE-1: ALSA applies a matching row unconditionally (quirks.c:3033-3053);
    // the delay flags apply under the default policy too.
    #[test]
    fn the_default_config_applies_exact_row_delays() {
        assert_eq!(DacConfig::default().quirk_policy, QuirkPolicy::VerifiedOnly);
        // MOONDROP Moonriver2 Ti, CTL_MSG_DELAY (quirks.c:2839-2840).
        let moonriver = resolved(DacConfig::default(), 0x2fc6, 0xf06b);
        assert_eq!(moonriver.control_delay_us(), 20_000);
        // iBasso DC-Elite, CTL_MSG_DELAY_1M (quirks.c:2841-2842).
        assert_eq!(
            resolved(DacConfig::default(), 0x2fc6, 0xf0b5).control_delay_us(),
            1_000
        );
        // TASCAM US-16x08, CTL_MSG_DELAY | IFACE_DELAY | FORCE_IFACE_RESET
        // (quirks.c:2603-2605): the delays, not the reset.
        let tascam = resolved(DacConfig::default(), 0x0644, 0x8047);
        assert_eq!(tascam.control_delay_us(), 20_000);
        assert_eq!(tascam.interface_delay_ms(), 50);
        assert!(!tascam.force_interface_reset());
        let source_backed = DacConfig {
            quirk_policy: QuirkPolicy::SourceBacked,
            ..DacConfig::default()
        };
        assert!(resolved(source_backed, 0x0644, 0x8047).force_interface_reset());
        // A device without a row gets nothing.
        assert_eq!(
            resolved(DacConfig::default(), 0x2fc6, 0xf0ff).control_delay_us(),
            0
        );
    }

    // LIFE2-1: ALSA applies a FORCE_IFACE_RESET row unconditionally
    // (quirks.c:3052-3053), and the flag exists because the device misbehaves
    // after an OUT stop and restart without the interface reset
    // (usbaudio.h:215-217, endpoint.c:1714-1719). Under the default policy the
    // row keeps the endpoint running at a flush (the queue plays out); the
    // reset itself stays SourceBacked.
    #[test]
    fn a_force_iface_reset_row_plays_flushes_out_by_default_and_resets_when_source_backed() {
        let source_backed = DacConfig {
            quirk_policy: QuirkPolicy::SourceBacked,
            ..DacConfig::default()
        };
        // TASCAM US-16x08 (quirks.c:2603-2605), AB13X (2491), HUAWEI (2697).
        for (vendor, product) in [(0x0644, 0x8047), (0x001f, 0x0b21), (0x12d1, 0x3a07)] {
            let default = resolved(DacConfig::default(), vendor, product);
            assert!(
                !default.force_interface_reset(),
                "{vendor:04x}:{product:04x}"
            );
            assert_eq!(
                default.interface_reset_tier(),
                InterfaceResetTier::PlayOut,
                "{vendor:04x}:{product:04x}"
            );
            assert_eq!(
                resolved(source_backed.clone(), vendor, product).interface_reset_tier(),
                InterfaceResetTier::Reset,
                "{vendor:04x}:{product:04x}"
            );
        }
        // A row without the flag (TEAC UD-301, quirks.c) and no row at all.
        for (vendor, product) in [(0x0644, 0x804a), (0x2fc6, 0xf0ff)] {
            for config in [DacConfig::default(), source_backed.clone()] {
                assert_eq!(
                    resolved(config, vendor, product).interface_reset_tier(),
                    InterfaceResetTier::Off
                );
            }
        }
    }

    // A behaviour-changing flag still needs SourceBacked.
    #[test]
    fn the_default_config_keeps_behaviour_changing_flags_off() {
        // Sony NW-A45, SET_IFACE_FIRST (quirks.c:2576-2577).
        let sony = resolved(DacConfig::default(), 0x054c, 0x0b8c);
        assert!(!sony.has(Quirk::SetInterfaceFirst));
        // MOONDROP DAWN PRO2, DSD_RAW (quirks.c:2859-2860).
        let dawn = resolved(DacConfig::default(), 0x35d8, 0x011d);
        assert!(!dawn.has(Quirk::RawDsd32Be));
        let source_backed = DacConfig {
            quirk_policy: QuirkPolicy::SourceBacked,
            ..DacConfig::default()
        };
        assert!(resolved(source_backed.clone(), 0x054c, 0x0b8c).has(Quirk::SetInterfaceFirst));
        assert!(resolved(source_backed, 0x35d8, 0x011d).has(Quirk::RawDsd32Be));
    }

    // GET_SAMPLE_RATE (clock.c:495-498): the UAC1 read-back is skipped by
    // default and the acknowledged SET is admitted only in the unverified
    // tier, with require_verified_rate on; DSD/DoP, a multiplied clock and
    // Quirk::RequireVerifiedRate still refuse.
    #[test]
    fn a_get_sample_rate_device_is_admitted_unverified_by_default() {
        let dragonfly = resolved(DacConfig::default(), 0x21b4, 0x0081);
        assert!(dragonfly.require_verified_rate());
        assert!(dragonfly.has(Quirk::SkipSampleRateReadback));
        assert!(dragonfly.allow_unusable_clock_readback(true, true, true, None, false, false));
        assert!(!dragonfly.allow_unusable_clock_readback(true, true, true, None, true, false));
        assert!(!dragonfly.allow_unusable_clock_readback(true, true, true, None, false, true));
        // UAC1 only, as before.
        assert!(!dragonfly.allow_unusable_clock_readback(false, true, true, None, false, false));
        let strict = DacConfig {
            quirks: vec![crate::config::QuirkOverride {
                vendor_id: 0x21b4,
                product_id: 0x0081,
                name_contains: None,
                quirks: vec![Quirk::RequireVerifiedRate],
            }],
            ..DacConfig::default()
        };
        assert!(!resolved(strict, 0x21b4, 0x0081)
            .allow_unusable_clock_readback(true, true, true, None, false, false));
    }
}
