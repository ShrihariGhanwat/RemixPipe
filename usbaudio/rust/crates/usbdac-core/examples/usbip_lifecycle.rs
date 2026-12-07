//! Focused Linux usbfs lifecycle probe for the synthetic USB/IP audio fixture.
//! Usage: usbip_lifecycle /dev/bus/usb/BBB/DDD <mode>, one of the modes in
//! .github/usb-lifecycle/README.md (normal, duplex, retire, dop-seek, ...).
#![cfg_attr(not(target_os = "linux"), allow(unused))]

#[cfg(target_os = "linux")]
mod linux {
    use std::{
        fs::OpenOptions,
        os::fd::AsRawFd,
        sync::Arc,
        thread,
        time::{Duration, Instant},
    };
    use usbdac_core::{
        ClockReadbackPolicy, CompatibilityFallbackTier, Dac, DacConfig, DacEvent, DeviceInfo,
        Error, LinkSpeed, Quirk, QuirkOverride, RatePolicy, StreamRequest, SyncKind, UacVersion,
    };

    const VID: u16 = 0x1209;
    const PID: u16 = 0xdaca;
    #[repr(C)]
    struct Control {
        kind: u8,
        request: u8,
        value: u16,
        index: u16,
        length: u16,
        timeout: u32,
        data: *mut u8,
    }

    fn control(
        fd: i32,
        kind: u8,
        request: u8,
        value: u16,
        index: u16,
        data: &mut [u8],
    ) -> std::io::Result<usize> {
        let mut c = Control {
            kind,
            request,
            value,
            index,
            length: data.len() as u16,
            timeout: 1000,
            data: data.as_mut_ptr(),
        };
        let result = unsafe { libc::ioctl(fd, 0xc0185500u32 as _, &mut c) };
        if result < 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(result as usize)
        }
    }
    fn alt(fd: i32) -> Result<u8, Box<dyn std::error::Error>> {
        let mut value = [0xff];
        assert_eq!(control(fd, 0x81, 10, 0, 1, &mut value)?, 1);
        Ok(value[0])
    }
    fn claim(fd: i32, interface: u32, acquire: bool) -> std::io::Result<()> {
        let command = if acquire {
            0x8004550fu32
        } else {
            0x80045510u32
        };
        if unsafe { libc::ioctl(fd, command as _, &interface) } != 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
    fn power(fd: i32) -> Result<u8, Box<dyn std::error::Error>> {
        let mut state = [0xff];
        assert_eq!(control(fd, 0xa1, 1, 0x0200, 0x0a00, &mut state)?, 1);
        Ok(state[0])
    }

    fn badd(
        dac: &Dac,
        fd: i32,
        caps: &usbdac_core::Capabilities,
    ) -> Result<(), Box<dyn std::error::Error>> {
        assert_eq!(caps.uac_version, UacVersion::V3);
        assert_eq!(caps.link_speed, LinkSpeed::High);
        assert_eq!(caps.pcm_sample_rates, [48_000]);
        assert!(matches!(
            dac.negotiate(&StreamRequest::pcm(96_000, 2, 16)),
            Err(Error::Unsupported { .. })
        ));
        let format = dac.negotiate(
            &StreamRequest::pcm(44_100, 2, 16).with_rate_policy(RatePolicy::NearestSupported),
        )?;
        assert_eq!(
            (
                format.sample_rate,
                format.channels,
                format.valid_bits,
                format.subslot_bytes,
                format.interface_number,
                format.alt_setting,
                format.endpoint_address
            ),
            (48_000, 2, 16, 2, 1, 1, 1)
        );
        assert!(
            format.explicit_feedback,
            "BADD profile must expose feedback"
        );
        println!("BADD_FORMAT {format:?}");
        let stream = dac.open_stream(
            &format,
            Arc::new(|event: DacEvent| eprintln!("EVENT {event:?}")),
        )?;
        assert_eq!(alt(fd)?, 1);
        let mut pcm = Vec::with_capacity(4800 * 4);
        for i in 0..4800i32 {
            let v = (((i % 96) - 48) * 20) as i16;
            pcm.extend_from_slice(&v.to_le_bytes());
            pcm.extend_from_slice(&(-v).to_le_bytes());
        }
        for _ in 0..3 {
            stream.write(&pcm)?;
        }
        stream.play()?;
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(3)
            && (stream.played_frames() == 0
                || stream.stats().completed_transfers == 0
                || stream.stats().feedback_reports == 0)
        {
            let n = stream.writable_bytes().min(pcm.len());
            if n >= 4 {
                stream.write(&pcm[..n - n % 4])?;
            }
            thread::sleep(Duration::from_millis(2));
        }
        let stats = stream.stats();
        println!("BADD_PCM_STATS {stats:?}");
        assert!(
            stats.played_frames > 0 && stats.completed_transfers > 0 && stats.feedback_reports > 0,
            "BADD playback or feedback has no real completions"
        );
        stream.close()?;
        Ok(())
    }

    fn full_uac3(
        dac: Dac,
        fd: i32,
        caps: &usbdac_core::Capabilities,
        volatile: bool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        use usbdac_core::routing::{
            ControlKey, Entity, RouteEdit, RouteValue, RoutingHandBackOutcome,
        };
        assert_eq!(caps.uac_version, UacVersion::V3);
        assert_eq!(caps.link_speed, LinkSpeed::High);
        let key = ControlKey::Selector(Entity {
            interface: 0,
            id: 8,
        });
        assert_eq!(power(fd)?, 2, "initial power must be D2");
        let snapshot = dac.routing_discover_powered()?;
        println!("UAC3_ROUTING snapshot={snapshot:?}");
        assert_eq!(snapshot.configuration(), 3);
        assert_eq!(power(fd)?, 2, "discovery must restore D2");
        assert_eq!(
            dac.routing_read_powered(&snapshot, key)?,
            RouteValue::SelectorPin(1)
        );
        assert_eq!(power(fd)?, 2, "read must restore D2");
        let report = dac.routing_apply_powered(
            &snapshot,
            &[RouteEdit {
                key,
                expected: RouteValue::SelectorPin(1),
                value: RouteValue::SelectorPin(2),
            }],
        )?;
        assert_eq!(report.changed, vec![key]);
        let applied = out_of_band("snapshot")?;
        assert!(
            applied.contains("selector=[2]"),
            "fixture selector was not written: {applied}"
        );
        assert!(
            applied.contains(if volatile {
                "selector_state=1"
            } else {
                "selector_state=2"
            }),
            "unexpected fixture selector after D2: {applied}"
        );
        assert_eq!(power(fd)?, 2, "apply must restore D2");
        let updated = dac.routing_discover_powered()?;
        assert_eq!(
            dac.routing_read_powered(&updated, key)?,
            RouteValue::SelectorPin(if volatile { 1 } else { 2 }),
            "selector readback must reflect the fixture's D2 behavior"
        );
        assert_eq!(power(fd)?, 2);
        dac.close()?;
        assert!(Dac::await_usb_retirement(Duration::from_secs(3)));
        let hand_back = snapshot
            .hand_back_report()
            .ok_or("missing routing hand-back report")?;
        println!("UAC3_HAND_BACK {hand_back:?}");
        if !volatile {
            assert!(
                hand_back
                    .controls
                    .contains(&(key, RoutingHandBackOutcome::Restored)),
                "selector hand-back was not verified"
            );
        }
        assert_eq!(power(fd)?, 2, "final power must be D2");
        assert!(
            out_of_band("snapshot")?.contains("selector_state=1"),
            "fixture selector was not restored"
        );
        assert_eq!(alt(fd)?, 0);
        for interface in [1, 0] {
            claim(fd, interface, false)?;
        }
        println!("USBIP_LIFECYCLE_PASS mode=full-uac3 selector=restored power=D2 retired=true");
        Ok(())
    }

    // Full UAC3 whose clock RANGE lists only 48 kHz behind a powered route that
    // cannot certify a live refusal. The cached model excludes 44.1 kHz, so the
    // ranked loop and the playback candidates must skip it without any USB request,
    // as ALSA never offers a rate absent from its format table (pcm.c hw_rule_rate).
    fn full_uac3_nearest(
        dac: Dac,
        fd: i32,
        caps: &usbdac_core::Capabilities,
    ) -> Result<(), Box<dyn std::error::Error>> {
        use usbdac_core::playback::PlaybackPolicy;
        assert_eq!(caps.uac_version, UacVersion::V3);
        assert_eq!(caps.link_speed, LinkSpeed::High);
        let mut rates = caps.pcm_sample_rates.clone();
        rates.sort_unstable();
        rates.dedup();
        assert_eq!(rates, [48_000], "unexpected full-UAC3 fixture rates");
        let no_44k = |snapshot: &str| -> Result<(), Box<dyn std::error::Error>> {
            let sets = snapshot.split(';').next().ok_or("missing rate snapshot")?;
            if sets
                .split(|c: char| !c.is_ascii_digit())
                .any(|v| v == "44100")
            {
                return Err(format!("model-excluded 44100 Hz was programmed: {snapshot}").into());
            }
            Ok(())
        };
        out_of_band("reset")?;
        let format = dac.negotiate(
            &StreamRequest::pcm(44_100, 2, 16).with_rate_policy(RatePolicy::NearestSupported),
        )?;
        assert_eq!(
            (format.sample_rate, format.channels, format.valid_bits),
            (48_000, 2, 16)
        );
        let negotiated = out_of_band("snapshot")?;
        no_44k(&negotiated)?;
        out_of_band("reset")?;
        let decision = dac.resolve_playback(
            &StreamRequest::pcm(44_100, 2, 16),
            &PlaybackPolicy::default(),
        )?;
        assert_eq!(decision.format.sample_rate, 48_000);
        assert_eq!(decision.candidates[0], StreamRequest::pcm(44_100, 2, 16));
        assert!(
            matches!(decision.exact_refusal, Some(Error::Unsupported { .. })),
            "the skipped exact source must report a typed refusal: {:?}",
            decision.exact_refusal
        );
        let resolved = out_of_band("snapshot")?;
        no_44k(&resolved)?;
        println!(
            "NEGOTIATE_CASE mode=full-uac3-nearest requested=44100 actual=48000 resolve=48000 attempted={} negotiate={negotiated} resolve_snapshot={resolved}",
            decision.attempted_candidates
        );
        assert_eq!(alt(fd)?, 0);
        dac.close()?;
        assert!(Dac::await_usb_retirement(Duration::from_secs(3)));
        assert_eq!(alt(fd)?, 0);
        for interface in [1, 0] {
            claim(fd, interface, false)?;
        }
        println!("USBIP_LIFECYCLE_PASS mode=full-uac3-nearest retired=true");
        Ok(())
    }

    fn vendor(fd: i32, value: u16) -> Result<(), Box<dyn std::error::Error>> {
        assert_eq!(control(fd, 0x40, 0x5a, value, 0, &mut [])?, 0);
        Ok(())
    }
    fn vendor_status(fd: i32) -> Result<u8, Box<dyn std::error::Error>> {
        let mut status = [0u8];
        assert_eq!(control(fd, 0xc0, 0x5a, 0, 0, &mut status)?, 1);
        Ok(status[0])
    }
    fn out_of_band(action: &str) -> Result<String, Box<dyn std::error::Error>> {
        let port = std::env::var("USBDAC_USBIP_PORT")?;
        let _: u16 = port.parse()?;
        let output = std::process::Command::new("/fixture/usbip_uac")
            .args(["--control", action, "--port", &port])
            .output()?;
        if !output.status.success() {
            return Err(format!(
                "fixture control {action} failed: {}",
                String::from_utf8_lossy(&output.stderr)
            )
            .into());
        }
        Ok(String::from_utf8(output.stdout)?.trim().to_string())
    }
    fn wait_status(fd: i32, mask: u8) -> Result<u8, Box<dyn std::error::Error>> {
        let start = Instant::now();
        loop {
            let status = vendor_status(fd)?;
            if status & mask == mask {
                return Ok(status);
            }
            if start.elapsed() >= Duration::from_secs(5) {
                return Err(
                    format!("fixture status {status:#04x} did not reach {mask:#04x}").into(),
                );
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
    fn test_pcm() -> Vec<u8> {
        let mut pcm = Vec::with_capacity(4800 * 4);
        for i in 0..4800i32 {
            let v = (((i % 96) - 48) * 20) as i16;
            pcm.extend_from_slice(&v.to_le_bytes());
            pcm.extend_from_slice(&(-v).to_le_bytes());
        }
        pcm
    }
    fn feed(stream: &usbdac_core::DacStream, pcm: &[u8]) -> Result<(), Box<dyn std::error::Error>> {
        let n = stream.writable_bytes().min(pcm.len());
        if n >= 4 {
            stream.write(&pcm[..n - n % 4])?;
        }
        Ok(())
    }
    fn duplex(dac: Dac, fd: i32) -> Result<(), Box<dyn std::error::Error>> {
        use usbdac_core::{CaptureRequest, CaptureState};
        let format = dac.negotiate(&StreamRequest::pcm(48_000, 2, 16))?;
        let request = CaptureRequest {
            sample_rate: 48_000,
            channels: 2,
            valid_bits: 16,
            channel_map: None,
        };
        let (playback, capture) = dac.open_duplex(
            &format,
            &request,
            48_000,
            Arc::new(|e: DacEvent| eprintln!("EVENT {e:?}")),
        )?;
        assert_eq!(
            (capture.interface_number(), capture.endpoint_address()),
            (3, 0x82)
        );
        let pcm = test_pcm();
        for _ in 0..3 {
            playback.write(&pcm)?;
        }
        playback.play()?;
        let start = Instant::now();
        let mut received = [0u8; 4096];
        let mut marker_frames = 0;
        while start.elapsed() < Duration::from_secs(5) && marker_frames == 0 {
            feed(&playback, &pcm)?;
            let frames = capture.read(&mut received)?;
            if frames > 0 {
                assert!(
                    received[..frames * 4]
                        .chunks_exact(4)
                        .all(|frame| frame == [0x34, 0x12, 0xcc, 0xed]),
                    "unexpected capture payload"
                );
                marker_frames = frames;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(marker_frames > 0, "no actual capture marker");
        println!("DUPLEX_CAPTURE_MARKER frames={marker_frames}");
        out_of_band("mixed")?;
        let mixed_start = Instant::now();
        while mixed_start.elapsed() < Duration::from_secs(5) {
            feed(&playback, &pcm)?;
            let frames = capture.read(&mut received)?;
            assert!(
                received[..frames * 4]
                    .chunks_exact(4)
                    .all(|frame| frame == [0x34, 0x12, 0xcc, 0xed]),
                "invalid packet leaked into capture"
            );
            let stats = capture.stats();
            if stats.short_packets > 0 && stats.failed_packets > 0 && stats.malformed_packets > 0 {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        let mixed_stats = capture.stats();
        assert!(
            mixed_stats.short_packets > 0
                && mixed_stats.failed_packets > 0
                && mixed_stats.malformed_packets > 0,
            "mixed packet statuses not observed: {mixed_stats:?}"
        );
        println!("DUPLEX_MIXED_PACKETS {mixed_stats:?}");
        vendor(fd, 1)?;
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(5) && capture.state() == CaptureState::Active {
            feed(&playback, &pcm)?;
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(capture.state(), CaptureState::Failed);
        assert!(
            capture.last_error().is_some(),
            "capture failure must preserve an error"
        );
        assert_ne!(
            vendor_status(fd)? & 8,
            0,
            "fixture did not deliver capture fault"
        );
        let before = playback.played_frames();
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(5) && playback.played_frames() <= before {
            feed(&playback, &pcm)?;
            thread::sleep(Duration::from_millis(5));
        }
        let after = playback.played_frames();
        assert!(
            after > before,
            "playback stopped after independent capture failure"
        );
        println!(
            "DUPLEX_ISOLATION_PASS before={before} after={after} error={:?}",
            capture.last_error()
        );
        capture.close()?;
        playback.close()?;
        let retirement = dac.retirement();
        dac.close()?;
        assert!(retirement.wait(Duration::from_secs(3)));
        assert_eq!(alt(fd)?, 0);
        for interface in [3, 2, 1, 0] {
            claim(fd, interface, false)?;
        }
        println!("USBIP_LIFECYCLE_PASS mode=duplex retired=true");
        Ok(())
    }
    fn retire(dac: Dac, fd: i32) -> Result<(), Box<dyn std::error::Error>> {
        let format = dac.negotiate(&StreamRequest::pcm(48_000, 2, 16))?;
        let playback =
            dac.open_stream(&format, Arc::new(|e: DacEvent| eprintln!("EVENT {e:?}")))?;
        let pcm = test_pcm();
        for _ in 0..3 {
            playback.write(&pcm)?;
        }
        playback.play()?;
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(5) && playback.played_frames() == 0 {
            feed(&playback, &pcm)?;
            thread::sleep(Duration::from_millis(5));
        }
        assert!(playback.played_frames() > 0, "playback never completed");
        let token = dac.retirement();
        vendor(fd, 1)?;
        let status = wait_status(fd, 2)?;
        println!("RETIRE_HELD status={status:#04x}");
        let start = Instant::now();
        let result = dac.close();
        let elapsed = start.elapsed();
        println!(
            "RETIRE_CLOSE result={result:?} elapsed_ms={}",
            elapsed.as_millis()
        );
        assert!(
            matches!(result, Err(Error::Transfer(_))),
            "close must report timeout: {result:?}"
        );
        assert!(
            elapsed >= Duration::from_millis(2500),
            "close returned before its actual timeout: {elapsed:?}"
        );
        assert!(
            !token.wait(Duration::ZERO),
            "owner retired while URB unlink was held"
        );
        let status: u8 = out_of_band("status")?.parse()?;
        assert_eq!(
            status & 0x14,
            0x14,
            "unlink must be held and AS1 active: {status:#04x}"
        );
        println!("RETIRE_PENDING elapsed_ms={}", elapsed.as_millis());
        out_of_band("release")?;
        assert!(
            token.wait(Duration::from_secs(10)),
            "owner did not retire after unlink release"
        );
        assert_eq!(alt(fd)?, 0, "retired owner did not restore alt zero");
        drop(playback);
        for interface in [1, 0] {
            claim(fd, interface, false)?;
        }
        println!("USBIP_LIFECYCLE_PASS mode=retire retired=true alt=0");
        Ok(())
    }

    fn reconfigure(dac: Dac, fd: i32) -> Result<(), Box<dyn std::error::Error>> {
        use usbdac_core::StreamState;
        let listener = Arc::new(|e: DacEvent| eprintln!("EVENT {e:?}"));
        let initial = dac.negotiate(&StreamRequest::pcm(96_000, 2, 16))?;
        assert_eq!(
            (
                initial.sample_rate,
                initial.interface_number,
                initial.alt_setting
            ),
            (96_000, 1, 1)
        );
        let previous = dac.open_stream(&initial, listener.clone())?;
        let pcm = test_pcm();
        for _ in 0..3 {
            previous.write(&pcm)?;
        }
        previous.play()?;
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(5) && previous.played_frames() == 0 {
            feed(&previous, &pcm)?;
            thread::sleep(Duration::from_millis(5));
        }
        assert!(
            previous.played_frames() > 0,
            "original playback never completed"
        );
        out_of_band("reset")?;
        println!("RECONFIGURE_PHASE_BEGIN from=96000 to=48000");
        let request = StreamRequest::pcm(48_000, 2, 16);
        let replacement = dac.reconfigure_stream_candidates(
            &previous,
            &[request],
            listener,
            Duration::from_secs(3),
        )?;
        println!("RECONFIGURE_PHASE_END from=96000 to=48000");
        assert!(
            replacement.rollback_cause.is_none(),
            "unexpected rollback: {:?}",
            replacement.rollback_cause
        );
        assert_eq!(previous.state(), StreamState::Closed);
        assert_eq!(replacement.stream.state(), StreamState::Paused);
        assert_eq!(replacement.stream.format().sample_rate, 48_000);
        assert_eq!(replacement.stream.played_frames(), 0);
        assert_eq!(alt(fd)?, 1);
        let transitions = out_of_band("snapshot")?;
        let alt_history = transitions
            .split("alts=[")
            .nth(1)
            .ok_or("missing alternate history")?
            .split(']')
            .next()
            .ok_or("missing alternate terminator")?;
        let unlink_count: u64 = transitions
            .split("unlinks=")
            .nth(1)
            .ok_or("missing unlink count")?
            .parse()?;
        assert!(
            unlink_count <= 16,
            "more than one bounded transfer set cancelled: {transitions}"
        );
        let mut alts: Vec<_> = alt_history.split(", ").collect();
        alts.dedup();
        assert_eq!(
            alts,
            ["0", "1"],
            "unexpected alternate transitions: {transitions}"
        );
        // USB-level count of the live 96 -> 48 kHz replacement on interface 1 and
        // clock 16. ALSA's UAC2 prepare deselects the alternate first, writes the
        // rate, and enables the alternate last (sound/usb/endpoint.c
        // snd_usb_endpoint_prepare:1498-1530, endpoint_set_interface:917-951).
        // ALSA elides a SET_INTERFACE to the alternate it already holds
        // (endpoint.c:926-927); usbdac re-asserts alt 0 at stop, before and after
        // the read-only negotiation and before activation, which is idempotent.
        let sequence = out_of_band("sequence")?;
        let writes: Vec<_> = sequence
            .strip_prefix("seq=[")
            .and_then(|rest| rest.strip_suffix(']'))
            .ok_or("missing write sequence")?
            .split(", ")
            .collect();
        let count = |w: &str| writes.iter().filter(|x| **x == w).count();
        assert_eq!(
            (
                count("alt0"),
                count("alt1"),
                count("rate48000"),
                writes.len()
            ),
            (4, 1, 2, 7),
            "unexpected replacement write counts: {sequence}"
        );
        assert_eq!(
            writes.first(),
            Some(&"alt0"),
            "old alternate not deselected first: {sequence}"
        );
        assert_eq!(
            writes.last(),
            Some(&"alt1"),
            "alternate not enabled last: {sequence}"
        );
        assert!(
            !writes
                .iter()
                .any(|w| w.starts_with("rate") && *w != "rate48000"),
            "a rate other than 48 kHz was written: {sequence}"
        );
        // Fresh post-replacement evidence: the DAC's clock reads back 48 kHz at alt 1.
        let mut current = [0u8; 4];
        assert_eq!(control(fd, 0xa1, 1, 0x0100, 0x1000, &mut current)?, 4);
        assert_eq!(u32::from_le_bytes(current), 48_000);
        println!(
            "RECONFIGURE_USB_WRITES {sequence} clock_readback=48000 alt={}",
            alt(fd)?
        );
        let stream = replacement.stream;
        for _ in 0..3 {
            stream.write(&pcm)?;
        }
        stream.play()?;
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(5)
            && (stream.played_frames() == 0 || stream.stats().completed_transfers == 0)
        {
            feed(&stream, &pcm)?;
            thread::sleep(Duration::from_millis(5));
        }
        assert!(
            stream.played_frames() > 0 && stream.stats().completed_transfers > 0,
            "replacement playback never completed"
        );
        let stats = stream.stats();
        assert!(stats.played_frames <= stats.frames_written);
        assert!(stats.queued_frames <= stats.frames_written);
        assert!(
            stats.underruns <= 50,
            "USB/IP replacement exceeded 50 underruns: {stats:?}"
        );
        let mut current = [0u8; 4];
        assert_eq!(control(fd, 0xa1, 1, 0x0100, 0x1000, &mut current)?, 4);
        assert_eq!(
            u32::from_le_bytes(current),
            48_000,
            "clock drifted during replacement playback"
        );
        let fixture_stats = out_of_band("snapshot")?;
        assert!(
            !fixture_stats.contains("out_completions=0"),
            "replacement has no completed OUT URB: {fixture_stats}"
        );
        println!(
            "RECONFIGURE_PLAYBACK_PASS stats={stats:?} underrun_limit=50 fixture={fixture_stats}"
        );
        stream.close()?;
        let retirement = dac.retirement();
        dac.close()?;
        assert!(retirement.wait(Duration::from_secs(3)));
        assert_eq!(alt(fd)?, 0);
        for interface in [1, 0] {
            claim(fd, interface, false)?;
        }
        println!("USBIP_LIFECYCLE_PASS mode=reconfigure retired=true alt=0");
        Ok(())
    }

    /// DoP resolution through the production resolve_playback, transport and
    /// PlaybackStream. DoP v1.1 carries 16 DSD bits per channel per carrier frame,
    /// so a DoP carrier of another depth or channel count is a repack (H1), and an
    /// exact DoP shape absent from the descriptors is never attempted (H2).
    fn dop_resolution(dac: Dac, fd: i32, mode: &str) -> Result<(), Box<dyn std::error::Error>> {
        use usbdac_core::playback::{PlaybackFidelity, PlaybackPolicy, PlaybackTransform};
        use usbdac_core::Encoding;
        let confirmed = PlaybackPolicy {
            dop_confirmed: true,
            ..PlaybackPolicy::default()
        };
        let caps = dac.capabilities()?;
        assert!(
            caps.exclusion_snapshot_complete,
            "the fixture descriptor snapshot must be complete"
        );
        let source = StreamRequest::dop(2_822_400, if mode == "dop-stereo24" { 1 } else { 2 });
        if mode == "dop-carrier32" {
            // H2: 24-bit DoP on a 32-bit-only DAC reaches the 32-bit carrier.
            let widened = dac.resolve_playback(&source, &confirmed)?;
            println!(
                "DOP_DECISION mode={mode} case=widen transform={:?} fidelity={:?} bits={} preflight={:?}",
                widened.transform, widened.fidelity, widened.format.valid_bits, widened.source_preflight_refusal
            );
            assert!(widened.source_preflight_refusal.is_some());
            assert_eq!(widened.format.encoding, Encoding::DoP);
            assert_eq!(widened.format.valid_bits, 32);
            assert_eq!(
                widened.transform,
                PlaybackTransform::DopRepack { target_channels: 2 }
            );
        }
        let policy = if mode == "dop-carrier32" {
            // H1: the review's smallest case.
            PlaybackPolicy {
                allowed_pcm_depths: Some(vec![32]),
                ..confirmed.clone()
            }
        } else {
            confirmed.clone()
        };
        out_of_band("reset")?;
        let decision = dac.resolve_playback(&source, &policy)?;
        println!(
            "DOP_DECISION mode={mode} transform={:?} fidelity={:?} format={:?}/{}ch/{}bit preflight={:?} attempted={}",
            decision.transform,
            decision.fidelity,
            decision.format.encoding,
            decision.format.channels,
            decision.format.valid_bits,
            decision.source_preflight_refusal,
            decision.attempted_candidates
        );
        if mode == "dop-no-carrier" {
            // H2: confirmed DoP on a DAC that cannot carry it falls back like unconfirmed.
            assert!(decision.source_preflight_refusal.is_some());
            assert_eq!(decision.format.encoding, Encoding::Pcm);
            assert!(matches!(
                decision.transform,
                PlaybackTransform::DsdToPcm {
                    dop_input: true,
                    ..
                }
            ));
            let unconfirmed = dac.resolve_playback(&source, &PlaybackPolicy::default())?;
            assert_eq!(unconfirmed.format, decision.format);
        } else {
            assert_eq!(decision.format.encoding, Encoding::DoP);
            assert_eq!(decision.format.channels, 2);
            assert_eq!(
                decision.transform,
                PlaybackTransform::DopRepack { target_channels: 2 }
            );
            assert_eq!(
                decision.fidelity,
                if source.channels == 2 {
                    PlaybackFidelity::BitExact
                } else {
                    PlaybackFidelity::Lossless
                }
            );
            assert_eq!(decision.attempted_candidates, 1);
        }
        let mut stream = dac.open_playback(&decision, Arc::new(|_| {}))?;
        let channels = usize::from(source.channels);
        let frame = decision.source_frame_bytes;
        let mut next = 0usize;
        let mut chunk = Vec::new();
        let start = Instant::now();
        let mut started = false;
        while start.elapsed() < Duration::from_secs(3)
            && (stream.played_frames() == 0 || stream.stats().completed_transfers == 0)
        {
            let frames = stream.writable_bytes() / frame;
            if frames > 0 {
                chunk.clear();
                for i in next..next + frames {
                    let marker = if i % 2 == 0 { 0x05 } else { 0xfa };
                    for _ in 0..channels {
                        chunk.extend_from_slice(&[0x69, 0x69, marker]);
                    }
                }
                next += stream.write(&chunk)? / frame;
            }
            if !started && next > 0 {
                stream.play()?;
                started = true;
            }
            thread::sleep(Duration::from_millis(2));
        }
        let stats = stream.target_stats();
        let snapshot = out_of_band("snapshot")?;
        println!("DOP_STATS mode={mode} source_frames={next} {stats:?} {snapshot}");
        assert!(
            stats.played_frames > 0 && stats.completed_transfers > 0,
            "no DoP-resolved completions"
        );
        let rates = snapshot.split(';').next().ok_or("missing rate snapshot")?;
        let carrier_set = rates
            .split(|c: char| !c.is_ascii_digit())
            .any(|v| v == "176400");
        // The carrier DACs clock 176.4 kHz; the exact carrier is never set on a DAC without one.
        assert_eq!(carrier_set, mode != "dop-no-carrier", "{snapshot}");
        if mode != "dop-no-carrier" {
            assert!(stats.payload_verified, "the DoP payload must audit clean");
        }
        stream.close()?;
        assert_eq!(alt(fd)?, 0, "stream teardown must restore alternate zero");
        let retirement = dac.retirement();
        dac.close()?;
        assert!(retirement.wait(Duration::from_secs(3)));
        assert_eq!(alt(fd)?, 0);
        for interface in [1, 0] {
            claim(fd, interface, false)?;
        }
        println!("USBIP_LIFECYCLE_PASS mode={mode} alt=0 retired=true");
        Ok(())
    }

    type Probe = Result<(), Box<dyn std::error::Error>>;
    type Fixture = std::collections::HashMap<String, String>;
    /// (unit, channel, raw value) as the fixture reports it.
    type UnitValue = (u8, u8, i16);

    /// The grounding-fix devices' VID:PID. The vendor identities select exact
    /// ALSA quirk rows and exist only inside the disposable test guest.
    fn identity(mode: &str) -> (u16, u16) {
        match mode {
            "pcm2702-volume" => (0x08bb, 0x2702),
            "uac1-capture-no-rate-get" => (0x046d, 0x08e5),
            "maudio-be" => (0x0763, 0x2003),
            _ => (VID, PID),
        }
    }
    const GROUNDING_MODES: [&str; 8] = [
        "fs-uac1-async-fb3",
        "uac2-fixed-clock",
        "pcm2702-volume",
        "fanout-volume",
        "bare-listener-volume",
        "uac1-capture-no-rate-get",
        "dop-seek",
        "maudio-be",
    ];

    /// What the fixture saw at the USB boundary (`usbip_uac --control grounding`).
    fn fixture() -> Result<Fixture, Box<dyn std::error::Error>> {
        let line = out_of_band("grounding")?;
        Ok(line
            .split(';')
            .filter_map(|pair| pair.split_once('='))
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect())
    }
    fn field<'a>(state: &'a Fixture, key: &str) -> Result<&'a str, Box<dyn std::error::Error>> {
        state
            .get(key)
            .map(String::as_str)
            .ok_or_else(|| format!("fixture report lacks {key}").into())
    }
    fn number(state: &Fixture, key: &str) -> Result<u64, Box<dyn std::error::Error>> {
        Ok(field(state, key)?.parse()?)
    }
    fn items<'a>(
        state: &'a Fixture,
        key: &str,
    ) -> Result<Vec<&'a str>, Box<dyn std::error::Error>> {
        Ok(field(state, key)?
            .split(',')
            .filter(|item| !item.is_empty())
            .collect())
    }
    /// `unit.channel:raw` entries, in order.
    fn unit_values(
        state: &Fixture,
        key: &str,
    ) -> Result<Vec<UnitValue>, Box<dyn std::error::Error>> {
        items(state, key)?
            .into_iter()
            .map(|item| {
                let (place, raw) = item.split_once(':').ok_or("bad unit entry")?;
                let (unit, channel) = place.split_once('.').ok_or("bad unit entry")?;
                Ok((unit.parse()?, channel.parse()?, raw.parse()?))
            })
            .collect()
    }
    fn level(state: &Fixture, unit: u8, channel: u8) -> Result<i16, Box<dyn std::error::Error>> {
        unit_values(state, "volume")?
            .into_iter()
            .find(|(u, c, _)| (*u, *c) == (unit, channel))
            .map(|(_, _, raw)| raw)
            .ok_or_else(|| format!("fixture has no FU{unit} channel {channel}").into())
    }

    /// Writes `frame` repeatedly and plays until `done` or `secs` pass.
    fn play_until(
        stream: &usbdac_core::DacStream,
        frame: &[u8],
        secs: u64,
        done: impl Fn(&usbdac_core::DacStream) -> bool,
    ) -> Probe {
        let chunk = frame.repeat(4800);
        for _ in 0..3 {
            stream.write(&chunk)?;
        }
        stream.play()?;
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(secs) && !done(stream) {
            let n = stream.writable_bytes().min(chunk.len());
            let n = n - n % frame.len();
            if n > 0 {
                stream.write(&chunk[..n])?;
            }
            thread::sleep(Duration::from_millis(2));
        }
        Ok(())
    }
    fn finish(dac: Dac, fd: i32, mode: &str) -> Probe {
        let retirement = dac.retirement();
        dac.close()?;
        assert!(
            retirement.wait(Duration::from_secs(3)),
            "{mode}: retirement"
        );
        assert_eq!(alt(fd)?, 0, "{mode}: alternate zero after close");
        for interface in [1, 0] {
            claim(fd, interface, false)?;
        }
        Ok(())
    }
    const STEREO_S16: [u8; 4] = [0x34, 0x12, 0x78, 0x56];

    /// ISO-1: a full-speed UAC1 asynchronous sink whose feedback endpoint
    /// declares wMaxPacketSize 3 (Audio 1.0 §3.7.2.2). usb_submit_urb refuses an
    /// iso packet longer than that with -EMSGSIZE, so every feedback request the
    /// fixture receives was accepted by the kernel; ALSA requests
    /// min(4, wMaxPacketSize) (endpoint.c prepare_inbound_urb).
    fn fs_uac1_async_fb3(dac: Dac, fd: i32) -> Probe {
        let caps = dac.capabilities()?;
        assert_eq!(
            (caps.uac_version, caps.link_speed),
            (UacVersion::V1, LinkSpeed::Full)
        );
        let format = dac.negotiate(&StreamRequest::pcm(48_000, 2, 16))?;
        assert_eq!(format.sync_type, SyncKind::Asynchronous);
        assert_eq!(format.link_speed, LinkSpeed::Full);
        assert!(
            format.explicit_feedback,
            "the 0x81 feedback endpoint must be used"
        );
        out_of_band("reset")?;
        let stream = dac.open_stream(&format, Arc::new(|e: DacEvent| eprintln!("EVENT {e:?}")))?;
        assert_eq!(alt(fd)?, 1);
        play_until(&stream, &STEREO_S16, 5, |s| {
            let stats = s.stats();
            stats.played_frames > 0 && stats.feedback_reports >= 8 && stats.feedback_locked
        })?;
        let stats = stream.stats();
        let state = fixture()?;
        println!(
            "FB3_STATS feedback_reports={} locked={} rate={:?} played={} fixture_fb_lengths={}",
            stats.feedback_reports,
            stats.feedback_locked,
            stats.feedback_rate_hz,
            stats.played_frames,
            field(&state, "fb_lengths")?
        );
        assert!(
            stats.played_frames > 0 && stats.completed_transfers > 0,
            "playback never ran"
        );
        assert!(stats.feedback_reports > 0, "no feedback report decoded");
        assert!(stats.feedback_locked, "feedback did not lock: {stats:?}");
        let rate = stats.feedback_rate_hz.ok_or("no feedback rate")?;
        assert!(
            (rate - 48_000.0).abs() < 48.0,
            "10.14 feedback decoded as {rate} Hz"
        );
        let lengths = items(&state, "fb_lengths")?;
        assert_eq!(lengths.len(), 1, "feedback packet lengths: {lengths:?}");
        let (length, count) = lengths[0].split_once(':').ok_or("bad length entry")?;
        assert_eq!(length, "3", "every feedback request must be 3 bytes");
        assert!(count.parse::<u64>()? > 0);
        stream.close()?;
        finish(dac, fd, "fs-uac1-async-fb3")?;
        println!(
            "USBIP_LIFECYCLE_PASS mode=fs-uac1-async-fb3 feedback_request_bytes=3 locked=true"
        );
        Ok(())
    }

    /// CLK-1: a clock source whose SAM_FREQ control is read-only (bmControls
    /// D1..0 = 0b01, Audio 2.0 §4.7.2.1) is never written (ALSA clock.c 606-610):
    /// its current rate is read back, a match is verified and a mismatch is
    /// refused with the rate it reports. Phase 1 advertises the single 48 kHz
    /// rate; phase 2 reopens after the fixture's RANGE also lists 96 kHz, so a
    /// 96 kHz request reaches the clock, which still runs at 48 kHz.
    fn uac2_fixed_clock(dac: Dac, fd: i32, info: DeviceInfo, config: DacConfig) -> Probe {
        let no_sets = |when: &str| -> Probe {
            let state = fixture()?;
            let rates = items(&state, "rates")?;
            assert!(
                rates.is_empty(),
                "SAM_FREQ SET_CUR on a read-only clock {when}: {rates:?}"
            );
            Ok(())
        };
        let play_48k = |dac: &Dac, phase: &str| -> Probe {
            let format = dac.negotiate(&StreamRequest::pcm(48_000, 2, 16))?;
            let stream =
                dac.open_stream(&format, Arc::new(|e: DacEvent| eprintln!("EVENT {e:?}")))?;
            assert_eq!(alt(fd)?, 1);
            play_until(&stream, &STEREO_S16, 3, |s| s.played_frames() > 0)?;
            assert!(stream.played_frames() > 0, "48 kHz never played");
            let blocker = stream.bit_perfect_blocker();
            println!("FIXED_CLOCK_48K phase={phase} blocker={blocker:?}");
            assert!(
                !matches!(
                    blocker,
                    Some(usbdac_core::BitPerfectBlocker::ClockUnverified)
                ),
                "the read-back must verify 48 kHz: {blocker:?}"
            );
            stream.close()?;
            no_sets("at 48 kHz")
        };
        let caps = dac.capabilities()?;
        assert_eq!(
            (caps.uac_version, caps.link_speed),
            (UacVersion::V2, LinkSpeed::High)
        );
        assert_eq!(caps.pcm_sample_rates, [48_000]);
        play_48k(&dac, "single")?;
        let refused = dac.negotiate(&StreamRequest::pcm(96_000, 2, 16));
        println!(
            "FIXED_CLOCK_96K phase=single result={:?}",
            refused.as_ref().map(|_| ())
        );
        assert!(
            matches!(refused, Err(Error::Unsupported { .. })),
            "96 kHz is outside the single-rate RANGE: {refused:?}"
        );
        no_sets("after the single-rate 96 kHz request")?;
        let retirement = dac.retirement();
        dac.close()?;
        assert!(retirement.wait(Duration::from_secs(3)));
        out_of_band("widen-range")?;
        let dac = Dac::open(fd, info, config)?;
        let mut rates = dac.capabilities()?.pcm_sample_rates;
        rates.sort_unstable();
        assert_eq!(rates, [48_000, 96_000], "the widened RANGE");
        play_48k(&dac, "widened")?;
        let refusal = match dac.negotiate(&StreamRequest::pcm(96_000, 2, 16)) {
            Err(error) => error,
            Ok(format) => match dac.open_stream(&format, Arc::new(|_| {})) {
                Err(error) => error,
                Ok(stream) => {
                    stream.close()?;
                    return Err("96 kHz opened on a read-only 48 kHz clock".into());
                }
            },
        };
        println!("FIXED_CLOCK_96K phase=widened error={refusal:?}");
        assert!(
            matches!(
                refusal,
                Error::ClockUnverified {
                    requested_hz: 96_000,
                    reported_hz: Some(48_000)
                }
            ),
            "96 kHz must be refused with the reported 48 kHz: {refusal:?}"
        );
        no_sets("after the widened 96 kHz request")?;
        finish(dac, fd, "uac2-fixed-clock")?;
        println!("USBIP_LIFECYCLE_PASS mode=uac2-fixed-clock sam_freq_set_cur=0 refused_96k_reported=48000");
        Ok(())
    }

    /// VOL-1: PCM2702 `08bb:2702` (ALSA mixer.c: "disable non-functional volume
    /// control" on its master channel) is attenuated per channel.
    fn pcm2702_volume(dac: Dac, fd: i32) -> Probe {
        let volume = dac
            .volume()
            .ok_or("PCM2702 must keep a per-channel volume control")?;
        let report = volume.startup();
        let reported = volume.get()?;
        let state = fixture()?;
        let writes = unit_values(&state, "volume_writes")?;
        println!("PCM2702_STARTUP report={report:?} reported={reported:?} fixture={state:?}");
        assert!(
            report.attenuated,
            "start-up attenuation did not apply: {report:?}"
        );
        assert!(
            writes.iter().all(|(_, channel, _)| *channel != 0),
            "the dead master volume was written: {writes:?}"
        );
        for channel in [1, 2] {
            assert!(
                writes
                    .iter()
                    .any(|(unit, c, _)| (*unit, *c) == (3, channel)),
                "channel {channel} was not attenuated: {writes:?}"
            );
            let raw = level(&state, 3, channel)?;
            assert!(
                (f64::from(raw) / 256.0 - reported.db).abs() < 0.01,
                "reported {} dB, channel {channel} holds {raw}",
                reported.db
            );
        }
        assert!(reported.db <= -40.0, "reported {} dB", reported.db);
        let format = dac.negotiate(&StreamRequest::pcm(48_000, 2, 16))?;
        let stream = dac.open_stream(&format, Arc::new(|_| {}))?;
        play_until(&stream, &STEREO_S16, 3, |s| s.played_frames() > 0)?;
        assert!(stream.played_frames() > 0);
        stream.close()?;
        finish(dac, fd, "pcm2702-volume")?;
        let after = fixture()?;
        let writes = unit_values(&after, "volume_writes")?;
        assert!(
            writes.iter().all(|(_, channel, _)| *channel != 0),
            "{writes:?}"
        );
        assert_eq!(
            (level(&after, 3, 1)?, level(&after, 3, 2)?),
            (0, 0),
            "hand-back"
        );
        println!(
            "USBIP_LIFECYCLE_PASS mode=pcm2702-volume master_writes=0 channels=1,2 restored=true"
        );
        Ok(())
    }

    /// VOL-2: both Feature Units of a fan-out (KTMicro shape, ALSA mixer_maps.c)
    /// are lowered at start-up and restored on close; the reported level is an
    /// upper bound on both.
    fn fanout_volume(dac: Dac, fd: i32) -> Probe {
        let volume = dac.volume().ok_or("the fan-out must have a volume route")?;
        let reported = volume.get()?;
        let state = fixture()?;
        println!(
            "FANOUT_STARTUP report={:?} reported={reported:?} fixture={state:?}",
            volume.startup()
        );
        let (a, b) = (level(&state, 5, 0)?, level(&state, 6, 0)?);
        assert_eq!(
            (a, b),
            (-40 * 256, -40 * 256),
            "both units lowered to -40 dB"
        );
        for raw in [a, b] {
            assert!(
                reported.db + 1e-9 >= f64::from(raw) / 256.0,
                "{} dB under a unit at {raw}",
                reported.db
            );
        }
        let format = dac.negotiate(&StreamRequest::pcm(48_000, 2, 16))?;
        let stream = dac.open_stream(&format, Arc::new(|_| {}))?;
        play_until(&stream, &STEREO_S16, 3, |s| s.played_frames() > 0)?;
        assert!(stream.played_frames() > 0);
        stream.close()?;
        finish(dac, fd, "fanout-volume")?;
        let after = fixture()?;
        assert_eq!(
            (level(&after, 5, 0)?, level(&after, 6, 0)?),
            (0, -6 * 256),
            "each unit gets its own original back"
        );
        println!("USBIP_LIFECYCLE_PASS mode=fanout-volume units=5,6 restored=true");
        Ok(())
    }

    /// VOL-2 / F2: a unit-free path from the USB input to headphones (0x0302)
    /// refuses the route from the descriptors; nothing is written.
    fn bare_listener_volume(dac: Dac, fd: i32) -> Probe {
        assert!(
            dac.volume().is_none(),
            "a bare headphone path must refuse the route"
        );
        let format = dac.negotiate(&StreamRequest::pcm(48_000, 2, 16))?;
        let refused = dac.open_stream(&format, Arc::new(|_| {}));
        println!("BARE_LISTENER open={:?}", refused.as_ref().map(|_| ()));
        match refused {
            Err(Error::VolumeUnavailable) => {}
            Ok(stream) => {
                stream.close()?;
                return Err("a bare listener route opened with require_hardware_volume".into());
            }
            Err(other) => return Err(format!("unexpected refusal: {other:?}").into()),
        }
        let state = fixture()?;
        assert!(items(&state, "volume_writes")?.is_empty(), "{state:?}");
        assert!(items(&state, "mute_writes")?.is_empty(), "{state:?}");
        assert_eq!(level(&state, 5, 0)?, 0);
        finish(dac, fd, "bare-listener-volume")?;
        println!("USBIP_LIFECYCLE_PASS mode=bare-listener-volume refused=VOLUME_UNAVAILABLE volume_writes=0");
        Ok(())
    }

    /// CAP-1 / LIFE-1: a UAC1 capture endpoint on the exact `GET_SAMPLE_RATE`
    /// row 046d:08e5 (quirks.c 2538-2539) opens under the default policy,
    /// rate-unverified, and its rate is never read (clock.c 495-498).
    fn uac1_capture_no_rate_get(dac: Dac, fd: i32) -> Probe {
        use usbdac_core::CaptureRequest;
        let request = CaptureRequest {
            sample_rate: 48_000,
            channels: 1,
            valid_bits: 16,
            channel_map: None,
        };
        let capture = dac.open_capture(&request, 48_000)?;
        println!(
            "CAPTURE_OPEN rate_verified={} interface={} alt={} endpoint={:#04x}",
            capture.rate_verified(),
            capture.interface_number(),
            capture.alternate_setting(),
            capture.endpoint_address()
        );
        assert!(
            !capture.rate_verified(),
            "an unreadable rate must stay unverified"
        );
        let mut buffer = [0u8; 960];
        let mut frames = 0usize;
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(5) && frames < 4800 {
            let n = capture.read(&mut buffer)?;
            assert!(
                buffer[..n * 2].chunks_exact(2).all(|s| s == [0x34, 0x12]),
                "unexpected capture payload"
            );
            frames += n;
            thread::sleep(Duration::from_millis(5));
        }
        assert!(
            frames >= 4800,
            "only {frames} frames captured: {:?}",
            capture.stats()
        );
        let state = fixture()?;
        println!("CAPTURE_FIXTURE frames={frames} {state:?}");
        assert_eq!(
            number(&state, "endpoint_gets")?,
            0,
            "SAMPLING_FREQ GET_CUR was sent"
        );
        assert!(
            items(&state, "endpoint_sets")?.contains(&"48000"),
            "{state:?}"
        );
        assert!(number(&state, "capture_packets")? > 0);
        capture.close()?;
        finish(dac, fd, "uac1-capture-no-rate-get")?;
        assert_eq!(number(&fixture()?, "endpoint_gets")?, 0);
        println!("USBIP_LIFECYCLE_PASS mode=uac1-capture-no-rate-get rate_verified=false get_cur=0 frames={frames}");
        Ok(())
    }

    /// FMT-1: DoP on the 32-bit carrier, flushed six times while transfers are
    /// on the bus. The fixture plays each URB only after its bus time and
    /// cancels the ones an unlink reaches first, so cancelled frames never
    /// reach it; the 0x05/0xFA markers it receives must still alternate.
    fn dop_seek(dac: Dac, fd: i32) -> Probe {
        use usbdac_core::playback::{PlaybackPolicy, PlaybackTransform};
        use usbdac_core::Encoding;
        let policy = PlaybackPolicy {
            dop_confirmed: true,
            allowed_pcm_depths: Some(vec![32]),
            ..PlaybackPolicy::default()
        };
        let source = StreamRequest::dop(2_822_400, 2);
        let decision = dac.resolve_playback(&source, &policy)?;
        assert_eq!(decision.format.encoding, Encoding::DoP);
        assert_eq!(decision.format.valid_bits, 32);
        assert_eq!(
            decision.transform,
            PlaybackTransform::DopRepack { target_channels: 2 }
        );
        let mut stream = dac.open_playback(&decision, Arc::new(|_| {}))?;
        let frame = decision.source_frame_bytes;
        let mut next = 0usize;
        feed_dop(&mut stream, &mut next, frame, Duration::ZERO, |_| false)?;
        stream.play()?;
        feed_dop(&mut stream, &mut next, frame, Duration::from_secs(3), |s| {
            s.played_frames() > 20_000
        })?;
        assert!(stream.played_frames() > 0, "DoP never played");
        for seek in 0..6u64 {
            stream.flush()?;
            feed_dop(&mut stream, &mut next, frame, Duration::from_secs(3), |s| {
                s.played_frames() > 8_000 + 1_000 * seek
            })?;
            assert!(stream.played_frames() > 0, "DoP stalled after seek {seek}");
        }
        let stats = stream.target_stats();
        stream.close()?;
        let state = fixture()?;
        println!("DOP_SEEK stats={stats:?} fixture={state:?}");
        let cancelled = number(&state, "dop_cancelled_urbs")?;
        let repeats = number(&state, "dop_repeats")?;
        let residual = number(&state, "dop_repeats_residual")?;
        let restarts = number(&state, "dop_restarts")?;
        let wrong = items(&state, "dop_restarts_wrong")?;
        let unexplained = items(&state, "dop_repeats_unexplained")?;
        println!(
            "DOP_SEEK_MARKERS frames={} invalid={} repeats={repeats} residual={residual} unexplained={unexplained:?} inside={} restarts={restarts} wrong_restarts={wrong:?} cancelled_urbs={cancelled} cancelled_frames={} late_unlinks={}",
            number(&state, "dop_frames")?,
            number(&state, "dop_invalid")?,
            number(&state, "dop_repeats_inside")?,
            number(&state, "dop_cancelled_frames")?,
            number(&state, "dop_late_unlinks")?,
        );
        assert!(number(&state, "dop_frames")? > 0);
        assert!(
            cancelled > 0,
            "no in-flight transfer was cancelled at the device"
        );
        assert!(restarts > 0, "no restart after a cancelling flush was seen");
        // Every restart continues the marker phase from the last frame Linux
        // reported on the bus (transport/dop_phase.rs phase_after_flush); the
        // ring's own phase, which counts the cancelled frames, breaks that on
        // an odd count.
        assert!(
            wrong.is_empty(),
            "a restart lost the marker phase: {state:?}"
        );
        assert_eq!(
            number(&state, "dop_invalid")?,
            0,
            "a frame without a DoP marker reached the DAC"
        );
        // The one accepted residual (ruling 20): a transfer the device consumed
        // whose unlink still made Linux give it back cancelled counts as not
        // played, so the restart repeats its last marker. Any other repeat
        // breaks the marker sequence on the wire.
        assert!(
            unexplained.is_empty(),
            "a marker repeated on the wire outside the residual: {state:?}"
        );
        assert_eq!(number(&state, "dop_repeats_inside")?, 0);
        assert_eq!(repeats, residual);
        assert_eq!(alt(fd)?, 0);
        finish(dac, fd, "dop-seek")?;
        println!(
            "USBIP_LIFECYCLE_PASS mode=dop-seek seeks=6 restarts={restarts} cancelled_urbs={cancelled} unexplained_repeats=0 residual_repeats={residual}"
        );
        Ok(())
    }
    /// Writes DoP64 source frames (two channels, 0x05/0xFA markers in source
    /// order) as the ring takes them, until `until` or `limit` passes.
    fn feed_dop(
        stream: &mut usbdac_core::playback::PlaybackStream,
        next: &mut usize,
        frame: usize,
        limit: Duration,
        until: impl Fn(&usbdac_core::playback::PlaybackStream) -> bool,
    ) -> Probe {
        let start = Instant::now();
        let mut chunk = Vec::new();
        loop {
            let frames = stream.writable_bytes() / frame;
            if frames > 0 {
                chunk.clear();
                for i in *next..*next + frames {
                    let marker = if i % 2 == 0 { 0x05 } else { 0xfa };
                    chunk.extend_from_slice(&[0x69, 0x69, marker, 0x69, 0x69, marker]);
                }
                *next += stream.write(&chunk)? / frame;
            }
            if start.elapsed() >= limit || until(stream) {
                return Ok(());
            }
            thread::sleep(Duration::from_millis(2));
        }
    }

    /// FMT-2: 0763:2003 plays big-endian on every alternate (ALSA quirks.c
    /// 1809-1831, format.c 111-125): the host writes LE, the wire carries BE.
    fn maudio_be(dac: Dac, fd: i32) -> Probe {
        let caps = dac.capabilities()?;
        assert_eq!(
            (caps.uac_version, caps.link_speed),
            (UacVersion::V1, LinkSpeed::Full)
        );
        for (bits, subslot, alternate, frame) in [
            (16u8, 2u8, 1u8, &STEREO_S16[..]),
            (24, 3, 2, &[0x56, 0x34, 0x12, 0xbc, 0x9a, 0x78][..]),
        ] {
            let format = dac.negotiate(&StreamRequest::pcm(48_000, 2, bits))?;
            assert_eq!(
                (format.subslot_bytes, format.alt_setting),
                (subslot, alternate)
            );
            out_of_band("reset")?;
            let stream = dac.open_stream(&format, Arc::new(|_| {}))?;
            assert_eq!(alt(fd)?, alternate);
            let classes = || -> Result<[u64; 4], Box<dyn std::error::Error>> {
                let state = fixture()?;
                let entry = items(&state, "pcm")?
                    .into_iter()
                    .find_map(|e| e.strip_prefix(&format!("{alternate}:")).map(str::to_string))
                    .unwrap_or_else(|| "0/0/0/0".to_string());
                let v: Vec<u64> = entry.split('/').map(|n| n.parse().unwrap_or(0)).collect();
                Ok([v[0], v[1], v[2], v[3]])
            };
            play_until(&stream, frame, 3, |_| {
                classes().is_ok_and(|c| c[0] >= 4_800)
            })?;
            let c = classes()?;
            println!(
                "MAUDIO_BE bits={bits} alt={alternate} big_endian={} little_endian={} zero={} other={} played={}",
                c[0],
                c[1],
                c[2],
                c[3],
                stream.played_frames()
            );
            assert!(c[0] >= 4_800, "too few big-endian frames reached the DAC");
            assert_eq!(
                (c[1], c[3]),
                (0, 0),
                "a sample reached the wire in another byte order"
            );
            stream.close()?;
        }
        finish(dac, fd, "maudio-be")?;
        println!("USBIP_LIFECYCLE_PASS mode=maudio-be alternates=1,2 wire=big-endian");
        Ok(())
    }

    /// The host opt-out each full-UAC3 clock fault variant runs under; the
    /// modes without a suffix keep the strict default configuration.
    fn uac3_clock_opt_out(mode: &str, config: DacConfig) -> DacConfig {
        if mode.ends_with("-optout") {
            DacConfig {
                require_verified_rate: false,
                ..config
            }
        } else if mode.ends_with("-allowset") {
            DacConfig {
                clock_readback_policy: ClockReadbackPolicy::AllowUnusableAfterSuccessfulSet,
                ..config
            }
        } else if mode.ends_with("-skipval") {
            DacConfig {
                quirks: vec![QuirkOverride {
                    vendor_id: VID,
                    product_id: PID,
                    name_contains: None,
                    quirks: vec![Quirk::SkipClockValidation],
                }],
                ..config
            }
        } else {
            config
        }
    }

    /// A full UAC3 clock whose GET_CUR stalls (`bad`) or reads 0 (`zero`)
    /// once the playback alternate is active, under a host opt-out. Linux
    /// takes UAC3 through UAC2's `set_sample_rate_v2v3`
    /// (references/linux/sound/usb/clock.c:698-720), which only logs an
    /// unusable read-back: the stream must open, play, and stay
    /// rate-unverified (never bit-perfect, `unverified_clock` raised), with
    /// the acknowledged 96 kHz SET as the only rate evidence.
    fn uac3_clock_unverified_playback(dac: &Dac, fd: i32, mode: &str) -> Probe {
        let format = dac.negotiate(&StreamRequest::pcm(96_000, 2, 16))?;
        assert_eq!(format.sample_rate, 96_000);
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = events.clone();
        let stream = dac.open_stream(
            &format,
            Arc::new(move |event: DacEvent| {
                eprintln!("EVENT {event:?}");
                seen.lock().unwrap().push(event);
            }),
        )?;
        assert_eq!(alt(fd)?, 1);
        play_until(&stream, &STEREO_S16, 3, |s| {
            s.played_frames() > 0 && s.stats().completed_transfers > 0
        })?;
        let stats = stream.stats();
        println!("PCM_STATS {stats:?}");
        assert!(
            stats.played_frames > 0 && stats.completed_transfers > 0,
            "no PCM completions on the rate-unverified stream"
        );
        let blocker = stream.bit_perfect_blocker();
        assert!(!stream.is_bit_perfect() && !stats.bit_perfect);
        assert_eq!(
            blocker,
            Some(usbdac_core::BitPerfectBlocker::ClockUnverified),
            "an unusable read-back must never be reported verified"
        );
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(2)
            && !events.lock().unwrap().iter().any(|event| {
                matches!(
                    event,
                    DacEvent::CompatibilityFallback {
                        tier: CompatibilityFallbackTier::UnverifiedClock,
                        ..
                    }
                )
            })
        {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            events.lock().unwrap().iter().any(|event| matches!(
                event,
                DacEvent::CompatibilityFallback {
                    tier: CompatibilityFallbackTier::UnverifiedClock,
                    ..
                }
            )),
            "unverified_clock fallback not raised"
        );
        println!(
            "UAC3_CLOCK_UNVERIFIED mode={mode} rate=96000 bit_perfect=false blocker={blocker:?} played={}",
            stats.played_frames
        );
        stream.close()?;
        Ok(())
    }

    /// The full-UAC3 capture function (`full-uac3-capture` daemon): interface
    /// 2 records stereo S16 from microphone IT 4 through USB streaming OT 5 on
    /// clock 9, the clock playback interface 1 uses. Linux programs a UAC3
    /// clock through UAC2's `set_sample_rate_v2v3`
    /// (references/linux/sound/usb/clock.c:698-720), and usbdac takes UAC3
    /// capture through the gate UAC2 capture uses (`transport/adc3.rs`
    /// `adc3_capture_clock`, CAP2-2): the read-back after the capture
    /// alternate is active must be exact, or the host's opt-outs admit an
    /// unusable one rate-unverified; a different positive rate never opens.
    const UAC3_CAPTURE_MODES: [&str; 9] = [
        "full-uac3-capture",
        "full-uac3-capture-bad",
        "full-uac3-capture-zero",
        "full-uac3-capture-bad-optout",
        "full-uac3-capture-zero-optout",
        "full-uac3-capture-stale-optout",
        "full-uac3-duplex",
        "full-uac3-capture-unread",
        "full-uac3-capture-partial",
    ];
    const UAC3_CAPTURE_MARKER: [u8; 4] = [0x34, 0x12, 0xcc, 0xed];
    /// A standalone UAC3 capture session's claims in release order: the
    /// function's playback interface 1 (CAP2-1), capture interface 2, then
    /// AudioControl 0.
    const UAC3_CAPTURE_CLAIMS: [u32; 3] = [1, 2, 0];

    fn uac3_capture_request() -> usbdac_core::CaptureRequest {
        usbdac_core::CaptureRequest {
            sample_rate: 96_000,
            channels: 2,
            valid_bits: 16,
            channel_map: None,
        }
    }

    /// Reads the fixture's marker frames until `want` arrive (5 s at most).
    fn uac3_capture_frames(
        capture: &usbdac_core::DacCaptureStream,
        want: usize,
        mut pump: impl FnMut() -> Probe,
    ) -> Result<usize, Box<dyn std::error::Error>> {
        let mut buffer = [0u8; 4096];
        let mut frames = 0usize;
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(5) && frames < want {
            pump()?;
            let n = capture.read(&mut buffer)?;
            assert!(
                buffer[..n * 4]
                    .chunks_exact(4)
                    .all(|frame| frame == UAC3_CAPTURE_MARKER),
                "unexpected UAC3 capture payload"
            );
            frames += n;
            thread::sleep(Duration::from_millis(5));
        }
        assert!(
            frames >= want,
            "only {frames} UAC3 capture frames: {:?}",
            capture.stats()
        );
        Ok(frames)
    }

    /// Closes a capture-function session and releases its interfaces.
    fn uac3_capture_finish(dac: Dac, fd: i32, mode: &str, claims: &[u32]) -> Probe {
        let retirement = dac.retirement();
        dac.close()?;
        assert!(
            retirement.wait(Duration::from_secs(3)),
            "{mode}: retirement"
        );
        assert_eq!(alt(fd)?, 0, "{mode}: playback alternate zero after close");
        let mut capture_alt = [0xff];
        assert_eq!(control(fd, 0x81, 10, 0, 2, &mut capture_alt)?, 1);
        assert_eq!(
            capture_alt[0], 0,
            "{mode}: capture alternate zero after close"
        );
        for &interface in claims {
            claim(fd, interface, false)?;
        }
        Ok(())
    }

    /// The clock 9 rates the host set, from the fixture snapshot.
    fn uac3_rate_sets() -> Result<String, Box<dyn std::error::Error>> {
        let snapshot = out_of_band("snapshot")?;
        Ok(snapshot
            .split(';')
            .next()
            .and_then(|rates| rates.strip_prefix("rates="))
            .ok_or("missing rate snapshot")?
            .to_string())
    }

    /// B: standalone UAC3 capture at 96 kHz. `full-uac3-capture` opens
    /// verified; a stalled (`bad`) or 0 Hz (`zero`) read-back after the
    /// capture alternate is active is refused under the default
    /// `require_verified_rate = true` and admitted rate-unverified with
    /// `require_verified_rate = false`; a stale positive rate (`stale`) is
    /// refused even then.
    fn uac3_capture(dac: Dac, fd: i32, mode: &str) -> Probe {
        out_of_band("reset")?;
        let expect_open = matches!(
            mode,
            "full-uac3-capture" | "full-uac3-capture-bad-optout" | "full-uac3-capture-zero-optout"
        );
        match dac.open_capture(&uac3_capture_request(), 96_000) {
            Ok(capture) => {
                if !expect_open {
                    capture.close()?;
                    return Err(format!("{mode} admitted the UAC3 capture").into());
                }
                let verified = mode == "full-uac3-capture";
                assert_eq!(
                    capture.rate_verified(),
                    verified,
                    "{mode}: an unusable read-back is never reported verified"
                );
                assert_eq!(
                    (capture.interface_number(), capture.endpoint_address()),
                    (2, 0x82)
                );
                let frames = uac3_capture_frames(&capture, 9600, || Ok(()))?;
                let rates = uac3_rate_sets()?;
                assert!(rates.contains("96000"), "no 96 kHz SET_CUR: {rates}");
                capture.close()?;
                println!(
                    "UAC3_CAPTURE mode={mode} rate_verified={verified} frames={frames} rates={rates}"
                );
            }
            Err(error @ Error::ClockUnverified { .. }) if !expect_open => {
                let expected_reported = mode.contains("stale").then_some(48_000);
                assert!(
                    matches!(error, Error::ClockUnverified { requested_hz: 96_000, reported_hz } if reported_hz == expected_reported),
                    "{mode}: {error:?}"
                );
                println!(
                    "EXPECTED_FAILURE mode={mode} code={} error={error:?}",
                    error.code()
                );
            }
            Err(error) => return Err(format!("unexpected result for {mode}: {error:?}").into()),
        }
        uac3_capture_finish(dac, fd, mode, &UAC3_CAPTURE_CLAIMS)?;
        println!("USBIP_LIFECYCLE_PASS mode={mode} alt=0 retired=true");
        Ok(())
    }

    /// Ruling 54: a standalone UAC3 capture session that registers only the
    /// capture preflight's AudioControl 0 and IN interface 2, as a Rust host
    /// claiming `Dac::capture_preflight`'s set does, lacks playback interface
    /// 1, which clock 9 also clocks. A 96 kHz capture would change that shared
    /// clock, so it is refused with UAC2's whole-function reason (CAP2-1,
    /// `transport/adc3.rs` `adc3_shared_rate_refusal`) and no SET_CUR reaches
    /// clock 9. A 48 kHz capture, the rate clock 9 already runs at, needs no
    /// change and opens verified, again with no SET_CUR.
    fn uac3_capture_partial(dac: Dac, fd: i32) -> Probe {
        const MODE: &str = "full-uac3-capture-partial";
        out_of_band("reset")?;
        match dac.open_capture(&uac3_capture_request(), 96_000) {
            Ok(capture) => {
                capture.close()?;
                return Err(format!("{MODE} changed the shared clock without interface 1").into());
            }
            Err(error) => {
                let message = error.message();
                assert!(
                    matches!(error, Error::Control(_))
                        && message.starts_with(
                            "capture clock change needs the whole audio function claimed: ADC3 clock source 9 also clocks interface 1, and this session does not own interface 1 of the function"
                        ),
                    "{MODE}: the refusal must name the shared clock and interface 1: {error:?}"
                );
                println!(
                    "EXPECTED_FAILURE mode={MODE} code={} error={error:?}",
                    error.code()
                );
            }
        }
        let rates = uac3_rate_sets()?;
        assert_eq!(rates, "[]", "{MODE}: no SET_CUR may reach the shared clock");
        let current = usbdac_core::CaptureRequest {
            sample_rate: 48_000,
            ..uac3_capture_request()
        };
        let capture = dac.open_capture(&current, 48_000)?;
        assert!(
            capture.rate_verified(),
            "{MODE}: the current rate reads back exactly"
        );
        assert_eq!(
            (capture.interface_number(), capture.endpoint_address()),
            (2, 0x82)
        );
        let frames = uac3_capture_frames(&capture, 4800, || Ok(()))?;
        capture.close()?;
        let rates = uac3_rate_sets()?;
        assert_eq!(rates, "[]", "{MODE}: an equal rate sends no SET_CUR");
        uac3_capture_finish(dac, fd, MODE, &[2, 0])?;
        println!("USBIP_LIFECYCLE_PASS mode={MODE} refused=96000 opened=48000 frames={frames} rates={rates} alt=0 retired=true");
        Ok(())
    }

    /// B: UAC3 duplex at 96 kHz on the shared clock 9 under the default
    /// configuration: playback on interface 1 and capture on interface 2 open
    /// together, the capture rate is verified, and both directions move data.
    fn uac3_duplex(dac: Dac, fd: i32) -> Probe {
        let format = dac.negotiate(&StreamRequest::pcm(96_000, 2, 16))?;
        assert_eq!((format.sample_rate, format.interface_number), (96_000, 1));
        let (playback, capture) = dac.open_duplex(
            &format,
            &uac3_capture_request(),
            96_000,
            Arc::new(|e: DacEvent| eprintln!("EVENT {e:?}")),
        )?;
        assert_eq!(
            (capture.interface_number(), capture.endpoint_address()),
            (2, 0x82)
        );
        assert!(
            capture.rate_verified(),
            "shared UAC3 clock read back exactly"
        );
        assert_ne!(
            playback.bit_perfect_blocker(),
            Some(usbdac_core::BitPerfectBlocker::ClockUnverified)
        );
        let pcm = test_pcm();
        for _ in 0..3 {
            playback.write(&pcm)?;
        }
        playback.play()?;
        let frames = uac3_capture_frames(&capture, 9600, || feed(&playback, &pcm))?;
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(3) && playback.played_frames() == 0 {
            feed(&playback, &pcm)?;
            thread::sleep(Duration::from_millis(5));
        }
        let played = playback.played_frames();
        assert!(played > 0, "no UAC3 duplex playback");
        capture.close()?;
        playback.close()?;
        uac3_capture_finish(dac, fd, "full-uac3-duplex", &[2, 1, 0])?;
        println!("USBIP_LIFECYCLE_PASS mode=full-uac3-duplex captured={frames} played={played} alt=0 retired=true");
        Ok(())
    }

    /// The default refusal of an unreadable original names that cause and the
    /// opt-outs that admit it, ahead of any later selector-step refusal
    /// (negotiation's session lacks capture interface 2, so its selector step
    /// refuses for incomplete function claims).
    fn assert_unread_refusal(error: &Error, step: &str) {
        let message = error.message();
        assert!(
            message.starts_with(
                "ADC3 clock source 9 rate cannot be read before programming, and the host requires a verified rate; DacConfig::require_verified_rate = false or ClockReadbackPolicy::AllowUnusableAfterSuccessfulSet would admit it"
            ),
            "{step}: the refusal must name the unreadable original: {message}"
        );
    }

    /// C: clock 9 cannot be read until the host has programmed it
    /// (RV_UNREAD_ORIGINAL). Linux only warns on that read and SETs the rate
    /// (clock.c:542-546, 654-660). Under the default configuration
    /// negotiation and standalone capture still refuse and send no SET; with
    /// `require_verified_rate = false` both go on without an original, set
    /// 96 kHz once, verify it by the read-back after the SET, and hand no
    /// unknown original back on close.
    fn uac3_capture_unread(fd: i32, info: DeviceInfo) -> Probe {
        let strict = DacConfig {
            require_hardware_volume: false,
            ..DacConfig::default()
        };
        let optout = DacConfig {
            require_verified_rate: false,
            ..strict.clone()
        };
        out_of_band("reset")?;
        let dac = Dac::open_capture_device(fd, info.clone(), strict.clone())?;
        // The current route is passed over before any write; this session
        // owns the whole function (CAP2-1), and clock 9 has no selector
        // alternative.
        match dac.open_capture(&uac3_capture_request(), 96_000) {
            Ok(capture) => {
                capture.close()?;
                return Err("an unreadable original opened capture by default".into());
            }
            Err(error) => {
                println!("UAC3_UNREAD default capture refused: {error:?}");
                assert_unread_refusal(&error, "capture");
            }
        }
        assert_eq!(
            uac3_rate_sets()?,
            "[]",
            "the default capture sent a rate SET"
        );
        let retirement = dac.retirement();
        dac.close()?;
        assert!(retirement.wait(Duration::from_secs(3)));
        // Playback negotiation registers AudioControl and the playback
        // interface; interfaces 0, 1 and 2 stay claimed by this file from the
        // capture claims above.
        let playback = info.clone().with_claimed_interfaces(vec![0, 1]);
        let dac = Dac::open(fd, playback.clone(), strict)?;
        match dac.negotiate(&StreamRequest::pcm(96_000, 2, 16)) {
            Ok(format) => {
                return Err(
                    format!("an unreadable original negotiated by default: {format:?}").into(),
                )
            }
            Err(error) => {
                println!("UAC3_UNREAD default negotiate refused: {error:?}");
                assert_unread_refusal(&error, "negotiate");
            }
        }
        assert_eq!(uac3_rate_sets()?, "[]", "the default sent a rate SET");
        let retirement = dac.retirement();
        dac.close()?;
        assert!(retirement.wait(Duration::from_secs(3)));
        let dac = Dac::open(fd, playback, optout.clone())?;
        let format = dac.negotiate(&StreamRequest::pcm(96_000, 2, 16))?;
        assert_eq!(format.sample_rate, 96_000);
        let retirement = dac.retirement();
        dac.close()?;
        assert!(retirement.wait(Duration::from_secs(3)));
        assert_eq!(
            uac3_rate_sets()?,
            "[96000]",
            "negotiation sets the rate once and hands no unknown original back"
        );
        // Clock 9 unreadable again before the capture programs it.
        out_of_band("reset")?;
        let dac = Dac::open_capture_device(fd, info, optout)?;
        let capture = dac.open_capture(&uac3_capture_request(), 96_000)?;
        assert!(
            capture.rate_verified(),
            "an exact read-back after the SET verifies the rate"
        );
        let frames = uac3_capture_frames(&capture, 9600, || Ok(()))?;
        capture.close()?;
        uac3_capture_finish(dac, fd, "full-uac3-capture-unread", &UAC3_CAPTURE_CLAIMS)?;
        let rates = uac3_rate_sets()?;
        assert_eq!(
            rates, "[96000]",
            "one SET and no hand-back of an unknown original"
        );
        println!("USBIP_LIFECYCLE_PASS mode=full-uac3-capture-unread default=refused optout_frames={frames} rates={rates}");
        Ok(())
    }

    pub fn run() -> Result<(), Box<dyn std::error::Error>> {
        let args: Vec<_> = std::env::args().collect();
        if args.len() != 3
            || !matches!(
                args[2].as_str(),
                "normal"
                    | "bad-cur"
                    | "stale-cur"
                    | "badd"
                    | "full-uac3"
                    | "full-uac3-volatile"
                    | "full-uac3-clock"
                    | "full-uac3-clock-bad"
                    | "full-uac3-clock-stale"
                    | "full-uac3-clock-zero"
                    | "full-uac3-clock-bad-optout"
                    | "full-uac3-clock-bad-allowset"
                    | "full-uac3-clock-bad-skipval"
                    | "full-uac3-clock-stale-optout"
                    | "full-uac3-clock-zero-optout"
                    | "duplex"
                    | "retire"
                    | "reconfigure"
                    | "selector"
                    | "refuse-set"
                    | "zero-res"
                    | "full-uac3-nearest"
                    | "dop-carrier32"
                    | "dop-stereo24"
                    | "dop-no-carrier"
                    | "fs-uac1-async-fb3"
                    | "uac2-fixed-clock"
                    | "pcm2702-volume"
                    | "fanout-volume"
                    | "bare-listener-volume"
                    | "uac1-capture-no-rate-get"
                    | "dop-seek"
                    | "maudio-be"
                    | "full-uac3-capture"
                    | "full-uac3-capture-bad"
                    | "full-uac3-capture-zero"
                    | "full-uac3-capture-bad-optout"
                    | "full-uac3-capture-zero-optout"
                    | "full-uac3-capture-stale-optout"
                    | "full-uac3-duplex"
                    | "full-uac3-capture-unread"
                    | "full-uac3-capture-partial"
            )
        {
            return Err(
                "usage: usbip_lifecycle /dev/bus/usb/BBB/DDD normal|bad-cur|stale-cur|badd|full-uac3|full-uac3-clock|duplex|retire|reconfigure".into(),
            );
        }
        let path = &args[1];
        if !path.starts_with("/dev/bus/usb/") {
            return Err("expected a usbfs device path".into());
        }
        let file = OpenOptions::new().read(true).write(true).open(path)?;
        let fd = file.as_raw_fd();
        // Read and validate the actual descriptor before claiming or invoking the driver.
        let mut descriptor = [0u8; 18];
        assert_eq!(control(fd, 0x80, 6, 0x0100, 0, &mut descriptor)?, 18);
        assert_eq!((descriptor[0], descriptor[1]), (18, 1));
        assert_eq!(
            (
                u16::from_le_bytes([descriptor[8], descriptor[9]]),
                u16::from_le_bytes([descriptor[10], descriptor[11]])
            ),
            identity(&args[2]),
            "refusing a device other than the fixture"
        );
        // Select the explicitly advertised fixture configuration before interface claims.
        let configuration = match args[2].as_str() {
            "badd" => 2u32,
            "full-uac3" | "full-uac3-volatile" | "full-uac3-nearest" => 3,
            mode if mode.starts_with("full-uac3-clock") => 3,
            mode if UAC3_CAPTURE_MODES.contains(&mode) => 3,
            _ => 1,
        };
        if configuration != 1 {
            let mut config_descriptor = [0u8; 9];
            assert_eq!(
                control(
                    fd,
                    0x80,
                    6,
                    0x0200 | (configuration as u16 - 1),
                    0,
                    &mut config_descriptor
                )?,
                9
            );
            assert_eq!(
                (
                    config_descriptor[0],
                    config_descriptor[1],
                    config_descriptor[5]
                ),
                (9, 2, configuration as u8)
            );
            if unsafe { libc::ioctl(fd, 0x80045505u32 as _, &configuration) } != 0 {
                return Err(std::io::Error::last_os_error().into());
            }
        }
        let claims = if args[2] == "duplex" {
            vec![0u8, 1, 2, 3]
        } else if args[2] == "full-uac3-duplex" {
            // The whole audio function: AudioControl, playback and capture.
            vec![0u8, 1, 2]
        } else if UAC3_CAPTURE_MODES.contains(&args[2].as_str()) {
            // As Android's openCapture (CAP2-1, UAC3 included): the capture
            // preflight's AudioControl and IN interfaces, then the rest of the
            // audio function it names, here playback interface 1 on the
            // shared clock 9.
            let (vendor, product) = identity(&args[2]);
            let probe =
                DeviceInfo::new(vendor, product, "USB/IP audio fixture").with_device_name(path);
            let (preflight_configuration, controls, inputs, function) =
                Dac::capture_function_preflight(fd, &probe)?;
            println!(
                "UAC3_CAPTURE_PREFLIGHT configuration={preflight_configuration} controls={controls:?} inputs={inputs:?} function={function:?}"
            );
            assert_eq!(
                (
                    preflight_configuration,
                    &controls[..],
                    &inputs[..],
                    &function[..]
                ),
                (3, &[0u8][..], &[2u8][..], &[1u8][..]),
                "the UAC3 capture preflight must name the whole audio function"
            );
            if args[2] == "full-uac3-capture-partial" {
                // Ruling 54: only the capture preflight's set, without the
                // rest of the function.
                controls.into_iter().chain(inputs).collect()
            } else {
                controls.into_iter().chain(inputs).chain(function).collect()
            }
        } else {
            vec![0u8, 1]
        };
        for &interface in &claims {
            claim(fd, u32::from(interface), true)?;
        }
        assert_eq!(alt(fd)?, 0);
        if matches!(
            args[2].as_str(),
            "badd" | "full-uac3" | "full-uac3-volatile"
        ) {
            assert_eq!(power(fd)?, 0, "power domain must initially be D0");
            let mut state = [2u8];
            assert_eq!(control(fd, 0x21, 1, 0x0200, 0x0a00, &mut state)?, 1);
            assert_eq!(power(fd)?, 2, "failed to seed D2 baseline");
        }
        let (vendor, product) = identity(&args[2]);
        let mut info = DeviceInfo::new(vendor, product, "USB/IP audio fixture")
            .with_claimed_interfaces(claims)
            .with_device_name(path);
        info.configuration_id = Some(configuration as u8);
        let mode = args[2].as_str();
        // The volume and GET_SAMPLE_RATE modes run the default configuration.
        let config = if matches!(
            mode,
            "pcm2702-volume"
                | "fanout-volume"
                | "bare-listener-volume"
                | "uac1-capture-no-rate-get"
        ) {
            DacConfig::default()
        } else {
            uac3_clock_opt_out(
                mode,
                DacConfig {
                    require_hardware_volume: false,
                    require_verified_rate: true,
                    ..DacConfig::default()
                },
            )
        };
        let (reopen_info, reopen_config) = (info.clone(), config.clone());
        if mode == "full-uac3-capture-unread" {
            return uac3_capture_unread(fd, info);
        }
        let dac = if mode == "duplex" || mode == "full-uac3-duplex" {
            Dac::open_duplex_device(fd, info, config)?
        } else if mode == "uac1-capture-no-rate-get" || UAC3_CAPTURE_MODES.contains(&mode) {
            Dac::open_capture_device(fd, info, config)?
        } else {
            Dac::open(fd, info, config)?
        };
        if GROUNDING_MODES.contains(&mode) {
            return match mode {
                "fs-uac1-async-fb3" => fs_uac1_async_fb3(dac, fd),
                "uac2-fixed-clock" => uac2_fixed_clock(dac, fd, reopen_info, reopen_config),
                "pcm2702-volume" => pcm2702_volume(dac, fd),
                "fanout-volume" => fanout_volume(dac, fd),
                "bare-listener-volume" => bare_listener_volume(dac, fd),
                "uac1-capture-no-rate-get" => uac1_capture_no_rate_get(dac, fd),
                "dop-seek" => dop_seek(dac, fd),
                _ => maudio_be(dac, fd),
            };
        }
        if args[2] == "duplex" {
            return duplex(dac, fd);
        }
        if mode == "full-uac3-duplex" {
            return uac3_duplex(dac, fd);
        }
        if mode == "full-uac3-capture-partial" {
            return uac3_capture_partial(dac, fd);
        }
        if UAC3_CAPTURE_MODES.contains(&mode) {
            return uac3_capture(dac, fd, mode);
        }
        if args[2] == "retire" {
            return retire(dac, fd);
        }
        if args[2] == "reconfigure" {
            return reconfigure(dac, fd);
        }
        if args[2].starts_with("dop-") {
            return dop_resolution(dac, fd, &args[2]);
        }
        let caps = dac.capabilities()?;
        if args[2] == "refuse-set" {
            out_of_band("reset")?;
            let requests = [
                StreamRequest::pcm(96_000, 2, 16),
                StreamRequest::pcm(48_000, 2, 16),
            ];
            let failure = dac.negotiate_candidates(&requests);
            assert!(
                matches!(
                    failure,
                    Err(Error::ClockUnverified {
                        requested_hz: 96_000,
                        ..
                    })
                ),
                "refused SET must be terminal: {failure:?}"
            );
            let snapshot = out_of_band("snapshot")?;
            let rates = snapshot.split(';').next().ok_or("missing rate snapshot")?;
            assert!(rates.contains("96000"));
            assert!(
                !rates.contains("48000"),
                "second candidate was tried after uncertain SET: {snapshot}"
            );
            let retirement = dac.retirement();
            dac.close()?;
            assert!(retirement.wait(Duration::from_secs(3)));
            assert_eq!(alt(fd)?, 0);
            for interface in [1, 0] {
                claim(fd, interface, false)?;
            }
            println!("USBIP_LIFECYCLE_PASS mode=refuse-set snapshot={snapshot}");
            return Ok(());
        }
        if matches!(args[2].as_str(), "selector" | "zero-res") {
            let (requested, expected) = if args[2] == "selector" {
                (192_000, 96_000)
            } else {
                (96_000, 44_100)
            };
            out_of_band("reset")?;
            let request =
                StreamRequest::pcm(requested, 2, 16).with_rate_policy(RatePolicy::NearestSupported);
            let format = dac.negotiate(&request)?;
            assert_eq!(format.sample_rate, expected);
            let stream = dac.open_stream(&format, Arc::new(|_| {}))?;
            let snapshot = out_of_band("snapshot")?;
            let rates = snapshot.split(';').next().ok_or("missing rate snapshot")?;
            let rejected = requested.to_string();
            assert!(
                !rates
                    .split(|c: char| !c.is_ascii_digit())
                    .any(|v| v == rejected),
                "requested unsupported rate was sent: {snapshot}"
            );
            println!(
                "NEGOTIATE_CASE mode={} requested={requested} actual={expected} {snapshot}",
                args[2]
            );
            stream.close()?;
            let retirement = dac.retirement();
            dac.close()?;
            assert!(retirement.wait(Duration::from_secs(3)));
            assert_eq!(alt(fd)?, 0);
            for interface in [1, 0] {
                claim(fd, interface, false)?;
            }
            println!("USBIP_LIFECYCLE_PASS mode={} retired=true", args[2]);
            return Ok(());
        }
        if args[2] == "badd" {
            badd(&dac, fd, &caps)?;
            assert_eq!(alt(fd)?, 0);
            dac.close()?;
            assert!(Dac::await_usb_retirement(Duration::from_secs(3)));
            assert_eq!(alt(fd)?, 0);
            assert_eq!(power(fd)?, 2, "BADD must restore D2");
            let power_log = out_of_band("snapshot")?;
            let powers = power_log
                .split("power=[")
                .nth(1)
                .ok_or("missing power history")?
                .split(']')
                .next()
                .ok_or("missing power terminator")?;
            assert!(
                powers
                    .split(", ")
                    .collect::<Vec<_>>()
                    .windows(2)
                    .any(|pair| pair == ["0", "2"]),
                "expected D0 to D2 transition: {power_log}"
            );
            for interface in [1, 0] {
                claim(fd, interface, false)?;
            }
            println!("USBIP_LIFECYCLE_PASS mode=badd alt=0 retired=true");
            return Ok(());
        }
        if args[2] == "full-uac3-nearest" {
            return full_uac3_nearest(dac, fd, &caps);
        }
        if matches!(args[2].as_str(), "full-uac3" | "full-uac3-volatile") {
            return full_uac3(dac, fd, &caps, args[2] == "full-uac3-volatile");
        }
        assert_eq!(
            caps.uac_version,
            if args[2].starts_with("full-uac3-clock") {
                UacVersion::V3
            } else {
                UacVersion::V2
            }
        );
        assert_eq!(caps.link_speed, LinkSpeed::High);
        let mut rates = caps.pcm_sample_rates.clone();
        rates.sort_unstable();
        rates.dedup();
        assert_eq!(rates, [48_000, 96_000], "unexpected fixture rates");
        assert!(
            matches!(
                dac.negotiate(&StreamRequest::pcm(192_000, 2, 16)),
                Err(Error::Unsupported { .. })
            ),
            "exact 192 kHz must be refused"
        );
        let request =
            StreamRequest::pcm(192_000, 2, 16).with_rate_policy(RatePolicy::NearestSupported);
        let format = dac.negotiate(&request)?;
        assert_eq!(
            (
                format.sample_rate,
                format.channels,
                format.valid_bits,
                format.subslot_bytes,
                format.interface_number,
                format.alt_setting
            ),
            (96_000, 2, 16, 2, 1, 1)
        );
        assert_eq!(format.sync_type, SyncKind::Synchronous);
        assert_eq!(format.endpoint_address, 0x01);
        assert_eq!(format.link_speed, LinkSpeed::High);
        assert_eq!(format.bytes_per_frame(), 4);
        if args[2].starts_with("full-uac3-clock") {
            assert_eq!(format.service_interval_us, 125);
            assert!(!format.explicit_feedback);
        }
        let clock = format
            .clock
            .as_ref()
            .ok_or("fixture clock missing")?
            .clone();
        assert_eq!(
            (clock.control_interface, clock.source_id),
            (
                0,
                if args[2].starts_with("full-uac3-clock") {
                    9
                } else {
                    0x10
                }
            )
        );
        println!("NEGOTIATED exact192=unsupported nearest192=96000 format={format:?}");
        let listener = Arc::new(|event: DacEvent| eprintln!("EVENT {event:?}"));
        match args[2].as_str() {
            "normal" | "full-uac3-clock" => {
                let stream = dac.open_stream(&format, listener)?;
                assert_eq!(alt(fd)?, 1);
                let mut current = [0u8; 4];
                assert_eq!(
                    control(
                        fd,
                        0xa1,
                        1,
                        0x0100,
                        (u16::from(clock.source_id) << 8) | u16::from(clock.control_interface),
                        &mut current
                    )?,
                    4
                );
                assert_eq!(
                    u32::from_le_bytes(current),
                    96_000,
                    "post-alt clock readback"
                );
                let mut pcm = Vec::with_capacity(9600 * 4);
                for i in 0..9600i32 {
                    let v = (((i % 96) - 48) * 20) as i16;
                    pcm.extend_from_slice(&v.to_le_bytes());
                    pcm.extend_from_slice(&(-v).to_le_bytes());
                }
                for _ in 0..3 {
                    stream.write(&pcm)?;
                }
                stream.play()?;
                let start = Instant::now();
                while start.elapsed() < Duration::from_secs(3)
                    && (stream.played_frames() == 0 || stream.stats().completed_transfers == 0)
                {
                    let n = stream.writable_bytes().min(pcm.len());
                    if n >= 4 {
                        stream.write(&pcm[..n - n % 4])?;
                    }
                    thread::sleep(Duration::from_millis(2));
                }
                let stats = stream.stats();
                println!("PCM_STATS {stats:?}");
                assert!(
                    stats.played_frames > 0 && stats.completed_transfers > 0,
                    "no actual PCM completions"
                );
                stream.close()?;
            }
            "full-uac3-clock-bad-optout"
            | "full-uac3-clock-bad-allowset"
            | "full-uac3-clock-bad-skipval"
            | "full-uac3-clock-zero-optout" => {
                uac3_clock_unverified_playback(&dac, fd, &args[2])?;
            }
            mode => match dac.open_stream(&format, listener) {
                Err(error @ Error::ClockUnverified { .. }) => {
                    let expected_reported = if matches!(
                        mode,
                        "bad-cur" | "full-uac3-clock-bad" | "full-uac3-clock-zero"
                    ) {
                        None
                    } else {
                        Some(48_000)
                    };
                    assert!(
                        matches!(error, Error::ClockUnverified { requested_hz: 96_000, reported_hz } if reported_hz == expected_reported)
                    );
                    println!(
                        "EXPECTED_FAILURE mode={mode} code={} error={error:?}",
                        error.code()
                    );
                }
                Err(error) => {
                    return Err(format!("unexpected failure for {mode}: {error:?}").into())
                }
                Ok(stream) => {
                    stream.close()?;
                    return Err(format!("{mode} incorrectly admitted the stream").into());
                }
            },
        }
        assert_eq!(alt(fd)?, 0, "stream teardown must restore alternate zero");
        dac.close()?;
        assert!(
            Dac::await_usb_retirement(Duration::from_secs(3)),
            "USB retirement timed out"
        );
        assert_eq!(alt(fd)?, 0);
        for interface in [1, 0] {
            claim(fd, interface, false)?;
        }
        println!("USBIP_LIFECYCLE_PASS mode={} alt=0 retired=true", args[2]);
        Ok(())
    }
}
#[cfg(target_os = "linux")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    linux::run()
}
#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("usbip_lifecycle requires Linux usbfs");
}
