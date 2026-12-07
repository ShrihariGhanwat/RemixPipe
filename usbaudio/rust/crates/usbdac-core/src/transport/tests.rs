use super::*;

#[cfg(test)]
mod dsd_bitperfect_tests {
    use super::*;

    // Native DSD_U32: input is byte-interleaved [c0_b0, c1_b0, c0_b1, c1_b1, ...].
    // c0 bytes = 10,11,12,13 ; c1 bytes = 20,21,22,23.
    const NATIVE_IN: [i32; 8] = [10, 20, 11, 21, 12, 22, 13, 23];

    #[test]
    fn native_dsd_u32_big_endian_groups_channels() {
        let mut out = [0u8; 8];
        encode_usb_pcm_slots(
            &NATIVE_IN,
            &mut out,
            4,
            1,
            DsdTransportMode::Native,
            2,
            true,
            false,
        )
        .unwrap();
        // BE: each channel word is b0(MSB)..b3(LSB), channel 0 then channel 1.
        assert_eq!(out, [10, 11, 12, 13, 20, 21, 22, 23]);
    }

    #[test]
    fn native_dsd_u32_little_endian_reverses_byte_order() {
        let mut out = [0u8; 8];
        encode_usb_pcm_slots(
            &NATIVE_IN,
            &mut out,
            4,
            1,
            DsdTransportMode::Native,
            2,
            false,
            false,
        )
        .unwrap();
        assert_eq!(out, [13, 12, 11, 10, 23, 22, 21, 20]);
    }

    #[test]
    fn standard_adc3_dsd_le64_reverses_each_channel_word_without_reversing_bits() {
        // Chronological MSB-first bytes, alternating left and right channels.
        let input = [
            0x01, 0x81, 0x02, 0x82, 0x03, 0x83, 0x04, 0x84, 0x05, 0x85, 0x06, 0x86, 0x07, 0x87,
            0x08, 0x88,
        ];
        let mut out = [0; 16];
        encode_usb_pcm_slots(
            &input,
            &mut out,
            8,
            64,
            DsdTransportMode::Native,
            2,
            false,
            false,
        )
        .unwrap();
        assert_eq!(
            out,
            [
                0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01, 0x88, 0x87, 0x86, 0x85, 0x84, 0x83,
                0x82, 0x81
            ]
        );
        let mut partial = [0xaa; 14];
        assert!(encode_usb_pcm_slots(
            &input[..14],
            &mut partial,
            8,
            64,
            DsdTransportMode::Native,
            2,
            false,
            false,
        )
        .is_err());
        assert_eq!(partial, [0xaa; 14]);
    }

    #[test]
    fn source_dsd_bytes_normalize_to_standard_adc3_wire_words() {
        // Raw channel-block sample bytes, not parsed DSF files. A host deblocks
        // them and reverses each byte only for DSF's 1-bit field.
        let dsf_field_1: [[u8; 16]; 2] = [
            [
                0x01, 0x02, 0x04, 0x08, 0x10, 0x20, 0x40, 0x80, 0x69, 0x3c, 0xa5, 0x5a, 0x87, 0xe0,
                0x4b, 0xd2,
            ],
            [
                0x80, 0x40, 0x20, 0x10, 0x08, 0x04, 0x02, 0x01, 0x96, 0xc3, 0x5a, 0xa5, 0xe1, 0x07,
                0xd2, 0x4b,
            ],
        ];
        let dsf_field_8: [[u8; 16]; 2] = [
            [
                0x80, 0x40, 0x20, 0x10, 0x08, 0x04, 0x02, 0x01, 0x96, 0x3c, 0xa5, 0x5a, 0xe1, 0x07,
                0xd2, 0x4b,
            ],
            [
                0x01, 0x02, 0x04, 0x08, 0x10, 0x20, 0x40, 0x80, 0x69, 0xc3, 0x5a, 0xa5, 0x87, 0xe0,
                0x4b, 0xd2,
            ],
        ];
        // Raw DSDIFF audio payload is already byte-interleaved, MSB first.
        let dsdiff: [i32; 32] = [
            0x80, 0x01, 0x40, 0x02, 0x20, 0x04, 0x10, 0x08, 0x08, 0x10, 0x04, 0x20, 0x02, 0x40,
            0x01, 0x80, 0x96, 0x69, 0x3c, 0xc3, 0xa5, 0x5a, 0x5a, 0xa5, 0xe1, 0x87, 0x07, 0xe0,
            0xd2, 0x4b, 0x4b, 0xd2,
        ];
        let normalize_dsf = |blocks: [[u8; 16]; 2], reverse: bool| {
            let mut input = [0i32; 32];
            for frame in 0..16 {
                for channel in 0..2 {
                    let byte = blocks[channel][frame];
                    input[frame * 2 + channel] =
                        i32::from(if reverse { byte.reverse_bits() } else { byte });
                }
            }
            input
        };
        for input in [
            normalize_dsf(dsf_field_1, true),
            normalize_dsf(dsf_field_8, false),
            dsdiff,
        ] {
            let mut out = [0u8; 32];
            encode_usb_pcm_slots(
                &input,
                &mut out,
                8,
                64,
                DsdTransportMode::Native,
                2,
                false,
                false,
            )
            .unwrap();
            assert_eq!(
                out,
                [
                    0x01, 0x02, 0x04, 0x08, 0x10, 0x20, 0x40, 0x80, 0x80, 0x40, 0x20, 0x10, 0x08,
                    0x04, 0x02, 0x01, 0x4b, 0xd2, 0x07, 0xe1, 0x5a, 0xa5, 0x3c, 0x96, 0xd2, 0x4b,
                    0xe0, 0x87, 0xa5, 0x5a, 0xc3, 0x69,
                ]
            );
        }
    }

    #[test]
    fn native_dsd_bit_reverse_flips_each_byte() {
        let mut out = [0u8; 8];
        encode_usb_pcm_slots(
            &NATIVE_IN,
            &mut out,
            4,
            1,
            DsdTransportMode::Native,
            2,
            true,
            true,
        )
        .unwrap();
        let bytes: [u8; 8] = [10, 11, 12, 13, 20, 21, 22, 23];
        let expect: Vec<u8> = bytes.iter().map(|b| b.reverse_bits()).collect();
        assert_eq!(out.to_vec(), expect);
    }

    #[test]
    fn native_dsd_u8_passes_low_byte() {
        let input = [0x100u32 as i32, 0x205u32 as i32];
        let mut out = [0u8; 2];
        encode_usb_pcm_slots(
            &input,
            &mut out,
            1,
            1,
            DsdTransportMode::Native,
            2,
            false,
            false,
        )
        .unwrap();
        assert_eq!(out, [0x00, 0x05]);
    }

    #[test]
    fn dop_word_32bit_emits_marker_in_msb() {
        // marker 0x05 in bits 31:24, dsd0=0x11 @16, dsd1=0x22 @8, low byte 0.
        let w = (0x05u32 << 24) | (0x11 << 16) | (0x22 << 8);
        let mut out = [0u8; 4];
        encode_dop_slots(&[w as i32], &mut out, 4, 32);
        assert_eq!(out, [0x00, 0x22, 0x11, 0x05]);
    }

    #[test]
    fn dop_word_24bit_emits_three_bytes_marker_last() {
        let w = (0xFAu32 << 24) | (0x11 << 16) | (0x22 << 8);
        let mut out = [0u8; 3];
        encode_dop_slots(&[w as i32], &mut out, 3, 24);
        assert_eq!(out, [0x22, 0x11, 0xFA]);
    }

    #[test]
    fn the_quirk_table_resolves_the_dsd_fields() {
        let info = crate::capabilities::DeviceInfo::new(12230, 61546, "MOONDROP Dawn Pro");
        let resolved = crate::settings::Settings::for_device(Default::default(), &info);
        assert!(resolved.dsd_big_endian());
        assert_eq!(resolved.dsd_subslot_override(), Some(4));
        assert!(!resolved.dsd_bit_reverse());
    }

    #[test]
    fn endpoint_usage_bits_map_to_the_public_enum() {
        use crate::capabilities::EndpointUsage;
        assert_eq!(endpoint_usage(UsageType::Data), EndpointUsage::Data);
        assert_eq!(endpoint_usage(UsageType::Feedback), EndpointUsage::Feedback);
        assert_eq!(
            endpoint_usage(UsageType::FeedbackData),
            EndpointUsage::FeedbackData
        );
        assert_eq!(endpoint_usage(UsageType::Reserved), EndpointUsage::Reserved);
    }

    #[test]
    fn an_unknown_device_has_no_dsd_quirk() {
        let info = crate::capabilities::DeviceInfo::new(1, 2, "Mystery DAC");
        let resolved = crate::settings::Settings::for_device(Default::default(), &info);
        assert!(!resolved.dsd_big_endian());
        assert_eq!(resolved.dsd_subslot_override(), None);
    }

    #[test]
    fn audit_dop_valid_alternating_markers() {
        // ss=4 stereo: marker is the last byte of each 4-byte word; channel-0
        // words (L0,L1) alternate 0x05 -> 0xFA.
        let buf: [u8; 16] = [
            0xAA, 0xAA, 0xAA, 0x05, // L0
            0xAA, 0xAA, 0xAA, 0x05, // R0
            0xAA, 0xAA, 0xAA, 0xFA, // L1
            0xAA, 0xAA, 0xAA, 0xFA, // R1
        ];
        assert!(audit_dsd_payload(&buf, DsdTransportMode::DoP, 4, 2));
    }

    #[test]
    fn audit_dop_rejects_bad_marker_byte() {
        let buf: [u8; 8] = [0xAA, 0xAA, 0xAA, 0x05, 0xAA, 0xAA, 0xAA, 0x00];
        assert!(!audit_dsd_payload(&buf, DsdTransportMode::DoP, 4, 2));
    }

    #[test]
    fn dop_ring_preserves_phase_through_starvation_and_resume() {
        let mut ring = PcmRing::new(9, 2);
        assert_eq!(ring.capacity_samples % 2, 0);
        assert_eq!(
            ring.push_samples(&[0xfa112200u32 as i32, 0xfa334400u32 as i32]),
            2
        );
        let mut first = [0i32; 6];
        assert!(ring.pop_into_or_pad(&mut first, 2, DsdTransportMode::DoP));
        assert_eq!(
            first.map(|s| s as u32),
            [0x05112200, 0x05334400, 0xfa696900, 0xfa696900, 0x05696900, 0x05696900,]
        );
        assert_eq!(ring.push_samples(&[0x05556600, 0x05778800, 99]), 2);
        let mut resumed = [0i32; 2];
        assert!(!ring.pop_into_or_pad(&mut resumed, 2, DsdTransportMode::DoP));
        assert_eq!(resumed.map(|s| s as u32), [0xfa556600, 0xfa778800]);
    }

    #[test]
    fn dop_audit_rejects_disagreeing_channel_markers() {
        let payload = [0, 0, 0x05, 0, 0, 0xFA, 0, 0, 0xFA, 0, 0, 0x05];
        assert!(!audit_dsd_payload(&payload, DsdTransportMode::DoP, 3, 2));
    }

    #[test]
    fn audit_dop_rejects_non_alternating_or_short() {
        // two channel-0 words with identical marker -> no alternation
        let flat: [u8; 16] = [
            0xAA, 0xAA, 0xAA, 0x05, 0xAA, 0xAA, 0xAA, 0x05, 0xAA, 0xAA, 0xAA, 0x05, 0xAA, 0xAA,
            0xAA, 0x05,
        ];
        assert!(!audit_dsd_payload(&flat, DsdTransportMode::DoP, 4, 2));
        // fewer than 2 words
        assert!(!audit_dsd_payload(
            &[0, 0, 0, 0x05],
            DsdTransportMode::DoP,
            4,
            2
        ));
    }

    #[test]
    fn audit_dop_24bit_marker_in_last_byte() {
        // ss=3: marker at byte[2]. L0=0x05, L1=0xFA (stereo -> 4 words).
        let buf: [u8; 12] = [
            0xAA, 0xAA, 0x05, 0xAA, 0xAA, 0x05, 0xAA, 0xAA, 0xFA, 0xAA, 0xAA, 0xFA,
        ];
        assert!(audit_dsd_payload(&buf, DsdTransportMode::DoP, 3, 2));
    }

    #[test]
    fn audit_native_requires_nonzero() {
        assert!(audit_dsd_payload(
            &[0x00, 0x55, 0x00],
            DsdTransportMode::Native,
            1,
            2
        ));
        assert!(!audit_dsd_payload(
            &[0, 0, 0, 0],
            DsdTransportMode::Native,
            1,
            2
        ));
        assert!(!audit_dsd_payload(&[], DsdTransportMode::Native, 1, 2));
    }

    #[test]
    fn audit_pcm_accepts_varying_16bit_stereo() {
        // stride = ss(2) * ch(2) = 4; channel-0 words at 0 and 4 differ.
        let buf: [u8; 8] = [
            0x00, 0x00, 0x00, 0x00, // L0 = 0
            0x01, 0x00, 0x00, 0x00, // L1 = 1
        ];
        assert!(audit_pcm_payload(&buf, 2, 2));
    }

    #[test]
    fn audit_pcm_rejects_dead_pipeline_all_zero() {
        let buf = [0u8; 64];
        assert!(!audit_pcm_payload(&buf, 2, 2));
    }

    #[test]
    fn audit_pcm_rejects_stuck_constant_dc() {
        // every 16-bit sample = 0x0100 (DC); channel-0 never varies.
        let buf: [u8; 16] = [
            0x00, 0x01, 0x00, 0x01, 0x00, 0x01, 0x00, 0x01, 0x00, 0x01, 0x00, 0x01, 0x00, 0x01,
            0x00, 0x01,
        ];
        assert!(!audit_pcm_payload(&buf, 2, 2));
    }

    #[test]
    fn audit_pcm_accepts_24bit_packed_subslot() {
        // ss=3 stereo, stride=6; channel-0 samples differ.
        let buf: [u8; 12] = [
            0x00, 0x00, 0x01, 0x00, 0x00, 0x02, // L0
            0xFF, 0xFF, 0x7F, 0x00, 0x00, 0x03, // L1
        ];
        assert!(audit_pcm_payload(&buf, 3, 2));
    }

    #[test]
    fn audit_pcm_rejects_empty_and_short() {
        assert!(!audit_pcm_payload(&[], 2, 2));
        assert!(!audit_pcm_payload(&[0, 0], 2, 2)); // < 2 frames
        assert!(!audit_pcm_payload(&[1, 2, 3, 4], 0, 2)); // zero subslot
    }

    #[test]
    fn effective_ring_rate_uses_byte_rate_for_native() {
        // DSD64: dsd_bit_rate 2_822_400 -> byte rate 352_800, wire rate 88_200.
        let native = PlaybackFormat {
            pcm_encoding: crate::transport::PcmEncoding::Signed,
            sample_rate: 88_200,
            bit_depth: 1,
            channels: 2,
            is_dop: false,
            dsd_transport: DsdTransportMode::Native,
            dsd_bit_rate: 2_822_400,
        };
        assert_eq!(effective_ring_rate(&native), 352_800);
        let pcm = PlaybackFormat {
            pcm_encoding: crate::transport::PcmEncoding::Signed,
            sample_rate: 96_000,
            bit_depth: 24,
            channels: 2,
            is_dop: false,
            dsd_transport: DsdTransportMode::None,
            dsd_bit_rate: 0,
        };
        assert_eq!(effective_ring_rate(&pcm), 96_000);
    }

    /// Half of the last fixed-point digit of a report, in Hz: the decoder cannot
    /// be closer to the true rate than the report's own resolution allows.
    fn half_lsb_hz(fraction_bits: u32, microframes_per_second: f64) -> f64 {
        0.5 * microframes_per_second / f64::from(1u32 << fraction_bits)
    }

    #[test]
    fn feedback_uses_usb_speed_timebase_not_feedback_poll_interval() {
        // UAC2 high-speed feedback is samples per microframe. A report of 44.1
        // at a 125 us data service interval is 352.8 kHz, regardless of whether
        // the feedback endpoint itself is polled every 1 ms. 44.1 is not
        // representable in 16.16, so the decoded rate is within half an LSB
        // (0.06 Hz at 8000 microframes/s) of 352800, not exact.
        let raw = (44.1f64 * 65_536.0).round() as u32;
        let (frames_per_packet, estimated_rate) =
            decode_feedback_report(&raw.to_le_bytes(), 125, Speed::High).unwrap();
        assert!((frames_per_packet - 44.1).abs() <= 0.5 / 65_536.0 + 1e-12);
        assert!((estimated_rate - 352_800.0).abs() <= half_lsb_hz(16, 8_000.0) + 1e-9);

        // A value that 16.16 holds exactly decodes exactly.
        let exact = ((44.0 + 0.125) * 65_536.0) as u32;
        let (frames, rate) =
            decode_feedback_report(&exact.to_le_bytes(), 125, Speed::High).unwrap();
        assert_eq!(frames, 44.125);
        assert_eq!(rate, 353_000.0);
    }

    #[test]
    fn feedback_full_speed_uses_one_millisecond_timebase() {
        let raw = (48.0f64 * 16_384.0) as u32;
        let bytes = [raw as u8, (raw >> 8) as u8, (raw >> 16) as u8];
        let (frames_per_packet, estimated_rate) =
            decode_feedback_report(&bytes, 1_000, Speed::Full).unwrap();
        assert!((frames_per_packet - 48.0).abs() < 0.001);
        assert!((estimated_rate - 48_000.0).abs() < 0.01);
    }

    #[test]
    fn feedback_q10_14_uses_high_speed_timebase() {
        // 10.14 feedback is still samples per microframe on a high-speed link.
        // Its resolution is 1/16384 frame per microframe, i.e. 0.49 Hz at
        // 8000 microframes/s, so 44.1 decodes to within 0.25 Hz of 352800.
        let raw = (44.1f64 * 16_384.0).round() as u32;
        let bytes = [raw as u8, (raw >> 8) as u8, (raw >> 16) as u8];
        let (frames_per_packet, estimated_rate) =
            decode_feedback_report(&bytes, 125, Speed::High).unwrap();
        assert!((frames_per_packet - 44.1).abs() <= 0.5 / 16_384.0 + 1e-12);
        assert!((estimated_rate - 352_800.0).abs() <= half_lsb_hz(14, 8_000.0) + 1e-9);

        let exact = ((44.0 + 0.25) * 16_384.0) as u32;
        let bytes = [exact as u8, (exact >> 8) as u8, (exact >> 16) as u8];
        let (frames, rate) = decode_feedback_report(&bytes, 125, Speed::High).unwrap();
        assert_eq!(frames, 44.25);
        assert_eq!(rate, 354_000.0);
    }
}

#[cfg(test)]
mod transport_loss_tests {
    use super::*;

    fn streaming_state(runtime_stats: Arc<RuntimeStats>) -> SessionState {
        test_state(Some(runtime_stats))
    }

    /// The PCM wire audit is process-global. Satisfy it so the only thing that
    /// can change `direct_path_is_bit_perfect` in these tests is the latch.
    fn new_stream_stats() -> Arc<RuntimeStats> {
        USB_PCM_PAYLOAD_LATCH.lock().observe(true, Instant::now());
        Arc::new(RuntimeStats::new(44_100, 2, 200, 100, 100, 100))
    }

    fn lossy_tracker(lost_frames: u64) -> LossTracker {
        let mut tracker = LossTracker::new(LossLimits {
            max_consecutive_lossy_urbs: IsoQueueGeometry::default_for(125)
                .max_consecutive_lossy_urbs(),
            max_lost_frames: u64::MAX,
        });
        tracker.record(
            44,
            UrbLoss {
                lost_frames,
                ..UrbLoss::default()
            },
        );
        tracker
    }

    #[test]
    fn explicit_feedback_live_lock_gates_bit_perfect() {
        let _latch = PAYLOAD_LATCH_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let stats = new_stream_stats();
        let state = streaming_state(Arc::clone(&stats));
        stats.feedback_required.store(true, Ordering::Release);
        assert_eq!(
            bit_perfect_blocker(&state),
            Some(BitPerfectBlocker::FeedbackUnlocked)
        );
        stats.feedback_locked.store(true, Ordering::Release);
        assert_eq!(bit_perfect_blocker(&state), None);
        stats.feedback_locked.store(false, Ordering::Release);
        assert_eq!(
            bit_perfect_blocker(&state),
            Some(BitPerfectBlocker::FeedbackUnlocked)
        );
        stats.feedback_required.store(false, Ordering::Release);
        assert_eq!(bit_perfect_blocker(&state), None);
    }

    #[test]
    fn lost_frames_clear_the_bit_perfect_claim_until_a_new_stream() {
        let _latch = PAYLOAD_LATCH_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let stats = new_stream_stats();
        let state = streaming_state(Arc::clone(&stats));
        assert!(direct_path_is_bit_perfect(&state));

        publish_transport_loss(&stats, &lossy_tracker(3));
        assert!(stats.transport_loss_latched());
        assert_eq!(stats.lost_frames.load(Ordering::Relaxed), 3);
        assert!(!direct_path_is_bit_perfect(&state));
        assert_eq!(
            bit_perfect_release_reason(&state),
            "audio lost on the USB transport"
        );

        // A new stream gets fresh runtime stats, so it starts unlatched.
        let next_stream = streaming_state(new_stream_stats());
        assert!(direct_path_is_bit_perfect(&next_stream));
    }

    #[test]
    fn a_lossless_tracker_never_latches_the_stream() {
        let _latch = PAYLOAD_LATCH_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let stats = new_stream_stats();
        let state = streaming_state(Arc::clone(&stats));
        publish_transport_loss(&stats, &lossy_tracker(0));
        assert!(!stats.transport_loss_latched());
        assert_eq!(stats.lost_frames.load(Ordering::Relaxed), 0);
        assert!(direct_path_is_bit_perfect(&state));
    }

    #[test]
    fn publish_mirrors_every_counter() {
        let _latch = PAYLOAD_LATCH_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let stats = new_stream_stats();
        let mut tracker = LossTracker::new(LossLimits {
            max_consecutive_lossy_urbs: IsoQueueGeometry::default_for(125)
                .max_consecutive_lossy_urbs(),
            max_lost_frames: u64::MAX,
        });
        tracker.record(
            44,
            UrbLoss {
                timed_out: true,
                lost_frames: 44,
                short_packets: 0,
                zero_packets: 0,
                held: false,
                transport_failed: false,
            },
        );
        tracker.record(
            44,
            UrbLoss {
                timed_out: false,
                lost_frames: 6,
                short_packets: 2,
                zero_packets: 1,
                held: false,
                transport_failed: false,
            },
        );
        publish_transport_loss(&stats, &tracker);
        assert_eq!(stats.lost_frames.load(Ordering::Relaxed), 50);
        assert_eq!(stats.short_packets.load(Ordering::Relaxed), 2);
        assert_eq!(stats.zero_packets.load(Ordering::Relaxed), 1);
        assert_eq!(stats.data_urb_timeouts.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn the_lost_audio_budget_is_about_a_tenth_of_a_second() {
        let frames = lost_frame_budget(44_100, USB_MAX_LOST_AUDIO_MS);
        assert_eq!(frames, 4_410);
        // Three of the default 2 ms transfers, at every service interval.
        for interval in [125, 250, 500, 1_000] {
            assert_eq!(
                IsoQueueGeometry::default_for(interval).max_consecutive_lossy_urbs(),
                3,
                "{interval} us"
            );
        }
    }
}

#[cfg(test)]
mod pcm_ring_hold_tests {
    use super::*;

    fn dop_frame(marker_bits: u32, payload: u32) -> [i32; 2] {
        [(marker_bits << 24 | payload) as i32; 2]
    }

    fn markers(output: &[i32], channels: usize) -> Vec<u32> {
        output
            .chunks_exact(channels)
            .map(|frame| {
                assert!(
                    frame
                        .iter()
                        .all(|s| (*s as u32) >> 24 == (frame[0] as u32) >> 24),
                    "channels of one frame must share a marker: {frame:x?}"
                );
                (frame[0] as u32) >> 24
            })
            .collect()
    }

    #[test]
    fn clear_discards_queued_audio_and_waits_for_a_whole_transfer() {
        let mut ring = PcmRing::new(16, 2);
        assert_eq!(ring.push_samples(&[1, 2, 3, 4, 5, 6, 7, 8]), 8);
        ring.clear();
        assert_eq!(ring.len_samples(), 0);

        // Nothing to play yet: hold silence instead of reporting an underrun.
        assert!(ring.awaiting_refill(4));
        assert_eq!(ring.push_samples(&[20, 21]), 2);
        assert!(ring.awaiting_refill(4), "half a transfer is not enough");
        assert_eq!(ring.push_samples(&[22, 23]), 2);
        assert!(!ring.awaiting_refill(4));

        let mut out = [0i32; 4];
        assert!(!ring.pop_into_or_pad(&mut out, 2, DsdTransportMode::None));
        assert_eq!(out, [20, 21, 22, 23], "only post-clear audio is played");

        // The hold is one-shot: a later drain is a genuine underrun again.
        assert!(!ring.awaiting_refill(4));
        assert!(ring.pop_into_or_pad(&mut out, 2, DsdTransportMode::None));
    }

    #[test]
    fn paused_pcm_silence_does_not_consume_the_ring() {
        let mut ring = PcmRing::new(16, 2);
        assert_eq!(ring.push_samples(&[1, 2, 3, 4, 5, 6]), 6);

        let mut first = [0i32; 2];
        assert!(!ring.pop_into_or_pad(&mut first, 2, DsdTransportMode::None));
        assert_eq!(first, [1, 2]);

        let mut paused = [9i32; 8];
        ring.fill_wire_silence(&mut paused, DsdTransportMode::None);
        assert_eq!(paused, [0; 8]);
        assert_eq!(ring.len_samples(), 4, "pause must keep the queued audio");

        let mut resumed = [0i32; 4];
        assert!(!ring.pop_into_or_pad(&mut resumed, 2, DsdTransportMode::None));
        assert_eq!(
            resumed,
            [3, 4, 5, 6],
            "nothing lost or repeated across pause"
        );
    }

    #[test]
    fn paused_native_dsd_silence_is_the_idle_pattern_not_dc() {
        let mut ring = PcmRing::new(16, 2);
        assert_eq!(ring.push_samples(&[0x11, 0x22]), 2);

        let mut paused = [0i32; 4];
        ring.fill_wire_silence(&mut paused, DsdTransportMode::Native);
        assert_eq!(paused, [0x69; 4]);
        assert_eq!(ring.len_samples(), 2);
    }

    #[test]
    fn dop_markers_alternate_across_paused_and_resumed_pops() {
        let mut ring = PcmRing::new(16, 2);
        // Stale marker bits on the queued frames must not leak onto the wire.
        for frame in [
            dop_frame(0xAA, 0x112233),
            dop_frame(0xAA, 0x445566),
            dop_frame(0xAA, 0x778899),
        ] {
            assert_eq!(ring.push_samples(&frame), 2);
        }

        let mut before = [0i32; 2];
        assert!(!ring.pop_into_or_pad(&mut before, 2, DsdTransportMode::DoP));
        let mut paused = [0i32; 6];
        ring.fill_wire_silence(&mut paused, DsdTransportMode::DoP);
        let mut after = [0i32; 4];
        assert!(!ring.pop_into_or_pad(&mut after, 2, DsdTransportMode::DoP));

        let mut wire = Vec::new();
        wire.extend_from_slice(&before);
        wire.extend_from_slice(&paused);
        wire.extend_from_slice(&after);
        assert_eq!(
            markers(&wire, 2),
            [0x05, 0xFA, 0x05, 0xFA, 0x05, 0xFA],
            "one unbroken 05/FA alternation across pause and resume"
        );
        assert_eq!(paused.map(|s| s as u32 & 0x00ff_ffff), [0x696900; 6]);
        assert_eq!(
            after.map(|s| s as u32 & 0x00ff_ffff),
            [0x445566, 0x445566, 0x778899, 0x778899],
            "the retained audio resumes where it stopped"
        );
    }

    #[test]
    fn clear_keeps_the_dop_marker_phase() {
        let mut ring = PcmRing::new(16, 2);
        let mut first = [0i32; 2];
        ring.fill_wire_silence(&mut first, DsdTransportMode::DoP);
        assert_eq!(markers(&first, 2), [0x05]);

        ring.clear();
        let mut next = [0i32; 4];
        ring.fill_wire_silence(&mut next, DsdTransportMode::DoP);
        assert_eq!(markers(&next, 2), [0xFA, 0x05]);
    }

    pub(super) fn pcm_candidate() -> IsoStreamCandidate {
        IsoStreamCandidate {
            configuration_number: 1,
            interface_number: 1,
            alt_setting: 1,
            endpoint_address: 0x01,
            endpoint_interval: 1,
            service_interval_us: 125,
            usb_speed: Speed::High,
            max_packet_bytes: 1024,
            sync_type: SyncType::Adaptive,
            usage_type: UsageType::Data,
            format_tag: FORMAT_TAG_PCM,
            uac2_formats: Some(1),
            native_dsd: None,
            channels: 2,
            subslot_size: 2,
            bit_resolution: 16,
            sample_rates: vec![48_000],
            refresh: 0,
            synch_address: 0,
            feedback_endpoint: None,
            implicit_feedback: None,
            terminal_link: None,
            is_uac1: false,
            pcm_big_endian: false,
        }
    }

    #[test]
    fn feedback_timebase_hint_is_scoped_to_the_session_and_usb_route() {
        let mut candidate = pcm_candidate();
        let feedback = FeedbackEndpoint {
            refresh: 0,
            address: 0x81,
            transfer_type: TransferType::Isochronous,
            interval: 4,
            service_interval_us: 1_000,
            max_packet_bytes: 4,
        };
        let route = FeedbackTimebaseRoute::new(&candidate, feedback);
        let session = test_state(None);
        session
            .service_interval_feedback_routes
            .lock()
            .insert(route);
        assert!(session
            .clone()
            .service_interval_feedback_routes
            .lock()
            .contains(&route));
        assert!(!test_state(None)
            .service_interval_feedback_routes
            .lock()
            .contains(&route));
        candidate.alt_setting += 1;
        let other_alt = FeedbackTimebaseRoute::new(&candidate, feedback);
        assert!(!session
            .service_interval_feedback_routes
            .lock()
            .contains(&other_alt));
    }

    #[test]
    fn native_dsd_cannot_negotiate_or_open_a_pcm_alternate() {
        let mut candidate = pcm_candidate();
        candidate.subslot_size = 4;
        candidate.bit_resolution = 32;
        let requested = PlaybackFormat {
            pcm_encoding: crate::transport::PcmEncoding::Signed,
            sample_rate: 88_200,
            bit_depth: 1,
            channels: 2,
            is_dop: false,
            dsd_transport: DsdTransportMode::Native,
            dsd_bit_rate: 2_822_400,
        };
        assert_eq!(
            transport_compatibility_penalty_for_candidate(&candidate, requested),
            u32::MAX
        );
        assert!(validate_transport_against_playback_format(&candidate, requested).is_err());
        candidate.format_tag = FORMAT_TAG_DSD;
        candidate.bit_resolution = 1;
        // A format tag alone cannot authorize native wire packing.
        assert_eq!(
            transport_compatibility_penalty_for_candidate(&candidate, requested),
            u32::MAX
        );
        assert!(validate_transport_against_playback_format(&candidate, requested).is_err());
        candidate.native_dsd = Some(native_dsd::NativeDsdProfile {
            word_bytes: 4,
            big_endian: false,
            bit_reverse: false,
            origin: native_dsd::NativeDsdOrigin::HostPolicy,
        });
        assert_eq!(
            transport_compatibility_penalty_for_candidate(&candidate, requested),
            0
        );
        assert!(validate_transport_against_playback_format(&candidate, requested).is_ok());
    }

    fn prepare(
        ring: &Arc<Mutex<PcmRing>>,
        stats: &RuntimeStats,
        paused: bool,
    ) -> IsoTransferPayload {
        stats.paused.store(paused, Ordering::Release);
        let candidate = pcm_candidate();
        let mut scheduler = IsoPacketScheduler::new(48_000, 4, candidate.service_interval_us);
        prepare_iso_transfer_payload(
            &mut scheduler,
            ring,
            stats,
            &candidate,
            2,
            2,
            4,
            DsdTransportMode::None,
            false,
            false,
        )
        .unwrap()
        .unwrap()
    }

    fn deep_ring_stats() -> RuntimeStats {
        let config = crate::config::DacConfig::default();
        RuntimeStats::new(
            48_000,
            2,
            config.buffer_capacity_ms as usize,
            config.buffer_target_ms as usize,
            config.start_threshold_ms as usize,
            config.processing_buffer_target_ms as usize,
        )
    }

    #[test]
    fn held_transfers_are_silent_unconsumed_and_not_underruns() {
        let _latch = PAYLOAD_LATCH_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let stats = deep_ring_stats();
        let threshold = stats.start_threshold_samples;
        let ring = Arc::new(Mutex::new(PcmRing::new(stats.buffer_capacity_samples, 2)));
        // Distinct 16-bit values so the payload audit sees real audio.
        let music: Vec<i32> = (1..=20_000).map(|i| i << 16).collect();
        assert_eq!(ring.lock().push_samples(&music), 20_000);
        USB_PCM_PAYLOAD_LATCH.lock().reset();

        let paused = prepare(&ring, &stats, true);
        assert!(!paused.underrun);
        assert!(paused.held, "a paused transfer is marked held");
        assert!(paused.transfer_buffer.iter().all(|byte| *byte == 0));
        assert_eq!(ring.lock().len_samples(), 20_000, "pause consumes nothing");
        {
            let latch = USB_PCM_PAYLOAD_LATCH.lock();
            assert!(!latch.is_verified());
            assert_eq!(latch.constant_for(Instant::now()), None, "audit untouched");
        }

        let playing = prepare(&ring, &stats, false);
        assert!(!playing.underrun);
        assert!(!playing.held, "audio from the ring is never held");
        assert!(playing.transfer_buffer.iter().any(|byte| *byte != 0));
        let consumed = 20_000 - ring.lock().len_samples();
        assert_eq!(consumed, playing.packet_samples.len());
        assert_eq!(
            playing.packet_samples[0],
            1 << 16,
            "resume starts at the pause point"
        );
        assert!(USB_PCM_PAYLOAD_LATCH.lock().is_verified());

        // A flushed ring holds silence until it has the start threshold.
        ring.lock().clear();
        let flushed = prepare(&ring, &stats, false);
        assert!(!flushed.underrun, "a flush is not an underrun");
        assert!(flushed.held, "the post-flush refill wait is held silence");
        assert!(flushed.transfer_buffer.iter().all(|byte| *byte == 0));
        assert_eq!(ring.lock().len_samples(), 0);

        // Below the threshold the hold goes on, however much has arrived.
        assert_eq!(
            ring.lock().push_samples(&music[..threshold - 2]),
            threshold - 2
        );
        let waiting = prepare(&ring, &stats, false);
        assert!(waiting.held && !waiting.underrun);
        assert_eq!(
            ring.lock().len_samples(),
            threshold - 2,
            "a hold consumes nothing"
        );

        // At the threshold it ends, and a later drain is a genuine underrun.
        assert_eq!(ring.lock().push_samples(&music[..2]), 2);
        let refilled = prepare(&ring, &stats, false);
        assert!(!refilled.underrun && !refilled.held);
        let queued = ring.lock().len_samples();
        ring.lock()
            .pop_into_or_pad(&mut vec![0; queued], 2, DsdTransportMode::None);
        let drained = prepare(&ring, &stats, false);
        assert!(drained.underrun, "a drain after the refill is an underrun");
        assert!(!drained.held, "an underrun is padding, not a hold");
    }

    #[test]
    fn the_buffer_is_deep_but_the_stream_starts_and_resumes_on_a_small_threshold() {
        let stats = deep_ring_stats();
        let frames_per_ms = 48;
        assert_eq!(stats.buffer_target_samples, frames_per_ms * 250 * 2);
        assert_eq!(stats.buffer_capacity_samples, frames_per_ms * 500 * 2);
        assert_eq!(stats.start_threshold_samples, frames_per_ms * 100 * 2);
        assert_eq!(stats.processing_target_samples, frames_per_ms * 100 * 2);
        assert!(stats.start_threshold_samples < stats.buffer_target_samples);
        assert!(stats.buffer_target_samples < stats.buffer_capacity_samples);

        // A target below the threshold lowers the threshold with it.
        let shallow = RuntimeStats::new(48_000, 2, 100, 50, 100, 50);
        assert_eq!(
            shallow.start_threshold_samples,
            shallow.buffer_target_samples
        );
    }

    #[test]
    fn software_gain_switches_the_recommended_depth_to_the_processing_target() {
        let stats = deep_ring_stats();
        assert_eq!(stats.active_target_samples(), stats.buffer_target_samples);
        stats.gain_bits.store(0.5f32.to_bits(), Ordering::Relaxed);
        assert_eq!(
            stats.active_target_samples(),
            stats.processing_target_samples
        );
        stats.gain_bits.store(1.0f32.to_bits(), Ordering::Relaxed);
        assert_eq!(stats.active_target_samples(), stats.buffer_target_samples);
    }

    #[test]
    fn the_host_processing_hint_switches_the_recommended_depth_like_software_gain() {
        let stats = deep_ring_stats();
        assert_eq!(stats.active_target_samples(), stats.buffer_target_samples);
        assert_eq!(stats.active_target_ms(), 250);
        stats.host_processing.store(true, Ordering::Relaxed);
        assert_eq!(
            stats.active_target_samples(),
            stats.processing_target_samples
        );
        assert_eq!(stats.active_target_ms(), 100);
        stats.host_processing.store(false, Ordering::Relaxed);
        assert_eq!(stats.active_target_samples(), stats.buffer_target_samples);
        // A bitstream is never live.
        stats.raw_bitstream.store(true, Ordering::Relaxed);
        stats.host_processing.store(true, Ordering::Relaxed);
        assert_eq!(stats.active_target_samples(), stats.buffer_target_samples);
    }

    #[test]
    fn a_flush_clears_the_ring_and_starts_a_new_epoch() {
        let stats = deep_ring_stats();
        let ring = Mutex::new(PcmRing::new(stats.buffer_capacity_samples, 2));
        let music: Vec<i32> = (1..=4_000).collect();
        assert_eq!(ring.lock().push_samples(&music), 4_000);
        stats.buffered_samples.store(4_000, Ordering::Relaxed);
        stats.inflight_music_frames.store(96, Ordering::Relaxed);
        stats.draining.store(true, Ordering::Relaxed);

        assert_eq!(flush_ring(&ring, &stats), 4_000);
        assert_eq!(ring.lock().len_samples(), 0);
        assert_eq!(stats.buffered_samples.load(Ordering::Relaxed), 0);
        assert_eq!(stats.inflight_music_frames.load(Ordering::Relaxed), 0);
        assert_eq!(stats.flush_epoch.load(Ordering::Relaxed), 1);
        assert!(
            !stats.draining.load(Ordering::Relaxed),
            "a flush ends drain so the stream can be reused"
        );

        // Audio written after the flush is queued normally.
        assert_eq!(ring.lock().push_samples(&music[..960]), 960);
        assert_eq!(ring.lock().len_samples(), 960);
        assert_eq!(flush_ring(&ring, &stats), 960);
        assert_eq!(stats.flush_epoch.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn a_resubmitted_slot_carries_nothing_over_from_the_completed_transfer() {
        // A timed-out URB is accounted from its own queued frame count when it
        // completes, then the slot is resubmitted with a fresh payload. Nothing
        // of the finished transfer may survive into the next one, or the same
        // frames would be counted again.
        let mut slot = IsoTransferSlot::new(0, 16, 1024).unwrap();
        slot.queued_frame_count = 96;
        slot.queued_underrun = true;
        slot.queued_held = true;
        slot.queued_music_frames = 96;
        slot.queued_epoch = 3;
        slot.in_flight = true;
        slot.publish_completion_for_test();
        assert!(slot.take_completion().is_some());
        slot.mark_completed();

        assert_eq!(slot.queued_frame_count, 0);
        assert!(!slot.queued_underrun);
        assert!(!slot.queued_held);
        assert_eq!(slot.queued_music_frames, 0);
        assert!(!slot.in_flight);
    }

    #[test]
    fn ring_pops_report_how_much_of_the_output_was_music() {
        let mut ring = PcmRing::new(16, 2);
        assert_eq!(ring.push_samples(&[1, 2, 3, 4, 5, 6]), 6);

        let mut full = [0i32; 4];
        assert_eq!(
            ring.pop_music_into_or_pad(&mut full, 2, DsdTransportMode::None),
            RingPop {
                underrun: false,
                music_samples: 4
            }
        );

        // Two samples left for an eight-sample transfer: six are padding.
        let mut short = [9i32; 8];
        assert_eq!(
            ring.pop_music_into_or_pad(&mut short, 2, DsdTransportMode::None),
            RingPop {
                underrun: true,
                music_samples: 2
            }
        );
        assert_eq!(short, [5, 6, 0, 0, 0, 0, 0, 0]);

        // Dry: nothing but padding.
        let mut dry = [9i32; 4];
        assert_eq!(
            ring.pop_music_into_or_pad(&mut dry, 2, DsdTransportMode::None),
            RingPop {
                underrun: true,
                music_samples: 0
            }
        );
    }

    #[test]
    fn transfers_report_their_music_frames_and_the_flush_epoch_they_were_filled_in() {
        let _latch = PAYLOAD_LATCH_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let stats = deep_ring_stats();
        let threshold = stats.start_threshold_samples;
        let ring = Arc::new(Mutex::new(PcmRing::new(stats.buffer_capacity_samples, 2)));
        let music: Vec<i32> = (1..=20_000).map(|i| i << 16).collect();
        assert_eq!(ring.lock().push_samples(&music), 20_000);

        // Playing: every frame of the transfer is music.
        let playing = prepare(&ring, &stats, false);
        assert_eq!(playing.music_frames, playing.frame_count);
        assert_eq!(playing.epoch, 0);

        // Paused: a held transfer carries no music.
        let paused = prepare(&ring, &stats, true);
        assert_eq!(paused.music_frames, 0);
        assert!(paused.frame_count > 0);

        // A flush starts a new epoch; the refill wait is held silence.
        ring.lock().clear();
        let refilling = prepare(&ring, &stats, false);
        assert_eq!(refilling.music_frames, 0);
        assert_eq!(refilling.epoch, 1, "filled after the flush");

        // Back at the start threshold the hold ends and music flows again.
        assert_eq!(ring.lock().push_samples(&music[..threshold]), threshold);
        let full = prepare(&ring, &stats, false);
        assert!(!full.held);
        assert_eq!(full.music_frames, full.frame_count);
        assert_eq!(full.epoch, 1);

        // Underrun: only what the ring still had is music, the rest is padding.
        let queued = ring.lock().len_samples();
        ring.lock()
            .pop_into_or_pad(&mut vec![0; queued - 10], 2, DsdTransportMode::None);
        let dry = prepare(&ring, &stats, false);
        assert!(dry.underrun);
        assert_eq!(dry.music_frames, 5, "ten samples are five stereo frames");
        assert!(dry.music_frames < dry.frame_count, "padding is not music");
        assert_eq!(dry.epoch, 1);
    }

    #[test]
    fn output_latency_is_the_ring_plus_the_current_epochs_music_on_the_bus() {
        let stats = RuntimeStats::new(48_000, 2, 200, 100, 100, 100);
        // 4800 samples = 2400 frames = 50 ms in the ring.
        stats.buffered_samples.store(4_800, Ordering::Relaxed);
        assert_eq!(stats.output_latency_frames(), 2_400);

        // Three transfers on the bus: music of this epoch, held silence, and
        // music from before a flush.
        let mut slots: Vec<IsoTransferSlot> = (0..3)
            .map(|i| IsoTransferSlot::new(i, 16, 1024).unwrap())
            .collect();
        for (slot, (epoch, music)) in slots.iter_mut().zip([(1, 96), (1, 0), (0, 96)]) {
            slot.in_flight = true;
            slot.queued_epoch = epoch;
            slot.queued_music_frames = music;
        }
        stats.flush_epoch.store(1, Ordering::Release);
        publish_inflight_music(&slots, &stats);
        assert_eq!(stats.inflight_music_frames.load(Ordering::Relaxed), 96);
        assert_eq!(stats.output_latency_frames(), 2_400 + 96);
        assert!((stats.output_latency_ms() - (2_496.0 * 1_000.0 / 48_000.0)).abs() < 1e-9);

        // A transfer that has completed is no longer in flight.
        slots[0].publish_completion_for_test();
        assert!(slots[0].take_completion().is_some());
        slots[0].mark_completed();
        publish_inflight_music(&slots, &stats);
        assert_eq!(stats.inflight_music_frames.load(Ordering::Relaxed), 0);
        assert_eq!(stats.output_latency_frames(), 2_400);
        // The other two in-flight markers model submissions only, not native URBs.
        for slot in &mut slots[1..] {
            slot.in_flight = false;
        }
    }
}

/// The push seams of the stream: what the host writes, what the output thread
/// prepares from it, and the counters in between. The output thread's USB I/O is
/// replaced by calling the same `prepare_iso_transfer_payload` and
/// `account_completed_transfer` the loop calls.
#[cfg(test)]
mod push_stream_tests {
    use super::pcm_ring_hold_tests::pcm_candidate;
    use super::*;
    use crate::events::{DacEvent, DacListener, EventHub, StreamState};
    use parking_lot::Mutex as PlMutex;

    #[derive(Default)]
    struct Collector(PlMutex<Vec<DacEvent>>);

    impl DacListener for Collector {
        fn on_event(&self, event: DacEvent) {
            self.0.lock().push(event);
        }
    }

    impl Collector {
        fn wait_for(&self, count: usize) -> Vec<DacEvent> {
            for _ in 0..400 {
                if self.0.lock().len() >= count {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            self.0.lock().clone()
        }
    }

    struct Rig {
        shared: Arc<StreamShared>,
        hub: EventSink,
        events: Arc<Collector>,
        candidate: IsoStreamCandidate,
        scheduler: IsoPacketScheduler,
        played: PlayedMusicCounter,
        in_flight: Vec<IsoTransferPayload>,
    }

    impl Rig {
        fn new(subslot: u8, bits: u8, channels: u16, transport: DsdTransportMode) -> Self {
            let config = crate::config::DacConfig::default();
            let rate = 48_000;
            let stats = Arc::new(RuntimeStats::new(
                rate,
                usize::from(channels),
                config.buffer_capacity_ms as usize,
                config.buffer_target_ms as usize,
                config.start_threshold_ms as usize,
                config.processing_buffer_target_ms as usize,
            ));
            let ring = Arc::new(Mutex::new(PcmRing::new(
                stats.buffer_capacity_samples,
                usize::from(channels),
            )));
            let hub = EventHub::start();
            let events = Arc::new(Collector::default());
            hub.set_stream_listener(Some(events.clone()));
            let format = PlaybackFormat {
                pcm_encoding: crate::transport::PcmEncoding::Signed,
                sample_rate: rate,
                bit_depth: bits,
                channels,
                is_dop: transport == DsdTransportMode::DoP,
                dsd_transport: transport,
                dsd_bit_rate: 0,
            };
            let shared = Arc::new(StreamShared::new(ring, stats, hub.clone(), format, subslot));
            let mut candidate = pcm_candidate();
            candidate.subslot_size = subslot;
            candidate.bit_resolution = bits;
            candidate.channels = channels;
            candidate.max_packet_bytes = 4096;
            let scheduler = IsoPacketScheduler::new(
                rate,
                usize::from(subslot) * usize::from(channels),
                candidate.service_interval_us,
            );
            Self {
                shared,
                hub,
                events,
                candidate,
                scheduler,
                played: PlayedMusicCounter::default(),
                in_flight: Vec::new(),
            }
        }

        fn pcm(subslot: u8, bits: u8) -> Self {
            Self::new(subslot, bits, 2, DsdTransportMode::None)
        }

        /// What the output loop does to fill one slot.
        fn prepare(&mut self) -> IsoTransferPayload {
            let channels = usize::from(self.candidate.channels);

            prepare_iso_transfer_payload(
                &mut self.scheduler,
                &self.shared.ring,
                &self.shared.stats,
                &self.candidate,
                usize::from(self.candidate.subslot_size),
                channels,
                usize::from(self.candidate.subslot_size) * channels,
                self.shared.dsd_transport,
                false,
                false,
            )
            .unwrap()
            .unwrap()
        }

        /// Prepares a transfer and puts it on the simulated bus.
        fn submit(&mut self) -> usize {
            let payload = self.prepare();
            let frames = payload.frame_count;
            self.in_flight.push(payload);
            self.publish_inflight();
            frames
        }

        fn publish_inflight(&self) {
            let epoch = self.shared.stats.flush_epoch.load(Ordering::Acquire);
            self.shared.stats.inflight_music_frames.store(
                inflight_music_frames(
                    epoch,
                    self.in_flight
                        .iter()
                        .map(|payload| (payload.epoch, payload.music_frames as u64)),
                ),
                Ordering::Relaxed,
            );
        }

        /// The oldest transfer completes; the DAC took all but `lost` frames.
        fn complete_oldest(&mut self, lost: u64) {
            let payload = self.in_flight.remove(0);
            self.account(&payload, lost);
            self.publish_inflight();
        }

        /// What the loop does for a transfer that really played.
        fn account(&mut self, payload: &IsoTransferPayload, lost: u64) {
            let stats = &self.shared.stats;
            stats
                .consumer_frames
                .fetch_add(payload.frame_count as u64 - lost, Ordering::Relaxed);
            stats.completed_transfers.fetch_add(1, Ordering::Relaxed);
            account_completed_transfer(
                stats,
                &mut self.played,
                payload.epoch,
                payload.frame_count as u64,
                payload.music_frames as u64,
                lost,
            );
        }

        /// What the output loop does when it sees the flush epoch move: cancels
        /// the transfers filled before the flush (`flush_cancel_targets`), and
        /// then takes each one back as libusb returns it. `status_of` is what
        /// libusb reports for the transfer at that index of the bus. Returns
        /// (cancelled, raced): the transfers dropped as `CancelledByFlush` and
        /// the ones that had already finished and were accounted as played.
        fn cancel_for_flush(&mut self, status_of: impl Fn(usize) -> i32) -> (usize, usize) {
            let epoch = self.shared.stats.flush_epoch.load(Ordering::Acquire);
            let targets = flush_cancel_targets(
                epoch,
                self.in_flight
                    .iter()
                    .map(|payload| (true, payload.epoch, payload.music_frames)),
            );
            let (mut cancelled, mut raced) = (0, 0);
            for (offset, &index) in targets.iter().enumerate() {
                let payload = self.in_flight.remove(index - offset);
                match classify_completion(status_of(index), true) {
                    Completion::CancelledByFlush => {
                        cancelled += 1;
                        self.shared
                            .stats
                            .flush_cancelled_transfers
                            .fetch_add(1, Ordering::Relaxed);
                    }
                    Completion::Played => {
                        raced += 1;
                        self.account(&payload, 0);
                    }
                    Completion::UnexpectedCancel => unreachable!("the flush asked for it"),
                }
            }
            self.publish_inflight();
            (cancelled, raced)
        }
    }

    fn lock_globals() -> std::sync::MutexGuard<'static, ()> {
        let guard = PAYLOAD_LATCH_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        USB_PCM_PAYLOAD_LATCH.lock().reset();
        USB_DSD_PAYLOAD_LATCH.lock().reset();
        guard
    }

    /// Deterministic bytes that are not constant, for the payload audit.
    fn noise(len: usize, seed: u32) -> Vec<u8> {
        let mut state = seed | 1;
        (0..len)
            .map(|_| {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (state >> 24) as u8
            })
            .collect()
    }

    #[test]
    fn pcm_wire_bytes_leave_exactly_as_they_were_written() {
        let _globals = lock_globals();
        // (subslot bytes, valid bits): 16 in 2, 24 in 3, 24 in 4 (left-justified,
        // low byte zero), 32 in 4.
        for (subslot, bits) in [(2u8, 16u8), (3, 24), (4, 24), (4, 32)] {
            let mut rig = Rig::pcm(subslot, bits);
            let frame_bytes = usize::from(subslot) * 2;
            let frames = 96 * 5; // five 125 us transfers at 48 kHz
            let mut input = noise(
                frames * frame_bytes,
                7 + u32::from(subslot) * u32::from(bits),
            );
            if (subslot, bits) == (4, 24) {
                for sample in input.chunks_exact_mut(4) {
                    sample[0] = 0;
                }
            }
            assert_eq!(rig.shared.write_bytes(&input).unwrap(), input.len());

            let mut wire = Vec::new();
            for _ in 0..5 {
                let payload = rig.prepare();
                assert!(!payload.underrun && !payload.held);
                wire.extend_from_slice(&payload.transfer_buffer);
            }
            assert_eq!(
                wire, input,
                "{subslot}-byte subslot, {bits} valid bits: the wire must carry the written bytes"
            );
        }
    }

    #[test]
    fn a_write_takes_whole_wire_frames_and_never_blocks() {
        let rig = Rig::pcm(3, 24); // 6-byte stereo frames
        assert_eq!(rig.shared.write_bytes(&[1, 2, 3, 4, 5]).unwrap(), 0);
        assert_eq!(rig.shared.write_bytes(&[0; 13]).unwrap(), 12);

        // Fill the ring: only whole frames fit, and a full ring takes nothing.
        let capacity_bytes = rig.shared.stats.buffer_capacity_samples * 3;
        let big = vec![1u8; capacity_bytes + 600];
        let taken = rig.shared.write_bytes(&big).unwrap();
        assert!(taken > 0 && taken % 6 == 0);
        assert!(taken <= capacity_bytes);
        assert_eq!(rig.shared.write_bytes(&big).unwrap(), 0);
        assert_eq!(rig.shared.writable_bytes(), 0);
    }

    #[test]
    fn write_i32_takes_whole_frames_of_ring_samples() {
        let rig = Rig::pcm(2, 16);
        assert_eq!(rig.shared.write_samples(&[1, 2, 3]).unwrap(), 2);
        assert_eq!(rig.shared.stats.buffered_samples.load(Ordering::Relaxed), 2);
        assert_eq!(rig.shared.stats.producer_frames.load(Ordering::Relaxed), 1);

        // Native DSD frames are subslot_bytes * channels ring samples.
        let dsd = Rig::new(4, 1, 2, DsdTransportMode::Native);
        assert_eq!(dsd.shared.write_samples(&[0x11; 7]).unwrap(), 0);
        assert_eq!(dsd.shared.write_samples(&[0x11; 9]).unwrap(), 8);
    }

    #[test]
    fn native_dsd_bytes_become_one_ring_sample_each() {
        let rig = Rig::new(4, 1, 2, DsdTransportMode::Native);
        assert_eq!(rig.shared.wire_frame_bytes(), 8);
        let bytes = [10u8, 20, 11, 21, 12, 22, 13, 23];
        assert_eq!(rig.shared.write_bytes(&bytes).unwrap(), 8);
        let mut out = [0i32; 8];
        rig.shared
            .ring
            .lock()
            .pop_into_or_pad(&mut out, 2, DsdTransportMode::Native);
        assert_eq!(out, [10, 20, 11, 21, 12, 22, 13, 23]);
        // 0xFF must not turn negative.
        assert_eq!(rig.shared.write_bytes(&[0xFF; 8]).unwrap(), 8);
        rig.shared
            .ring
            .lock()
            .pop_into_or_pad(&mut out, 2, DsdTransportMode::Native);
        assert_eq!(out, [255; 8]);
    }

    #[test]
    fn native_dsd_u64_admission_counts_bytes_and_rejects_partial_words() {
        let rig = Rig::new(8, 64, 2, DsdTransportMode::Native);
        assert_eq!(rig.shared.wire_frame_bytes(), 16);
        assert_eq!(rig.shared.write_bytes(&[0xff; 15]).unwrap(), 0);
        assert_eq!(rig.shared.write_samples(&[0x81; 15]).unwrap(), 0);
        assert_eq!(rig.shared.write_bytes(&[0xff; 31]).unwrap(), 16);
        assert_eq!(rig.shared.write_samples(&[0x81; 17]).unwrap(), 16);
        assert_eq!(
            rig.shared.stats.buffered_samples.load(Ordering::Relaxed),
            32
        );
        assert_eq!(rig.shared.stats.producer_frames.load(Ordering::Relaxed), 16);
        let mut out = [0; 32];
        rig.shared
            .ring
            .lock()
            .pop_into_or_pad(&mut out, 2, DsdTransportMode::Native);
        assert_eq!(&out[..16], &[255; 16]);
        assert_eq!(&out[16..], &[0x81; 16]);

        // Free capacity smaller than a wire frame must not admit half a word.
        let mut ring = PcmRing::new(24, 2);
        assert_eq!(ring.push_bytes(&[1; 32], 8, true), 16);
        assert_eq!(ring.push_bytes(&[2; 16], 8, true), 0);
        ring.clear();
        assert_eq!(ring.len_samples(), 0);
        assert_eq!(ring.push_bytes(&[3; 16], 8, true), 16);
    }

    #[test]
    fn native_dsd_u64_drain_padding_and_flush_keep_byte_frame_counters() {
        let mut rig = Rig::new(8, 64, 2, DsdTransportMode::Native);
        assert_eq!(rig.shared.write_bytes(&[0x81; 16]).unwrap(), 16);
        rig.shared.drain();
        let payload = rig.prepare();
        assert_eq!(payload.music_frames, 8); // byte frames, not 64-bit wire words
        assert_eq!(payload.frame_count, payload.transfer_buffer.len() / 2);
        assert_eq!(&payload.transfer_buffer[..16], &[0x81; 16]);
        assert!(payload.transfer_buffer[16..]
            .iter()
            .all(|byte| *byte == 0x69));
        assert_eq!(
            rig.shared
                .stats
                .inflight_music_frames
                .load(Ordering::Relaxed),
            8
        );
        rig.shared.flush();
        assert_eq!(
            rig.shared
                .stats
                .inflight_music_frames
                .load(Ordering::Relaxed),
            0
        );
        assert_eq!(rig.shared.stats.buffered_samples.load(Ordering::Relaxed), 0);
        assert_eq!(rig.shared.write_bytes(&[0x02; 16]).unwrap(), 16);
        rig.shared.drain();
        let fresh = rig.prepare();
        assert_eq!(fresh.epoch, payload.epoch + 1);
        assert_eq!(&fresh.transfer_buffer[..16], &[0x02; 16]);
        assert!(fresh.transfer_buffer[16..].iter().all(|byte| *byte == 0x69));
    }

    #[test]
    fn separated_implicit_gaps_rearm_with_silence_then_resume_source_in_order() {
        let mut rig = Rig::pcm(2, 16);
        let source: Vec<u8> = (0..96).collect();
        rig.shared.write_bytes(&source).unwrap();
        let before = rig.shared.ring.lock().len_samples();
        let mut queued = vec![(); 4];
        implicit::separated_gap_patterns_for_test(|pattern, held| {
            assert!(held);
            queued.pop().unwrap(); // one completed OUT slot
            let expected: usize = pattern.iter().sum();
            rig.scheduler.set_packet_pattern(pattern);
            let payload = output::prepare_implicit_refill_for_test(
                &mut rig.scheduler,
                &rig.shared.ring,
                &rig.shared.stats,
                &rig.candidate,
                held,
            );
            assert_eq!(payload.transfer_buffer.len(), expected);
            assert!(payload.held && !payload.underrun);
            assert_eq!(payload.music_frames, 0);
            assert!(payload.transfer_buffer.iter().all(|byte| *byte == 0));
            queued.push(()); // the production refill payload rearms that slot
            assert_eq!(queued.len(), 4);
            assert_eq!(rig.shared.ring.lock().len_samples(), before);
        });
        rig.scheduler.set_packet_pattern(vec![24, 24]);
        let resumed = rig.prepare();
        assert_eq!(resumed.music_frames, 12);
        assert_eq!(resumed.transfer_buffer, source[..48]);
        assert_eq!(rig.shared.ring.lock().len_samples(), before - 24);
    }

    #[test]
    fn dop_usb_payload_keeps_phase_across_odd_join_underflow_and_clear() {
        let mut rig = Rig::new(3, 24, 2, DsdTransportMode::DoP);
        let frame_a = [0x22, 0x11, 0xee, 0x44, 0x33, 0xee];
        let frame_b = [0x66, 0x55, 0xee, 0x88, 0x77, 0xee];
        rig.shared.write_bytes(&frame_a).unwrap();
        rig.shared.write_bytes(&frame_b).unwrap(); // odd-frame track join
        rig.scheduler.set_packet_pattern(vec![18]); // two music frames, then one underrun
        let first = rig.prepare();
        assert!(first.underrun);
        assert_eq!(first.music_frames, 2);
        assert_eq!(
            first.transfer_buffer,
            [
                0x22, 0x11, 0x05, 0x44, 0x33, 0x05, 0x66, 0x55, 0xfa, 0x88, 0x77, 0xfa, 0x69, 0x69,
                0x05, 0x69, 0x69, 0x05
            ]
        );
        rig.shared.ring.lock().clear();
        rig.scheduler.set_packet_pattern(vec![6]);
        let held = rig.prepare();
        assert!(held.held);
        assert_eq!(held.transfer_buffer, [0x69, 0x69, 0xfa, 0x69, 0x69, 0xfa]);
        rig.shared.write_bytes(&frame_a).unwrap();
        rig.shared.drain(); // permit the short post-clear tail
        rig.scheduler.set_packet_pattern(vec![6]);
        let resumed = rig.prepare();
        assert_eq!(resumed.music_frames, 1);
        assert_eq!(
            resumed.transfer_buffer,
            [0x22, 0x11, 0x05, 0x44, 0x33, 0x05]
        );
    }

    #[test]
    fn dop_words_keep_their_data_bits_and_the_library_owns_the_marker() {
        let mut rig = Rig::new(3, 24, 2, DsdTransportMode::DoP);
        // Two stereo frames of [dsd_low, dsd_high, marker]; the markers are junk.
        let bytes = [
            0x22u8, 0x11, 0xEE, 0x44, 0x33, 0xEE, 0x66, 0x55, 0xEE, 0x88, 0x77, 0xEE,
        ];
        assert_eq!(rig.shared.write_bytes(&bytes).unwrap(), 12);
        let mut out = [0i32; 4];
        rig.shared
            .ring
            .lock()
            .pop_into_or_pad(&mut out, 2, DsdTransportMode::DoP);
        assert_eq!(
            out.map(|s| s as u32),
            [0x05_11_22_00, 0x05_33_44_00, 0xFA_55_66_00, 0xFA_77_88_00]
        );
        let _ = &mut rig;
    }

    #[test]
    fn a_gain_change_moves_the_target_without_flushing_the_ring() {
        let _globals = lock_globals();
        let mut rig = Rig::pcm(2, 16);
        let _session = TestSession::install_streaming(Arc::clone(&rig.shared.stats));
        let stats = Arc::clone(&rig.shared.stats);
        let deep = stats.buffer_target_samples;
        let live = stats.processing_target_samples;

        // Fill to the deep target at unity gain: nothing more is wanted.
        let chunk = vec![5u8; rig.shared.writable_bytes()];
        rig.shared.write_bytes(&chunk).unwrap();
        assert_eq!(stats.buffered_samples.load(Ordering::Relaxed), deep);
        assert_eq!(rig.shared.writable_bytes(), 0);
        let epoch = stats.flush_epoch.load(Ordering::Relaxed);

        // Gain on: the shallow target applies. The ring is above it, so nothing
        // is wanted, and nothing is dropped: it simply drains.
        rig.shared.set_software_gain(0.5).unwrap();
        assert_eq!(rig.shared.writable_bytes(), 0);
        assert_eq!(stats.buffered_samples.load(Ordering::Relaxed), deep);
        assert_eq!(stats.flush_epoch.load(Ordering::Relaxed), epoch, "no flush");

        // The output drains the ring (prepare pops it) down to the shallow
        // target; only below it does the host get room again.
        while stats.buffered_samples.load(Ordering::Relaxed) > live {
            assert_eq!(rig.shared.writable_bytes(), 0);
            rig.prepare();
        }
        assert_eq!(rig.shared.writable_bytes(), 0);
        rig.prepare();
        let queued = stats.buffered_samples.load(Ordering::Relaxed);
        assert!(queued < live);
        assert_eq!(rig.shared.writable_bytes(), (live - queued) * 2 / 4 * 4);

        // Gain off again: the deep target applies and the room grows to it.
        rig.shared.set_software_gain(1.0).unwrap();
        assert_eq!(rig.shared.writable_bytes(), (deep - queued) * 2 / 4 * 4);
        assert_eq!(stats.flush_epoch.load(Ordering::Relaxed), epoch);
    }

    #[test]
    fn the_queued_frames_are_the_ring_fill_in_counter_units() {
        let _globals = lock_globals();
        let rig = Rig::pcm(2, 16);
        assert_eq!(rig.shared.stats.queued_frames(), 0);
        let taken = rig.shared.write_bytes(&vec![9u8; 4_000]).unwrap();
        assert_eq!(rig.shared.stats.queued_frames(), (taken / 4) as u64);
        // Native DSD counts DSD bytes per channel.
        let dsd = Rig::new(4, 1, 2, DsdTransportMode::Native);
        dsd.shared.write_bytes(&[0x69u8; 64]).unwrap();
        assert_eq!(
            dsd.shared.stats.queued_frames(),
            32,
            "one DSD byte per channel is one frame"
        );
    }

    #[test]
    fn host_processing_moves_the_target_without_flushing_the_ring() {
        let _globals = lock_globals();
        let rig = Rig::pcm(2, 16);
        let stats = Arc::clone(&rig.shared.stats);
        let deep = stats.buffer_target_samples;
        let live = stats.processing_target_samples;
        let chunk = vec![5u8; rig.shared.writable_bytes()];
        rig.shared.write_bytes(&chunk).unwrap();
        assert_eq!(stats.buffered_samples.load(Ordering::Relaxed), deep);
        assert_eq!(rig.shared.writable_bytes(), 0);
        let epoch = stats.flush_epoch.load(Ordering::Relaxed);

        // The host starts processing: the shallow target applies, the ring is
        // above it, so nothing is wanted and nothing is dropped.
        stats.host_processing.store(true, Ordering::Relaxed);
        assert_eq!(rig.shared.writable_bytes(), 0);
        assert_eq!(stats.buffered_samples.load(Ordering::Relaxed), deep);
        assert_eq!(stats.flush_epoch.load(Ordering::Relaxed), epoch, "no flush");
        assert!(live < deep);

        // The host stops processing: the deep target's room reappears at once.
        stats.host_processing.store(false, Ordering::Relaxed);
        stats.buffered_samples.store(live, Ordering::Relaxed);
        assert_eq!(rig.shared.writable_bytes(), (deep - live) * 2 / 4 * 4);
    }

    #[test]
    fn the_stream_verdicts_follow_the_session_and_the_payload_audit() {
        let _globals = lock_globals();
        // No session: nothing is true.
        assert!(!stream_verdicts().stable && !stream_verdicts().clock_verified);

        let rig = Rig::pcm(2, 16);
        let _session = TestSession::install_streaming(Arc::clone(&rig.shared.stats));
        {
            // The test session has a verified clock and no stability yet.
            let verdicts = stream_verdicts();
            assert!(verdicts.clock_verified);
            assert!(!verdicts.stable);
            assert!(!verdicts.payload_verified, "no audio has been audited");
        }
        set_usb_stream_stable(true);
        assert!(stream_verdicts().stable);
        set_clock_verification(true, true, false, None);
        assert!(!stream_verdicts().clock_verified);
        assert_eq!(
            current_bit_perfect_blocker(),
            Some(crate::stream::BitPerfectBlocker::ClockUnverified)
        );

        // Real audio through the PCM audit verifies the payload.
        let music: Vec<i32> = (1..=2_000).map(|i| i << 16).collect();
        let mut samples = vec![0i32; 2_000];
        let mut ring = PcmRing::new(8_000, 2);
        assert_eq!(ring.push_samples(&music), 2_000);
        let pop = ring.pop_music_into_or_pad(&mut samples, 2, DsdTransportMode::None);
        assert_eq!(pop.music_samples, 2_000);
        let mut wire = vec![0u8; samples.len() * 2];
        encode_usb_pcm_slots(
            &samples,
            &mut wire,
            2,
            16,
            DsdTransportMode::None,
            2,
            false,
            false,
        )
        .unwrap();
        observe_pcm_payload_audit(audit_pcm_payload(&wire, 2, 2));
        assert!(stream_verdicts().payload_verified);
        assert_eq!(stream_verdicts().payload_constant_for_ms, None);
    }

    #[test]
    fn a_dsd_bitstream_always_keeps_the_deep_target() {
        let dop = Rig::new(3, 24, 2, DsdTransportMode::DoP);
        let native = Rig::new(4, 1, 2, DsdTransportMode::Native);
        for rig in [&dop, &native] {
            let stats = &rig.shared.stats;
            // Even a gain value that could only come from a bug is not "live".
            stats.gain_bits.store(0.5f32.to_bits(), Ordering::Relaxed);
            assert_eq!(stats.active_target_samples(), stats.buffer_target_samples);
            stats.host_processing.store(true, Ordering::Relaxed);
            assert_eq!(stats.active_target_samples(), stats.buffer_target_samples);
        }
    }

    #[test]
    fn writable_bytes_fills_to_the_target_and_shrinks_with_software_gain() {
        let _globals = lock_globals();
        let rig = Rig::pcm(2, 16);
        let frame = 4;
        let target_bytes = rig.shared.stats.buffer_target_samples * 2;
        assert_eq!(rig.shared.writable_bytes(), target_bytes / frame * frame);

        // Half the target is queued: half is still writable.
        let queued = vec![3u8; target_bytes / 2];
        let taken = rig.shared.write_bytes(&queued).unwrap();
        assert_eq!(
            rig.shared.writable_bytes(),
            (target_bytes - taken) / frame * frame
        );

        // With software gain the recommended depth is the (shallower) processing
        // target, which is already exceeded by the queue above.
        let _session = TestSession::install_streaming(Arc::clone(&rig.shared.stats));
        rig.shared.set_software_gain(0.5).unwrap();
        let processing_bytes = rig.shared.stats.processing_target_samples * 2;
        assert_eq!(
            rig.shared.writable_bytes(),
            processing_bytes.saturating_sub(taken) / frame * frame
        );
        rig.shared.set_software_gain(1.0).unwrap();
        assert_eq!(
            rig.shared.writable_bytes(),
            (target_bytes - taken) / frame * frame
        );

        // Nothing is writable after drain().
        rig.shared.drain();
        assert_eq!(rig.shared.writable_bytes(), 0);
        assert!(matches!(
            rig.shared.write_bytes(&[0; 4]),
            Err(crate::Error::InvalidState(_))
        ));
        rig.shared.flush();
        assert!(rig.shared.write_bytes(&[0; 4]).is_ok());
    }

    #[test]
    fn pause_sends_silence_keeps_the_ring_and_resume_continues_exactly() {
        let _globals = lock_globals();
        let mut rig = Rig::pcm(2, 16);
        let ramp: Vec<u8> = (0..96 * 4 * 3).map(|i| (i % 251) as u8 | 1).collect();
        rig.shared.write_bytes(&ramp).unwrap();
        let queued = rig.shared.stats.buffered_samples.load(Ordering::Relaxed);

        rig.shared.set_paused(true);
        let held = rig.prepare();
        assert!(held.held && !held.underrun);
        assert!(held.transfer_buffer.iter().all(|byte| *byte == 0));
        assert_eq!(held.music_frames, 0);
        assert_eq!(
            rig.shared.stats.buffered_samples.load(Ordering::Relaxed),
            queued,
            "pause must not consume the ring"
        );

        rig.shared.set_paused(false);
        let first = rig.prepare();
        assert_eq!(
            &first.transfer_buffer[..],
            &ramp[..96 * 4],
            "resume starts at the pause point"
        );
        let second = rig.prepare();
        assert_eq!(&second.transfer_buffer[..], &ramp[96 * 4..96 * 4 * 2]);
    }

    #[test]
    fn played_frames_count_music_only_and_a_flush_resets_them_at_once() {
        let _globals = lock_globals();
        let mut rig = Rig::pcm(2, 16);
        let music = noise(96 * 4 * 6, 11);
        rig.shared.write_bytes(&music).unwrap();

        assert_eq!(rig.shared.stats.played_frames(), 0);
        rig.submit();
        rig.submit();
        assert_eq!(
            rig.shared.stats.played_frames(),
            0,
            "submitted is not played"
        );
        assert_eq!(
            rig.shared.stats.output_latency_frames(),
            (96 * 4 + 96 * 2) as u64,
            "latency is the ring (4 transfers left) plus two on the bus"
        );
        rig.complete_oldest(0);
        assert_eq!(rig.shared.stats.played_frames(), 96);
        rig.complete_oldest(0);
        assert_eq!(rig.shared.stats.played_frames(), 192);

        // Held silence is not music.
        rig.shared.set_paused(true);
        rig.submit();
        rig.complete_oldest(0);
        assert_eq!(rig.shared.stats.played_frames(), 192);
        rig.shared.set_paused(false);

        // A transfer the DAC only partly took: loss is charged to the padding
        // first, then to the music. Here the transfer is all music.
        rig.submit();
        rig.complete_oldest(10);
        assert_eq!(rig.shared.stats.played_frames(), 192 + 86);
        // consumer_frames counts every frame the DAC took, held silence included.
        assert_eq!(
            rig.shared.stats.consumer_frames.load(Ordering::Relaxed),
            96 * 3 + 86
        );

        // flush(): the count is 0 immediately, and a transfer filled before the
        // flush that completes afterwards does not come back into the count.
        rig.submit();
        rig.shared.flush();
        assert_eq!(rig.shared.stats.played_frames(), 0);
        assert_eq!(
            rig.shared
                .stats
                .inflight_music_frames
                .load(Ordering::Relaxed),
            0
        );
        rig.complete_oldest(0);
        assert_eq!(
            rig.shared.stats.played_frames(),
            0,
            "old-epoch audio is not played audio"
        );

        // Audio after the flush is counted again, from zero. The refill hold
        // waits for the start threshold first.
        let refill = noise(rig.shared.stats.start_threshold_samples * 2, 13);
        let before = rig.shared.stats.buffered_samples.load(Ordering::Relaxed);
        assert_eq!(before, 0);
        let held = rig.prepare();
        assert!(
            held.held,
            "after a flush the stream holds silence until the threshold"
        );
        rig.shared.write_bytes(&refill).unwrap();
        rig.submit();
        rig.complete_oldest(0);
        assert_eq!(rig.shared.stats.played_frames(), 96);
    }

    use libusb1_sys::constants::{LIBUSB_TRANSFER_CANCELLED, LIBUSB_TRANSFER_COMPLETED};

    fn loss_and_underruns(stats: &RuntimeStats) -> (u64, u64, u64, bool) {
        (
            stats.lost_frames.load(Ordering::Relaxed),
            stats.underrun_count.load(Ordering::Relaxed),
            stats.data_urb_timeouts.load(Ordering::Relaxed),
            stats.transport_loss_latched(),
        )
    }

    #[test]
    fn a_flush_cancels_the_music_on_the_bus_and_none_of_it_is_counted() {
        let _globals = lock_globals();
        let mut rig = Rig::pcm(2, 16);
        let _session = TestSession::install_streaming(Arc::clone(&rig.shared.stats));
        USB_PCM_PAYLOAD_LATCH.lock().observe(true, Instant::now());
        assert!(rig.shared.note_bit_perfect());
        rig.shared.write_bytes(&noise(96 * 4 * 12, 21)).unwrap();

        // Eight transfers of music on the bus; two have played.
        for _ in 0..8 {
            rig.submit();
        }
        rig.complete_oldest(0);
        rig.complete_oldest(0);
        let stats = Arc::clone(&rig.shared.stats);
        assert_eq!(stats.played_frames(), 192);
        let consumed = stats.consumer_frames.load(Ordering::Relaxed);
        let completed = stats.completed_transfers.load(Ordering::Relaxed);
        assert_eq!(rig.in_flight.len(), 6);

        // The seek: the ring is dropped at once, then the output thread cancels
        // what is on the bus and libusb hands every transfer back as cancelled.
        rig.shared.flush();
        assert_eq!(stats.played_frames(), 0);
        let (cancelled, raced) = rig.cancel_for_flush(|_| LIBUSB_TRANSFER_CANCELLED);
        assert_eq!((cancelled, raced), (6, 0));
        assert!(
            rig.in_flight.is_empty(),
            "nothing of the old position stays on the bus"
        );

        // Nothing was lost, nothing underran, nothing counted as taken or played.
        assert_eq!(loss_and_underruns(&stats), (0, 0, 0, false));
        assert_eq!(stats.consumer_frames.load(Ordering::Relaxed), consumed);
        assert_eq!(stats.completed_transfers.load(Ordering::Relaxed), completed);
        assert_eq!(stats.played_frames(), 0);
        assert_eq!(stats.inflight_music_frames.load(Ordering::Relaxed), 0);
        assert_eq!(stats.flush_cancelled_transfers.load(Ordering::Relaxed), 6);
        assert_eq!(
            stats.output_latency_frames(),
            0,
            "the ring is empty and so is the bus"
        );

        // The slots are refilled with wire silence while the ring refills: held,
        // not an underrun, and the audit and the verdict are untouched.
        for _ in 0..8 {
            let payload = rig.prepare();
            assert!(
                payload.held && !payload.underrun,
                "held silence after a flush"
            );
            assert!(payload.transfer_buffer.iter().all(|byte| *byte == 0));
            assert_eq!(payload.music_frames, 0);
            rig.in_flight.push(payload);
        }
        for _ in 0..8 {
            rig.complete_oldest(0);
        }
        assert_eq!(loss_and_underruns(&stats), (0, 0, 0, false));
        assert!(
            rig.shared.note_bit_perfect(),
            "cancelled transfers do not clear bit-perfect"
        );

        // The refill hold ends at the start threshold, and from then on the
        // new position counts from zero.
        rig.shared
            .write_bytes(&noise(stats.start_threshold_samples * 2, 22))
            .unwrap();
        rig.submit();
        rig.complete_oldest(0);
        assert_eq!(stats.played_frames(), 96);
        assert_eq!(loss_and_underruns(&stats), (0, 0, 0, false));
        assert!(rig.shared.note_bit_perfect());
        rig.hub.shutdown();
    }

    #[test]
    fn a_transfer_that_finished_before_the_cancel_arrived_is_accounted_as_old_audio() {
        let _globals = lock_globals();
        let mut rig = Rig::pcm(2, 16);
        rig.shared.write_bytes(&noise(96 * 4 * 12, 23)).unwrap();
        for _ in 0..8 {
            rig.submit();
        }
        let stats = Arc::clone(&rig.shared.stats);
        let consumed = stats.consumer_frames.load(Ordering::Relaxed);
        rig.shared.flush();

        // The cancel reaches the controller too late for the first two: they
        // complete (libusb reports COMPLETED for a flagged transfer), the other
        // six come back cancelled.
        let (cancelled, raced) = rig.cancel_for_flush(|index| {
            if index < 2 {
                LIBUSB_TRANSFER_COMPLETED
            } else {
                LIBUSB_TRANSFER_CANCELLED
            }
        });
        assert_eq!((cancelled, raced), (6, 2));
        // The two that played took the DAC's time: counted as taken (they were),
        // not as lost, and not as played in the new position.
        assert_eq!(
            stats.consumer_frames.load(Ordering::Relaxed),
            consumed + 192
        );
        assert_eq!(
            stats.played_frames(),
            0,
            "audio of the old position is not played audio"
        );
        assert_eq!(loss_and_underruns(&stats), (0, 0, 0, false));
        assert!(rig.in_flight.is_empty());
    }

    #[test]
    fn a_flush_while_paused_leaves_the_bus_alone() {
        let _globals = lock_globals();
        let mut rig = Rig::pcm(2, 16);
        rig.shared.write_bytes(&noise(96 * 4 * 12, 24)).unwrap();
        rig.shared.set_paused(true);
        for _ in 0..8 {
            let payload = rig.prepare();
            assert!(payload.held, "paused: wire silence");
            rig.in_flight.push(payload);
        }
        let queued_before = rig.shared.stats.buffered_samples.load(Ordering::Relaxed);
        assert!(queued_before > 0, "the ring still holds the paused audio");

        // pause() never cancels, and a flush while paused finds no music on the
        // bus to cut: the DAC stays locked on the silence it is already playing.
        rig.shared.flush();
        let (cancelled, raced) = rig.cancel_for_flush(|_| LIBUSB_TRANSFER_CANCELLED);
        assert_eq!((cancelled, raced), (0, 0));
        assert_eq!(rig.in_flight.len(), 8);
        assert_eq!(
            rig.shared
                .stats
                .flush_cancelled_transfers
                .load(Ordering::Relaxed),
            0
        );

        // The flush emptied the ring and the stream stays paused; the next
        // transfers are still silence, and the accounting is untouched.
        assert_eq!(rig.shared.stats.buffered_samples.load(Ordering::Relaxed), 0);
        assert_eq!(
            rig.shared.current_state(),
            crate::events::StreamState::Paused
        );
        for _ in 0..8 {
            rig.complete_oldest(0);
        }
        assert_eq!(rig.shared.stats.played_frames(), 0);
        assert_eq!(loss_and_underruns(&rig.shared.stats), (0, 0, 0, false));
    }

    #[test]
    fn a_flush_with_music_queued_before_a_pause_cuts_only_what_was_music() {
        let _globals = lock_globals();
        let mut rig = Rig::pcm(2, 16);
        rig.shared.write_bytes(&noise(96 * 4 * 12, 25)).unwrap();
        // Two transfers of music, then the pause puts silence behind them.
        rig.submit();
        rig.submit();
        rig.shared.set_paused(true);
        for _ in 0..6 {
            rig.submit();
        }
        rig.shared.flush();
        let (cancelled, raced) = rig.cancel_for_flush(|_| LIBUSB_TRANSFER_CANCELLED);
        // Music is on the bus, so the old queue goes with it, silence included
        // (it would otherwise play after a hole).
        assert_eq!((cancelled, raced), (8, 0));
        assert!(rig.in_flight.is_empty());
        assert_eq!(loss_and_underruns(&rig.shared.stats), (0, 0, 0, false));
    }

    #[test]
    fn a_flush_during_priming_has_nothing_to_cancel_and_the_stream_still_starts() {
        let _globals = lock_globals();
        let mut rig = Rig::pcm(2, 16);
        let stats = Arc::clone(&rig.shared.stats);
        // Priming: audio is arriving, nothing has been submitted, and a flush
        // drops it.
        rig.shared.write_bytes(&noise(96 * 4 * 3, 26)).unwrap();
        rig.shared.flush();
        let (cancelled, raced) = rig.cancel_for_flush(|_| LIBUSB_TRANSFER_CANCELLED);
        assert_eq!((cancelled, raced), (0, 0));
        assert_eq!(stats.flush_epoch.load(Ordering::Relaxed), 1);
        assert_eq!(stats.buffered_samples.load(Ordering::Relaxed), 0);

        // The priming wait goes on until the threshold, then the first
        // transfers carry the new audio: the epoch is the new one and nothing
        // was cut.
        let fresh = noise(stats.start_threshold_samples * 2 + 96 * 4 * 4, 27);
        rig.shared.write_bytes(&fresh).unwrap();
        let first = rig.prepare();
        assert!(!first.held, "the threshold is met, the music flows");
        assert_eq!(first.epoch, 1);
        assert_eq!(first.music_frames, 96);
        rig.in_flight.push(first);
        rig.complete_oldest(0);
        assert_eq!(stats.played_frames(), 96);
        assert_eq!(loss_and_underruns(&stats), (0, 0, 0, false));
    }

    #[test]
    fn transfers_filled_after_the_flush_are_never_cancelled() {
        let _globals = lock_globals();
        let mut rig = Rig::pcm(2, 16);
        let stats = Arc::clone(&rig.shared.stats);
        rig.shared.write_bytes(&noise(96 * 4 * 4, 28)).unwrap();
        rig.submit();
        rig.submit();
        rig.shared.flush();

        // The new audio is written and two transfers of it are queued before the
        // output thread gets to look at the flush.
        rig.shared
            .write_bytes(&noise(stats.start_threshold_samples * 2 + 96 * 4 * 4, 29))
            .unwrap();
        rig.submit();
        rig.submit();
        assert_eq!(
            rig.in_flight.iter().map(|p| p.epoch).collect::<Vec<_>>(),
            [0, 0, 1, 1]
        );

        let (cancelled, _) = rig.cancel_for_flush(|_| LIBUSB_TRANSFER_CANCELLED);
        assert_eq!(cancelled, 2, "only the old position's transfers");
        assert_eq!(rig.in_flight.len(), 2);
        rig.complete_oldest(0);
        rig.complete_oldest(0);
        assert_eq!(stats.played_frames(), 192, "the new audio plays, from zero");
    }

    #[test]
    fn a_second_flush_cancels_again_and_the_counters_add_up() {
        let _globals = lock_globals();
        let mut rig = Rig::pcm(2, 16);
        let stats = Arc::clone(&rig.shared.stats);
        let refill = stats.start_threshold_samples * 2 + 96 * 4 * 8;
        for seed in 30..32 {
            rig.shared.write_bytes(&noise(refill, seed)).unwrap();
            for _ in 0..4 {
                rig.submit();
            }
            rig.shared.flush();
            let (cancelled, raced) = rig.cancel_for_flush(|_| LIBUSB_TRANSFER_CANCELLED);
            assert_eq!((cancelled, raced), (4, 0));
        }
        assert_eq!(stats.flush_cancelled_transfers.load(Ordering::Relaxed), 8);
        assert_eq!(loss_and_underruns(&stats), (0, 0, 0, false));
    }

    #[test]
    fn a_slot_remembers_the_cancellation_until_the_transfer_comes_back() {
        let mut slot = IsoTransferSlot::new(0, 16, 1024).unwrap();
        // Not on the bus: nothing to cancel, nothing flagged.
        slot.cancel_for_flush();
        assert!(!slot.cancelled_for_flush);

        slot.in_flight = true;
        slot.cancelled_for_flush = true;
        assert!(
            !slot.completion_ready(),
            "libusb has not handed it back yet"
        );
        unsafe { &(*slot.user_data).completion }.reset();
        unsafe { &(*slot.user_data).completion }
            .status
            .lock()
            .unwrap()
            .replace(LIBUSB_TRANSFER_CANCELLED);
        unsafe { &(*slot.user_data).completion }.publish_for_test();
        assert!(slot.completion_ready());
        assert_eq!(
            slot.take_completion().map(|(status, _, _)| status),
            Some(LIBUSB_TRANSFER_CANCELLED)
        );
        assert!(!slot.completion_ready(), "taken");

        // The slot is reused: the flag does not leak into the next transfer.
        slot.mark_completed();
        assert!(!slot.cancelled_for_flush);
        assert!(!slot.in_flight);
    }

    #[test]
    fn a_short_tail_pads_and_only_its_music_counts() {
        let _globals = lock_globals();
        let mut rig = Rig::pcm(2, 16);
        let tail = noise(10 * 4, 5); // 10 frames
        rig.shared.write_bytes(&tail).unwrap();
        let payload = rig.prepare();
        assert!(payload.underrun, "without drain(), padding is an underrun");
        assert_eq!(payload.music_frames, 10);
        rig.in_flight.push(payload);
        rig.complete_oldest(0);
        assert_eq!(rig.shared.stats.played_frames(), 10);
    }

    #[test]
    fn drain_plays_a_short_tail_without_an_underrun_and_then_reports_drained() {
        let _globals = lock_globals();
        let mut rig = Rig::pcm(2, 16);
        let _session = TestSession::install_streaming(Arc::clone(&rig.shared.stats));
        let tail = noise(10 * 4, 9);
        rig.shared.write_bytes(&tail).unwrap();
        rig.shared.stats.started.store(true, Ordering::Release);

        assert!(!rig.shared.is_drained());
        rig.shared.drain();
        assert_eq!(rig.shared.current_state(), StreamState::Draining);

        let payload = rig.prepare();
        assert!(
            !payload.underrun,
            "the padded tail after drain() is not an underrun"
        );
        assert!(!payload.held);
        assert_eq!(payload.music_frames, 10);
        assert_eq!(&payload.transfer_buffer[..tail.len()], &tail[..]);
        rig.in_flight.push(payload);
        rig.publish_inflight();
        assert!(!rig.shared.is_drained(), "the tail is still on the bus");
        assert_eq!(rig.shared.current_state(), StreamState::Draining);

        rig.complete_oldest(0);
        assert!(rig.shared.is_drained());
        assert_eq!(rig.shared.current_state(), StreamState::Drained);

        // Past the end only held silence goes out; the audit latch is untouched.
        let after = rig.prepare();
        assert!(after.held && !after.underrun);
    }

    #[test]
    fn software_gain_scales_pcm_and_ends_bit_perfect_until_it_is_back_to_one() {
        let _globals = lock_globals();
        let mut rig = Rig::pcm(2, 16);
        let _session = TestSession::install_streaming(Arc::clone(&rig.shared.stats));
        USB_PCM_PAYLOAD_LATCH.lock().observe(true, Instant::now());
        assert!(
            rig.shared.note_bit_perfect(),
            "unity gain on a verified stream is bit-perfect"
        );

        // 16-bit samples 0x4000 and -0x4000, repeated.
        let mut input = Vec::new();
        for _ in 0..96 * 2 {
            input.extend_from_slice(&0x4000i16.to_le_bytes());
            input.extend_from_slice(&(-0x4000i16).to_le_bytes());
        }
        rig.shared.write_bytes(&input).unwrap();
        rig.shared.set_software_gain(0.5).unwrap();
        assert!(
            !rig.shared.note_bit_perfect(),
            "any gain other than 1.0 ends bit-perfect"
        );
        assert_eq!(rig.shared.stats.software_gain(), 0.5);

        let payload = rig.prepare();
        let first = i16::from_le_bytes([payload.transfer_buffer[0], payload.transfer_buffer[1]]);
        let second = i16::from_le_bytes([payload.transfer_buffer[2], payload.transfer_buffer[3]]);
        assert_eq!((first, second), (0x2000, -0x2000));

        rig.shared.set_software_gain(1.0).unwrap();
        USB_PCM_PAYLOAD_LATCH.lock().observe(true, Instant::now());
        assert!(rig.shared.note_bit_perfect());
        let unity = rig.prepare();
        let first = i16::from_le_bytes([unity.transfer_buffer[0], unity.transfer_buffer[1]]);
        assert_eq!(first, 0x4000, "back at 1.0 the samples are untouched");

        let events = rig.events.wait_for(3);
        assert_eq!(
            events
                .iter()
                .filter_map(|event| match event {
                    DacEvent::BitPerfectChanged(on) => Some(*on),
                    _ => None,
                })
                .collect::<Vec<_>>(),
            vec![true, false, true]
        );
        rig.hub.shutdown();
    }

    #[test]
    fn software_gain_saturates_and_never_dithers() {
        let mut samples = [i32::MAX, i32::MIN, 1 << 16, -(1 << 16), 3];
        apply_software_gain(&mut samples, 2.0);
        assert_eq!(samples, [i32::MAX, i32::MIN, 2 << 16, -(2 << 16), 6]);
        let mut untouched = [123, -456, i32::MAX];
        apply_software_gain(&mut untouched, 1.0);
        assert_eq!(untouched, [123, -456, i32::MAX]);
        let mut halved = [3, -3, 4];
        apply_software_gain(&mut halved, 0.5);
        assert_eq!(halved, [2, -2, 2], "round to nearest, ties away from zero");
    }

    #[test]
    fn software_gain_is_refused_for_dsd_and_for_nonsense_values() {
        let _globals = lock_globals();
        let dop = Rig::new(3, 24, 2, DsdTransportMode::DoP);
        assert!(matches!(
            dop.shared.set_software_gain(0.5),
            Err(crate::Error::InvalidState(_))
        ));
        assert!(
            dop.shared.set_software_gain(1.0).is_ok(),
            "unity is always fine"
        );
        let native = Rig::new(4, 1, 2, DsdTransportMode::Native);
        assert!(native.shared.set_software_gain(0.9).is_err());

        let pcm = Rig::pcm(2, 16);
        for bad in [f32::NAN, f32::INFINITY, -0.5, 17.0] {
            assert!(
                matches!(
                    pcm.shared.set_software_gain(bad),
                    Err(crate::Error::InvalidArgument(_))
                ),
                "{bad}"
            );
        }
    }

    #[test]
    fn state_changes_are_published_once_each() {
        let _globals = lock_globals();
        let rig = Rig::pcm(2, 16);
        let stats = &rig.shared.stats;
        rig.shared.refresh_state();
        rig.shared.refresh_state();
        assert_eq!(rig.shared.current_state(), StreamState::Buffering);

        stats.started.store(true, Ordering::Release);
        rig.shared.refresh_state();
        assert_eq!(rig.shared.current_state(), StreamState::Playing);

        rig.shared.set_paused(true);
        rig.shared.set_paused(true);
        rig.shared.set_paused(false);
        rig.shared.mark_closed();
        rig.shared.fail(crate::Error::DeviceLost);

        // Error and device notifications may arrive before the final state.
        // Observe terminal delivery rather than an intermediate callback count.
        for _ in 0..400 {
            let terminal = rig
                .events
                .0
                .lock()
                .iter()
                .any(|event| matches!(event, DacEvent::StateChanged(StreamState::Failed)));
            if terminal {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let events = rig.events.0.lock().clone();
        let states: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                DacEvent::StateChanged(state) => Some(*state),
                _ => None,
            })
            .collect();
        assert_eq!(
            states,
            vec![
                StreamState::Buffering,
                StreamState::Playing,
                StreamState::Paused,
                StreamState::Playing,
                StreamState::Closed,
                StreamState::Failed,
            ]
        );
        assert!(events.contains(&DacEvent::Error(crate::Error::DeviceLost)));
        rig.hub.shutdown();
    }

    #[test]
    fn worker_records_underrun_and_recovery_edges_when_trace_enabled() {
        let stats =
            Arc::new(RuntimeStats::new(48_000, 2, 200, 100, 10, 50).with_feedback_trace(true));
        let ring = Arc::new(Mutex::new(PcmRing::new(stats.buffer_capacity_samples, 2)));
        let hub = EventHub::start();
        let format = PlaybackFormat {
            pcm_encoding: crate::transport::PcmEncoding::Signed,
            sample_rate: 48_000,
            bit_depth: 16,
            channels: 2,
            is_dop: false,
            dsd_transport: DsdTransportMode::None,
            dsd_bit_rate: 0,
        };
        let shared = StreamShared::new(ring, stats.clone(), hub.clone(), format, 2);
        stats.buffered_samples.store(12, Ordering::Relaxed);
        stats.underrun_count.store(3, Ordering::Relaxed);
        stats.producer_frames.store(200, Ordering::Relaxed);
        stats.played_music_frames.store(100, Ordering::Relaxed);
        let mut was_underrun = false;
        note_underrun_edge(&shared, &mut was_underrun, true);
        note_underrun_edge(&shared, &mut was_underrun, true);
        stats.buffered_samples.store(40, Ordering::Relaxed);
        note_underrun_edge(&shared, &mut was_underrun, false);
        let (edges, dropped) = stats.feedback_trace.as_ref().unwrap().underrun_snapshot();
        assert_eq!(dropped, 0);
        assert_eq!(edges.len(), 2);
        assert_eq!(edges[0].kind, crate::UnderrunEdgeKind::Started);
        assert_eq!(edges[0].underrun_transfers, 3);
        assert_eq!(edges[0].buffered_samples, 12);
        assert_eq!(edges[0].producer_frames, 200);
        assert_eq!(edges[0].played_frames, 100);
        assert_eq!(edges[1].kind, crate::UnderrunEdgeKind::Recovered);
        assert_eq!(edges[1].buffered_samples, 40);
        assert!(edges[1].elapsed_us >= edges[0].elapsed_us);
        hub.shutdown();
    }

    #[test]
    fn a_run_of_underruns_is_one_event() {
        let _globals = lock_globals();
        let rig = Rig::pcm(2, 16);
        let mut was_underrun = false;
        for underrun in [true, true, true, false, true, true] {
            note_underrun_edge(&rig.shared, &mut was_underrun, underrun);
        }
        let events = rig.events.wait_for(2);
        std::thread::sleep(Duration::from_millis(30));
        let underruns = rig
            .events
            .0
            .lock()
            .iter()
            .filter(|event| **event == DacEvent::Underrun)
            .count();
        assert_eq!(underruns, 2, "{events:?}");
        rig.hub.shutdown();
    }
}

/// The DAC's volume control, level and mute are the registration's, not the
/// stream's: they stay usable while the idle lock holds a DAC whose stream has
/// closed, and they go with the registration.
#[cfg(test)]
mod hardware_volume_without_a_stream_tests {
    use super::fake_dac::{control, device, state, Registered, ORIGINAL_RAW};
    use super::*;

    #[test]
    fn a_stopped_stream_keeps_the_control_while_the_idle_lock_holds_the_dac() {
        let mut stopped = state(true, Some(control()));
        let (generation, level) = (
            stopped.hardware_volume_generation,
            stopped.hardware_volume_state,
        );

        stopped.set_stream_active(false, true);

        assert!(!stopped.stream_active);
        assert!(stopped.hardware_volume_control.is_some());
        assert_eq!(stopped.hardware_volume_state, level);
        assert_eq!(stopped.hardware_volume_generation, generation);
    }

    #[test]
    fn a_stopped_stream_without_the_idle_lock_drops_the_control() {
        let mut stopped = state(true, Some(control()));
        let generation = stopped.hardware_volume_generation;

        stopped.set_stream_active(false, false);

        assert!(!stopped.stream_active);
        assert!(stopped.hardware_volume_control.is_none());
        assert_eq!(stopped.hardware_volume_state, None);
        assert_ne!(stopped.hardware_volume_generation, generation);
    }

    #[test]
    fn a_starting_stream_changes_nothing() {
        let mut starting = state(false, Some(control()));
        let generation = starting.hardware_volume_generation;

        starting.set_stream_active(true, false);

        assert!(starting.stream_active);
        assert!(starting.hardware_volume_control.is_some());
        assert_eq!(starting.hardware_volume_generation, generation);
    }

    #[test]
    fn level_mute_and_readback_work_with_the_stream_stopped() {
        let dac = Registered::new(true, true);
        dac.stop_stream_holding_the_dac();
        let generation = dac.generation();
        assert!(has_hardware_volume());

        let written = write_volume_fraction(0.5).unwrap();
        let wrote = quantize_volume(0.5, &control().ranges);
        assert_eq!(dac.raw(), vec![wrote, wrote]);
        assert_eq!(written.db, f64::from(wrote) / 256.0);
        assert_eq!(cached_volume_state(), Some(written));

        let muted = write_mute(true).unwrap();
        assert!(dac.dac.lock().unwrap().muted);
        assert_eq!(muted.muted, Some(true));
        assert_eq!(cached_volume_state().unwrap().muted, Some(true));
        assert_eq!(cached_volume_state().unwrap().db, written.db);

        // A knob turned on the DAC is seen by the readback.
        dac.dac.lock().unwrap().volume = [ORIGINAL_RAW; 3];
        let seen = read_volume_state().unwrap();
        assert_eq!(seen.db, f64::from(ORIGINAL_RAW) / 256.0);
        assert_eq!(cached_volume_state(), Some(seen));

        // None of it was a change of route.
        assert_eq!(dac.generation(), generation);
        assert!(!SESSION_STATE.lock().as_ref().unwrap().stream_active);
    }

    /// Final review, item 2 (hearing safety): the unmute SET reached the unit
    /// and its read-back failed, so the DAC may be playing. The cached state
    /// that said muted is forgotten, not left claiming muted.
    #[test]
    fn an_unmute_whose_read_back_fails_forgets_the_muted_state() {
        let dac = Registered::new(true, true);
        write_mute(true).unwrap();
        assert_eq!(cached_volume_state().unwrap().muted, Some(true));
        {
            let mut fake = dac.dac.lock().unwrap();
            fake.wrote = false;
            fake.reads_fail_after_a_write = true;
        }
        assert!(write_mute(false).is_err());
        assert!(!dac.dac.lock().unwrap().muted, "the unmute took effect");
        assert_eq!(cached_volume_state(), None);
    }

    /// Follow-up F1 (hearing safety): an unmute SET that fails (a STALL, or a
    /// timeout after the DAC acted on it) may have reached the unit, so the
    /// cached state that said muted is not kept.
    #[test]
    fn an_unmute_whose_set_fails_is_never_reported_muted() {
        for timed_out in [false, true] {
            let dac = Registered::new(true, true);
            write_mute(true).unwrap();
            assert_eq!(cached_volume_state().unwrap().muted, Some(true));
            {
                let mut fake = dac.dac.lock().unwrap();
                if timed_out {
                    fake.writes_apply_then_fail = true;
                } else {
                    fake.fail_writes = true;
                }
            }
            assert!(write_mute(false).is_err(), "timed out: {timed_out}");
            assert_eq!(
                dac.dac.lock().unwrap().muted,
                !timed_out,
                "a timed-out unmute took effect, a STALL did not"
            );
            assert_ne!(
                cached_volume_state().and_then(|state| state.muted),
                Some(true),
                "timed out: {timed_out}: an unmute that may have happened is not reported muted"
            );
        }
    }

    /// Follow-up F1 (hearing safety): a mute SET that fails is not reported
    /// as a mute, whether the DAC took it (a timeout) or not (a STALL).
    #[test]
    fn a_mute_whose_set_fails_is_never_reported_muted() {
        for timed_out in [false, true] {
            let dac = Registered::new(true, true);
            assert_eq!(cached_volume_state().unwrap().muted, Some(false));
            {
                let mut fake = dac.dac.lock().unwrap();
                if timed_out {
                    fake.writes_apply_then_fail = true;
                } else {
                    fake.fail_writes = true;
                }
            }
            assert!(write_mute(true).is_err(), "timed out: {timed_out}");
            assert_ne!(
                cached_volume_state().and_then(|state| state.muted),
                Some(true),
                "timed out: {timed_out}: a mute nothing verified is not reported"
            );
        }
    }

    #[test]
    fn db_and_step_writes_work_with_the_stream_stopped_and_are_verified() {
        let dac = Registered::new(true, true);
        dac.stop_stream_holding_the_dac();

        let state = write_volume_db(-30.4).unwrap();
        assert_eq!(state.db, -30.0, "snapped to the DAC's 1 dB steps");
        assert_eq!(dac.raw(), vec![-30 * 256, -30 * 256]);
        let up = step_volume(1, 16).unwrap();
        assert!(up.db > -30.0);
        let down = step_volume(-1, 16).unwrap();
        assert!(down.db < up.db);
        // Reading is a step of zero.
        assert_eq!(step_volume(0, 16).unwrap(), down);
    }

    #[test]
    fn a_dac_that_cannot_be_reached_fails_the_write_without_losing_the_control() {
        let dac = Registered::new(true, true);
        dac.stop_stream_holding_the_dac();
        dac.dac.lock().unwrap().unreachable = true;

        assert!(write_volume_fraction(0.5).is_err());
        assert!(read_volume_state().is_err());

        // The error is the DAC's; the control is still the registration's.
        assert!(has_hardware_volume());
        dac.dac.lock().unwrap().unreachable = false;
        write_volume_fraction(0.5).unwrap();
    }

    #[test]
    fn a_write_in_flight_is_not_failed_by_the_stream_stopping() {
        let dac = Registered::new(true, true);
        let (arrived_tx, arrived) = crossbeam_channel::bounded(1);
        let (release, release_rx) = crossbeam_channel::bounded(1);
        dac.dac.lock().unwrap().hold_next_volume_write = Some((arrived_tx, release_rx));

        let write = thread::spawn(|| write_volume_fraction(0.25));
        arrived
            .recv_timeout(Duration::from_secs(5))
            .expect("the write reached the DAC");
        let generation = dac.generation();
        dac.stop_stream_holding_the_dac();
        assert_eq!(
            dac.generation(),
            generation,
            "a stopped stream is not a new route"
        );
        release.send(()).unwrap();

        let state = write.join().unwrap().unwrap();
        let wrote = quantize_volume(0.25, &control().ranges);
        assert_eq!(dac.raw(), vec![wrote, wrote]);
        assert_eq!(cached_volume_state(), Some(state));
    }

    #[test]
    fn the_stream_that_follows_keeps_the_same_route_and_replaces_a_different_one() {
        let dac = Registered::new(true, true);
        dac.stop_stream_holding_the_dac();
        let generation = dac.generation();
        let level = cached_volume_state();

        // Discovery at the next stream start finds the same Feature Unit: the
        // route is the same route, so a write that is in flight stays valid.
        install_volume_control(Some(control().into()));
        assert_eq!(dac.generation(), generation);
        assert_eq!(cached_volume_state(), level);
        assert!(has_hardware_volume());

        // A stream on another terminal finds another unit: a new route, read again.
        let mut other = control();
        other.feature_unit_id += 1;
        install_volume_control(Some(other.into()));
        assert_ne!(dac.generation(), generation);
        assert_eq!(cached_volume_state(), None, "read again, not carried over");
        assert!(has_hardware_volume());
    }

    #[test]
    fn clearing_the_registration_ends_the_control() {
        let dac = Registered::new(true, true);
        dac.stop_stream_holding_the_dac();

        clear_session_state();

        assert!(!has_hardware_volume());
        assert!(write_volume_fraction(0.5).is_err());
        assert!(write_mute(true).is_err());
        assert!(read_volume_state().is_err());
        assert!(dac.dac.lock().unwrap().volume_writes.is_empty());
    }

    #[test]
    fn the_original_level_is_handed_back_after_the_stream_closed() {
        let dac = Registered::new(true, true);
        // Found with the first stream, before the library wrote anything.
        dac.dac.lock().unwrap().volume = [ORIGINAL_RAW; 3];
        {
            let _hold = HARDWARE_VOLUME_MUTEX.lock();
            note_original_hardware_volume(&device(), &control());
        }
        write_volume_fraction(0.2).unwrap();
        assert_ne!(dac.raw(), vec![ORIGINAL_RAW; 2]);
        dac.stop_stream_holding_the_dac();
        assert_eq!(original_volume_db(), Some(-20.0));

        // The host hands the DAC to another driver: close with the restore action.
        assert!(set_original_volume_action(ORIGINAL_VOLUME_RESTORE));
        clear_session_state();

        assert_eq!(dac.raw(), vec![ORIGINAL_RAW; 2]);
        assert!(SESSION_STATE.lock().is_none());
    }

    #[test]
    fn hand_back_restores_the_original_with_the_stream_stopped_and_ends_the_record() {
        let dac = Registered::new(true, true);
        dac.dac.lock().unwrap().volume = [ORIGINAL_RAW; 3];
        {
            let _hold = HARDWARE_VOLUME_MUTEX.lock();
            note_original_hardware_volume(&device(), &control());
        }
        write_volume_fraction(0.9).unwrap();
        dac.stop_stream_holding_the_dac();

        assert_eq!(hand_back_original_volume(), Ok(true));
        assert_eq!(dac.raw(), vec![ORIGINAL_RAW; 2]);
        assert_eq!(
            original_volume_db(),
            None,
            "the record ends once handed back"
        );
        assert_eq!(hand_back_original_volume(), Ok(false));
    }
}

/// What `Dac::open` does with the DAC's level before any stream can start: the
/// start-up attenuation, its verification, the original level it must preserve,
/// and what happens to a DAC whose level cannot be made safe. The fake Feature
/// Unit answers the control transfers in-process.
#[cfg(test)]
mod startup_volume_tests {
    use super::fake_dac::{control, device, Registered};
    use super::*;
    use crate::config::{DacConfig, StartupVolume};

    fn db(db: i32) -> i16 {
        (db * 256) as i16
    }

    fn attenuate(max_db: f64) -> DacConfig {
        DacConfig {
            startup_volume: StartupVolume::Attenuate { max_db },
            ..DacConfig::default()
        }
    }

    /// What the library does once discovery has found `control`.
    fn open_with(dac: &Registered, config: DacConfig, control: HardwareVolumeControl) {
        dac.configure(config);
        let _hold = HARDWARE_VOLUME_MUTEX.lock();
        adopt_volume_control(&device(), Some(control.into()));
    }

    fn report() -> crate::volume::StartupVolumeReport {
        startup_report().expect("a control with a start-up report")
    }

    #[test]
    fn a_loud_dac_comes_up_at_the_ceiling_with_the_original_recorded_first() {
        let dac = Registered::new(false, false);
        dac.set_levels(db(0), db(0));
        open_with(&dac, attenuate(-40.0), control());

        assert_eq!(dac.raw(), vec![db(-40), db(-40)]);
        let report = report();
        assert_eq!(report.original_db, vec![0.0, 0.0]);
        assert_eq!(report.applied_db, vec![-40.0, -40.0]);
        assert_eq!(report.limit_db, 0.0, "the quietest original channel");
        assert!(report.attenuated && !report.clamped_to_minimum);
        assert_eq!(report.max_db, Some(-40.0));
        // The record holds the pre-attenuation level, not the attenuated one.
        assert_eq!(original_volume_db(), Some(0.0));
        // The control works and its cached level is the attenuated one.
        assert!(has_hardware_volume());
        assert_eq!(cached_volume_state().unwrap().db, -40.0);
        assert_eq!(
            startup_lowered_volume().unwrap().db,
            -40.0,
            "the open changed the level"
        );
    }

    #[test]
    fn a_channel_is_never_raised() {
        let dac = Registered::new(false, false);
        dac.set_levels(db(-64), db(-64));
        open_with(&dac, attenuate(-40.0), control());

        assert_eq!(dac.raw(), vec![db(-64), db(-64)]);
        assert!(
            dac.dac.lock().unwrap().volume_writes.is_empty(),
            "nothing was written"
        );
        let report = report();
        assert_eq!(report.applied_db, report.original_db);
        assert_eq!(report.limit_db, -64.0);
        assert!(!report.attenuated);
        assert_eq!(startup_lowered_volume(), None, "no change, no event");
        assert!(has_hardware_volume());
    }

    #[test]
    fn the_ceiling_rounds_down_to_a_step_the_dac_supports() {
        let dac = Registered::new(false, false);
        dac.set_levels(db(0), db(0));
        let mut coarse = control();
        coarse.ranges = vec![RawRange {
            min: db(-80),
            max: 0,
            resolution: 3 * 256,
        }];
        coarse.resolution_raw = 3 * 256;
        open_with(&dac, attenuate(-40.0), coarse);

        // -80, -77, ... -41, -38: the ceiling is the step below it.
        assert_eq!(dac.raw(), vec![db(-41), db(-41)]);
        assert_eq!(report().applied_db, vec![-41.0, -41.0]);
    }

    #[test]
    fn a_ceiling_below_the_dacs_minimum_clamps_to_it_and_reports_that() {
        let dac = Registered::new(false, false);
        dac.set_levels(db(0), db(-10));
        let mut shallow = control();
        shallow.ranges = vec![RawRange {
            min: db(-30),
            max: 0,
            resolution: 256,
        }];
        shallow.min_volume_raw = db(-30);
        open_with(&dac, attenuate(-40.0), shallow);

        assert_eq!(dac.raw(), vec![db(-30), db(-30)]);
        let report = report();
        assert!(report.clamped_to_minimum);
        assert_eq!(report.applied_db, vec![-30.0, -30.0]);
        assert_eq!(
            report.max_db,
            Some(-40.0),
            "what was asked is still reported"
        );
    }

    #[test]
    fn a_channel_already_at_the_silent_value_is_kept() {
        let dac = Registered::new(false, false);
        // The left channel sits at the DAC's minimum (silence); the right is loud.
        dac.set_levels(db(-80), db(0));
        open_with(&dac, attenuate(-40.0), control());

        let writes = dac.dac.lock().unwrap().volume_writes.clone();
        assert!(
            writes.iter().all(|(channel, _)| *channel == 2),
            "the silent channel is never written: {writes:?}"
        );
        // One level for the control: the loud channel follows the silent one.
        assert_eq!(dac.raw(), vec![db(-80), db(-80)]);
        let report = report();
        assert_eq!(report.original_db, vec![-80.0, 0.0]);
        assert_eq!(report.limit_db, -80.0);
    }

    #[test]
    fn channels_are_lowered_independently_and_each_original_is_kept_for_hand_back() {
        let dac = Registered::new(false, false);
        dac.set_levels(db(-10), db(-70));
        open_with(&dac, attenuate(-40.0), control());

        // Left was loud and comes down; right was already quiet and is not written.
        let writes = dac.dac.lock().unwrap().volume_writes.clone();
        assert_eq!(
            writes,
            vec![(1, db(-70))],
            "only the loud channel, and nothing is raised"
        );
        assert_eq!(dac.raw(), vec![db(-70), db(-70)]);
        let report = report();
        assert_eq!(report.original_db, vec![-10.0, -70.0]);
        assert_eq!(report.applied_db, vec![-70.0, -70.0]);
        assert_eq!(report.limit_db, -70.0);
        // Different originals have no single level...
        assert_eq!(original_volume_db(), None);

        // ...but each one is restored.
        assert_eq!(hand_back_original_volume(), Ok(true));
        assert_eq!(dac.raw(), vec![db(-10), db(-70)]);
    }

    #[test]
    fn keep_leaves_the_levels_alone() {
        let dac = Registered::new(false, false);
        dac.set_levels(db(0), db(0));
        let keep = DacConfig {
            startup_volume: StartupVolume::Keep,
            ..DacConfig::default()
        };
        open_with(&dac, keep, control());

        assert_eq!(dac.raw(), vec![db(0), db(0)]);
        assert!(dac.dac.lock().unwrap().volume_writes.is_empty());
        let report = report();
        assert_eq!(report.applied_db, report.original_db);
        assert!(!report.attenuated);
        assert_eq!(report.max_db, None);
        assert_eq!(report.limit_db, 0.0);
        assert!(
            has_hardware_volume(),
            "the control is there, just not lowered"
        );
        assert_eq!(startup_lowered_volume(), None);
    }

    #[test]
    fn a_dac_that_does_not_take_the_attenuation_is_unusable_and_refused() {
        let dac = Registered::new(false, false);
        dac.set_levels(db(0), db(0));
        dac.dac.lock().unwrap().ignore_volume_writes = true;
        open_with(&dac, attenuate(-40.0), control());

        // The read-back still says 0 dB: the attenuation cannot be verified.
        assert!(!has_hardware_volume(), "no control is offered");
        assert!(startup_report().is_none());
        let reason = SESSION_STATE
            .lock()
            .as_ref()
            .and_then(|state| state.hardware_volume_error.clone())
            .unwrap();
        assert!(
            reason.contains("start-up volume protection failed"),
            "{reason}"
        );
        assert!(reason.contains("could not be verified"), "{reason}");

        // With a control required, a stream is refused; otherwise it may go ahead.
        assert_eq!(
            ensure_volume_if_required(true),
            Err(crate::Error::VolumeUnavailable)
        );
        assert_eq!(ensure_volume_if_required(false), Ok(()));
        // What the library may have changed is still on record for hand-back.
        assert!(ORIGINAL_HARDWARE_VOLUME
            .lock()
            .is_recorded(&original_volume_device_key(&device())));
    }

    #[test]
    fn a_dac_that_cannot_be_read_is_unusable_too() {
        let dac = Registered::new(false, false);
        dac.dac.lock().unwrap().unreachable = true;
        open_with(&dac, attenuate(-40.0), control());
        assert!(!has_hardware_volume());
        assert_eq!(
            ensure_volume_if_required(true),
            Err(crate::Error::VolumeUnavailable)
        );
    }

    #[test]
    fn no_control_at_all_is_refused_only_when_one_is_required() {
        let none = Registered::new(false, false);
        assert!(!has_hardware_volume());
        assert_eq!(
            ensure_volume_if_required(true),
            Err(crate::Error::VolumeUnavailable)
        );
        assert_eq!(ensure_volume_if_required(false), Ok(()));
        drop(none); // the fake registration is process-wide: one at a time
        let dac = Registered::new(false, true);
        assert_eq!(
            ensure_volume_if_required(true),
            Ok(()),
            "a DAC with a control is never refused"
        );
        drop(dac);
    }

    #[test]
    fn a_stream_whose_own_route_has_no_volume_is_refused_even_if_open_found_one() {
        // Open found a control through the first playback stream; the stream that
        // is being opened plays through a terminal that has none.
        let dac = Registered::new(false, false);
        dac.set_levels(db(0), db(0));
        open_with(&dac, attenuate(-40.0), control());
        assert_eq!(ensure_volume_if_required(true), Ok(()));
        {
            let _hold = HARDWARE_VOLUME_MUTEX.lock();
            adopt_volume_control(&device(), None);
        }
        assert!(!has_hardware_volume());
        assert_eq!(
            ensure_volume_if_required(true),
            Err(crate::Error::VolumeUnavailable)
        );
        assert_eq!(
            ensure_volume_if_required(false),
            Ok(()),
            "a fixed level the user allowed"
        );
    }

    #[test]
    fn hand_back_restores_the_true_original_and_it_survives_a_reopen() {
        let dac = Registered::new(false, false);
        dac.set_levels(db(-5), db(-5));
        open_with(&dac, attenuate(-40.0), control());
        assert_eq!(dac.raw(), vec![db(-40), db(-40)]);

        // The session ends with the level kept (the host takes the DAC straight
        // back) and a new one opens the same DAC: it is already at the ceiling,
        // so nothing is written, and the report still names the true original.
        *SESSION_STATE.lock() = Some(fake_dac::state(false, None));
        dac.dac.lock().unwrap().volume_writes.clear();
        open_with(&dac, attenuate(-40.0), control());
        assert!(dac.dac.lock().unwrap().volume_writes.is_empty());
        let report = report();
        assert_eq!(report.original_db, vec![-5.0, -5.0]);
        assert_eq!(report.applied_db, vec![-40.0, -40.0]);
        assert!(
            report.attenuated,
            "below the level it had before the library touched it"
        );
        assert_eq!(report.limit_db, -5.0);
        assert_eq!(startup_lowered_volume(), None, "this open wrote nothing");

        // Closing for the restore action puts the true original back.
        assert!(set_original_volume_action(ORIGINAL_VOLUME_RESTORE));
        clear_session_state();
        assert_eq!(dac.raw(), vec![db(-5), db(-5)]);
    }

    #[test]
    fn a_louder_level_left_by_a_kept_session_is_brought_down_again() {
        let dac = Registered::new(false, false);
        dac.set_levels(db(-5), db(-5));
        open_with(&dac, attenuate(-40.0), control());
        write_volume_db(-10.0).unwrap();

        *SESSION_STATE.lock() = Some(fake_dac::state(false, None));
        open_with(&dac, attenuate(-40.0), control());
        assert_eq!(dac.raw(), vec![db(-40), db(-40)]);
        assert_eq!(
            report().original_db,
            vec![-5.0, -5.0],
            "still the first original"
        );
    }

    #[test]
    fn a_route_that_comes_back_keeps_the_level_the_host_set_since() {
        let dac = Registered::new(false, false);
        dac.set_levels(db(0), db(0));
        open_with(&dac, attenuate(-40.0), control());
        write_volume_db(-20.0).unwrap();
        let writes = dac.dac.lock().unwrap().volume_writes.len();

        // The next stream's discovery finds the same Feature Unit: the start-up
        // step has run for it, so the host's -20 dB is not pulled back to -40.
        {
            let _hold = HARDWARE_VOLUME_MUTEX.lock();
            adopt_volume_control(&device(), Some(control().into()));
        }
        assert_eq!(dac.raw(), vec![db(-20), db(-20)]);
        assert_eq!(dac.dac.lock().unwrap().volume_writes.len(), writes);
        assert_eq!(cached_volume_state().unwrap().db, -20.0);
        // The original is still the first one.
        assert_eq!(original_volume_db(), Some(0.0));
    }

    #[test]
    fn another_feature_unit_is_a_new_route_that_still_needs_its_start_up_step() {
        let dac = Registered::new(false, false);
        dac.set_levels(db(0), db(0));
        open_with(&dac, attenuate(-40.0), control());
        assert!(!startup_volume_pending(&control().into()));
        let mut other = control();
        other.feature_unit_id += 1;
        assert!(
            startup_volume_pending(&other.into()),
            "its level was never lowered"
        );
    }

    #[test]
    fn volume_works_without_a_stream_after_the_start_up_step() {
        let dac = Registered::new(false, false);
        dac.set_levels(db(0), db(0));
        open_with(&dac, attenuate(-40.0), control());
        assert!(!SESSION_STATE.lock().as_ref().unwrap().stream_active);

        let state = write_volume_fraction(0.5).unwrap();
        assert!(state.db > -80.0 && state.db < 0.0);
        assert_eq!(write_mute(true).unwrap().muted, Some(true));
        assert_eq!(read_volume_state().unwrap().db, state.db);
        // A level above the ceiling is the host's choice once the DAC is open.
        assert_eq!(write_volume_db(-3.0).unwrap().db, -3.0);
    }

    #[test]
    fn capabilities_say_whether_a_hardware_volume_exists() {
        let with = Registered::new(false, true);
        SESSION_STATE.lock().as_mut().unwrap().capability_model = Some(CapabilityModel::default());
        let capabilities = crate::transport::api::capabilities().unwrap();
        assert!(capabilities.has_hardware_volume && capabilities.volume.is_some());
        drop(with);

        let _without = Registered::new(false, false);
        SESSION_STATE.lock().as_mut().unwrap().capability_model = Some(CapabilityModel::default());
        let capabilities = crate::transport::api::capabilities().unwrap();
        assert!(!capabilities.has_hardware_volume && capabilities.volume.is_none());
    }
}

/// Asynchronous endpoints without an explicit feedback endpoint or a compatible
/// implicit feedback source are refused unless the configuration
/// allows streaming them at the nominal rate, and then never bit-perfect.
#[cfg(test)]
mod unsynchronized_async_tests {
    use super::fake_dac::{control, state};
    use super::*;
    use crate::capabilities::AltSetting;

    #[test]
    fn an_async_endpoint_with_feedback_is_admitted() {
        for allow in [false, true] {
            assert_eq!(
                admit_endpoint(SyncType::Asynchronous, 0x81, true, allow),
                EndpointAdmission::Admit
            );
        }
    }

    #[test]
    fn an_async_endpoint_without_feedback_is_refused_unless_allowed() {
        assert_eq!(
            admit_endpoint(SyncType::Asynchronous, 0, false, false),
            EndpointAdmission::RefuseUnsynchronized
        );
        assert_eq!(
            admit_endpoint(SyncType::Asynchronous, 0, false, true),
            EndpointAdmission::Admit
        );
    }

    #[test]
    fn a_declared_but_unresolvable_feedback_endpoint_is_never_streamed() {
        for allow in [false, true] {
            assert_eq!(
                admit_endpoint(SyncType::Asynchronous, 0x81, false, allow),
                EndpointAdmission::SkipMalformed
            );
        }
    }

    #[test]
    fn adaptive_and_synchronous_endpoints_need_no_feedback() {
        for sync in [SyncType::Adaptive, SyncType::Synchronous, SyncType::NoSync] {
            for allow in [false, true] {
                assert_eq!(
                    admit_endpoint(sync, 0, false, allow),
                    EndpointAdmission::Admit
                );
            }
        }
    }

    #[test]
    fn the_refusal_is_its_own_error_and_a_plain_mismatch_stays_unsupported() {
        let refusal = SelectError::ImplicitFeedback("async, no feedback".into());
        assert_eq!(
            refusal.into_error(Vec::<AltSetting>::new()),
            crate::Error::ImplicitFeedbackUnsupported
        );
        let mismatch = SelectError::NoMatch("no 7.1".into());
        assert!(matches!(
            mismatch.into_error(Vec::new()),
            crate::Error::Unsupported { ref reason, .. } if reason == "no 7.1"
        ));
    }

    #[test]
    fn a_stream_that_drops_low_bits_is_never_bit_perfect() {
        // A 24-bit request on a 20-bit alternate (capabilities::pcm_request_depth):
        // the wire keeps 20 of the 24 bits written.
        let _globals = PAYLOAD_LATCH_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        USB_PCM_PAYLOAD_LATCH.lock().reset();
        USB_PCM_PAYLOAD_LATCH.lock().observe(true, Instant::now());
        let mut stream = state(true, Some(control()));
        assert_eq!(bit_perfect_blocker(&stream), None);

        stream.pcm_truncated = true;
        assert_eq!(
            bit_perfect_blocker(&stream),
            Some(BitPerfectBlocker::FormatChanged)
        );
        assert!(!direct_path_is_bit_perfect(&stream));

        // The flag belongs to the stream: it ends with it.
        stream.set_stream_active(false, true);
        assert!(!stream.pcm_truncated);
    }

    #[test]
    fn a_nominal_rate_async_stream_is_never_bit_perfect_and_says_why() {
        let _globals = PAYLOAD_LATCH_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        USB_PCM_PAYLOAD_LATCH.lock().reset();
        USB_PCM_PAYLOAD_LATCH.lock().observe(true, Instant::now());
        let mut stream = state(true, Some(control()));
        assert_eq!(bit_perfect_blocker(&stream), None);
        assert!(direct_path_is_bit_perfect(&stream));

        stream.unsynchronized_async = true;
        assert_eq!(
            bit_perfect_blocker(&stream),
            Some(BitPerfectBlocker::UnsynchronizedAsync)
        );
        assert!(!direct_path_is_bit_perfect(&stream));
        assert!(
            bit_perfect_release_reason(&stream).contains("asynchronous endpoint without feedback")
        );

        // The flag belongs to the stream: it ends with it.
        stream.set_stream_active(false, true);
        assert!(!stream.unsynchronized_async);
    }

    #[test]
    fn the_blockers_are_reported_in_order_of_precedence() {
        let _globals = PAYLOAD_LATCH_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        USB_PCM_PAYLOAD_LATCH.lock().reset();
        let mut stream = state(true, None);
        // Nothing audited yet.
        assert_eq!(
            bit_perfect_blocker(&stream),
            Some(BitPerfectBlocker::PayloadUnverified)
        );
        USB_PCM_PAYLOAD_LATCH.lock().observe(true, Instant::now());
        assert_eq!(bit_perfect_blocker(&stream), None);

        stream.software_volume_active = true;
        assert_eq!(
            bit_perfect_blocker(&stream),
            Some(BitPerfectBlocker::SoftwareGain)
        );
        stream.clock_verification_passed = false;
        assert_eq!(
            bit_perfect_blocker(&stream),
            Some(BitPerfectBlocker::ClockUnverified)
        );
        stream
            .requested_playback_format
            .as_mut()
            .unwrap()
            .sample_rate = 96_000;
        assert_eq!(
            bit_perfect_blocker(&stream),
            Some(BitPerfectBlocker::FormatChanged)
        );
        stream.stream_active = false;
        assert_eq!(
            bit_perfect_blocker(&stream),
            Some(BitPerfectBlocker::NoStream)
        );
        assert_eq!(
            BitPerfectBlocker::UnsynchronizedAsync.code(),
            "unsynchronized_async"
        );
    }
}

/// The pacing label: what the transport does for an admitted endpoint, and
/// `None` for the ones it would never stream.
#[cfg(test)]
mod pacing_tests {
    use super::*;
    use crate::capabilities::Pacing;

    const FEEDBACK: u8 = 0x81;

    /// (sync type, bSynchAddress, resolved feedback endpoint, allow unsynchronized async,
    /// expected pacing).
    type Row = (SyncType, u8, Option<u8>, bool, Option<Pacing>);

    fn table() -> Vec<Row> {
        let explicit = Some(Pacing::ExplicitFeedback { endpoint: FEEDBACK });
        let mut rows: Vec<Row> = Vec::new();
        for allow in [false, true] {
            rows.extend([
                // Asynchronous with its feedback endpoint: polled, whatever the config says.
                (
                    SyncType::Asynchronous,
                    FEEDBACK,
                    Some(FEEDBACK),
                    allow,
                    explicit,
                ),
                // The feedback endpoint found by its usage bits rather than bSynchAddress.
                (SyncType::Asynchronous, 0, Some(FEEDBACK), allow, explicit),
                // A declared feedback endpoint that cannot be resolved is never streamed.
                (SyncType::Asynchronous, FEEDBACK, None, allow, None),
                (SyncType::Adaptive, FEEDBACK, None, allow, None),
                // Adaptive and synchronous follow the host's packet timing.
                (SyncType::Adaptive, 0, None, allow, Some(Pacing::Adaptive)),
                (
                    SyncType::Synchronous,
                    0,
                    None,
                    allow,
                    Some(Pacing::Synchronous),
                ),
                // The transport only polls feedback for an asynchronous endpoint.
                (
                    SyncType::Adaptive,
                    FEEDBACK,
                    Some(FEEDBACK),
                    allow,
                    Some(Pacing::Adaptive),
                ),
                (
                    SyncType::Synchronous,
                    FEEDBACK,
                    Some(FEEDBACK),
                    allow,
                    Some(Pacing::Synchronous),
                ),
                // No synchronisation declared: nothing comes back, nominal rate.
                (
                    SyncType::NoSync,
                    0,
                    None,
                    allow,
                    Some(Pacing::Unsynchronized),
                ),
            ]);
        }
        rows.extend([
            // Asynchronous without feedback: refused unless the config allows the nominal rate.
            (SyncType::Asynchronous, 0, None, false, None),
            (
                SyncType::Asynchronous,
                0,
                None,
                true,
                Some(Pacing::Unsynchronized),
            ),
        ]);
        rows
    }

    #[test]
    fn each_endpoint_shape_has_the_pacing_the_transport_gives_it() {
        for (sync, synch_address, feedback, allow, expected) in table() {
            assert_eq!(
                endpoint_pacing(sync, synch_address, feedback, allow),
                expected,
                "{sync:?} synch=0x{synch_address:02x} feedback={feedback:?} allow={allow}"
            );
        }
    }

    #[test]
    fn an_endpoint_has_a_pacing_exactly_when_the_scan_admits_it() {
        for (sync, synch_address, feedback, allow, _) in table() {
            let admitted = admit_endpoint(sync, synch_address, feedback.is_some(), allow)
                == EndpointAdmission::Admit;
            assert_eq!(
                endpoint_pacing(sync, synch_address, feedback, allow).is_some(),
                admitted,
                "{sync:?} synch=0x{synch_address:02x} feedback={feedback:?} allow={allow}"
            );
        }
    }

    #[test]
    fn the_negotiated_label_matches_the_capability_label_of_the_same_endpoint() {
        // `negotiate` labels the admitted candidate with `admitted_pacing`, the
        // capability scan with `endpoint_pacing`: the same answer for the same endpoint.
        for (sync, synch_address, feedback, allow, expected) in table() {
            if let Some(pacing) = expected {
                assert_eq!(admitted_pacing(sync, feedback), pacing);
                assert_eq!(
                    endpoint_pacing(sync, synch_address, feedback, allow),
                    Some(pacing)
                );
            }
        }
    }

    #[test]
    fn unsynchronized_asynchronous_pacing_is_the_streams_unsynchronized_async_flag() {
        // stream_open sets `unsynchronized_async` (the UnsynchronizedAsync bit-perfect
        // blocker) when an asynchronous endpoint has no feedback endpoint.
        for sync in [
            SyncType::Asynchronous,
            SyncType::Adaptive,
            SyncType::Synchronous,
            SyncType::NoSync,
        ] {
            for feedback in [None, Some(FEEDBACK)] {
                let flag = sync == SyncType::Asynchronous && feedback.is_none();
                let labelled = sync == SyncType::Asynchronous
                    && admitted_pacing(sync, feedback) == Pacing::Unsynchronized;
                assert_eq!(flag, labelled, "{sync:?} feedback={feedback:?}");
            }
        }
    }

    #[test]
    fn pacing_codes_are_stable() {
        assert_eq!(
            Pacing::ExplicitFeedback { endpoint: 0x83 }.code(),
            "explicit_feedback"
        );
        assert_eq!(
            Pacing::ExplicitFeedback { endpoint: 0x83 }.feedback_endpoint(),
            Some(0x83)
        );
        assert_eq!(Pacing::Adaptive.code(), "adaptive");
        assert_eq!(Pacing::Synchronous.code(), "synchronous");
        assert_eq!(Pacing::Unsynchronized.code(), "unsynchronized");
        assert_eq!(Pacing::Adaptive.feedback_endpoint(), None);
    }
}

#[cfg(test)]
mod type_i_exact_tests {
    use super::*;

    #[test]
    fn unsigned8_and_float32_use_the_real_ring_and_encoder_without_changing_source_bits() {
        let _guard = PAYLOAD_LATCH_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for encoding in [PcmEncoding::Unsigned8, PcmEncoding::Float32] {
            let slot = if encoding == PcmEncoding::Unsigned8 {
                1
            } else {
                4
            };
            let stats = Arc::new(RuntimeStats::new(48_000, 2, 40, 20, 1, 10));
            let ring = Arc::new(Mutex::new(PcmRing::new(stats.buffer_capacity_samples, 2)));
            let mut format = test_pcm_format();
            format.pcm_encoding = encoding;
            format.bit_depth = slot * 8;
            let hub = crate::events::EventHub::start();
            let shared = StreamShared::new(ring.clone(), stats.clone(), hub, format, slot);
            let mut candidate = super::pcm_ring_hold_tests::pcm_candidate();
            candidate.format_tag = encoding.format_tag();
            candidate.subslot_size = slot;
            candidate.bit_resolution = slot * 8;
            let source: Vec<u8> = if encoding == PcmEncoding::Unsigned8 {
                (0..=255u8).cycle().take(1024).collect()
            } else {
                // Exact IEEE bit patterns: signed zero, infinities, quiet/signaling NaNs, subnormals.
                [
                    0u32, 0x80000000, 0x7f800000, 0xff800000, 0x7fc12345, 0x7fa12345, 1, 0x80000001,
                ]
                .into_iter()
                .cycle()
                .take(256)
                .flat_map(u32::to_le_bytes)
                .collect()
            };
            assert_eq!(shared.write_bytes(&source).unwrap(), source.len());
            assert!(shared.write_samples(&[0, 0]).is_err());
            assert!(shared.set_software_gain(0.5).is_err());
            let mut scheduler = IsoPacketScheduler::new(48_000, usize::from(slot) * 2, 125);
            let silence = if encoding == PcmEncoding::Unsigned8 {
                0x80
            } else {
                0
            };
            shared.set_paused(true);
            let prepare = |scheduler: &mut IsoPacketScheduler| {
                prepare_iso_transfer_payload(
                    scheduler,
                    &ring,
                    &stats,
                    &candidate,
                    usize::from(slot),
                    2,
                    usize::from(slot) * 2,
                    DsdTransportMode::None,
                    false,
                    false,
                )
                .unwrap()
                .unwrap()
            };
            let held = prepare(&mut scheduler);
            assert!(held.transfer_buffer.iter().all(|byte| *byte == silence));
            assert_eq!(ring.lock().len_samples() * usize::from(slot), source.len());
            shared.set_paused(false);
            shared.drain();
            let mut restored = Vec::new();
            while ring.lock().len_samples() > 0 {
                let payload = prepare(&mut scheduler);
                let music_bytes = payload.music_frames * 2 * usize::from(slot);
                restored.extend_from_slice(&payload.transfer_buffer[..music_bytes]);
                assert!(payload.transfer_buffer[music_bytes..]
                    .iter()
                    .all(|byte| *byte == silence));
            }
            assert_eq!(restored, source);
            shared.flush();
            let primed = prepare(&mut scheduler);
            assert!(primed.held);
            assert!(primed.transfer_buffer.iter().all(|byte| *byte == silence));
        }
    }

    #[test]
    fn unsigned_and_float_requests_are_distinct_and_type_ii_iii_never_become_pcm() {
        for request in [
            crate::StreamRequest::pcm_u8(48_000, 2),
            crate::StreamRequest::pcm_float32(48_000, 2),
        ] {
            let format = api::playback_format_from_request(&request).unwrap();
            assert_ne!(format.pcm_encoding, PcmEncoding::Signed);
            let mut candidate = super::pcm_ring_hold_tests::pcm_candidate();
            candidate.subslot_size = request.bit_depth / 8;
            candidate.bit_resolution = request.bit_depth;
            assert!(validate_transport_against_playback_format(&candidate, format).is_err());
            candidate.format_tag = format.pcm_encoding.format_tag();
            assert!(validate_transport_against_playback_format(&candidate, format).is_ok());
        }
        for kind in [2, 3] {
            let bytes = [
                16, 0x24, 1, 1, 0, kind, 1, 0, 0, 0, 2, 3, 0, 0, 0, 0, 6, 0x24, 2, kind, 4, 32,
            ];
            assert!(parse_streaming_extra(0x20, &bytes).is_none());
        }
    }
}

#[cfg(test)]
mod ambiguous_pcm_format_tests {
    use super::*;
    #[test]
    fn equal_geometry_signed32_float32_bitmap_plays_signed_pcm_only() {
        // DESC-7 / FMT-7: ALSA offers S32_LE (and FLOAT_LE) from a PCM|IEEE_FLOAT
        // 4/32 alternate (format.c:127-128, 146-147). The integer reading is kept;
        // the float reading is withheld, since nothing on the wire selects it.
        let mut bytes = [
            16, 0x24, 1, 1, 0, 1, 5, 0, 0, 0, 2, 3, 0, 0, 0, 0, 6, 0x24, 2, 1, 4, 32,
        ];
        let both = parse_streaming_extra(0x20, &bytes).unwrap();
        assert_eq!(both.format_tag, FORMAT_TAG_PCM);
        assert_eq!(both.uac2_formats, Some(1));
        assert_eq!((both.subslot_size, both.bit_resolution), (4, 32));
        assert!(!ambiguous_type_i_pcm(
            both.uac2_formats,
            both.subslot_size,
            both.bit_resolution
        ));
        // A 3/24 alternate with both bits keeps both: float cannot apply there.
        bytes[20] = 3;
        bytes[21] = 24;
        assert_eq!(
            parse_streaming_extra(0x20, &bytes).unwrap().uac2_formats,
            Some(5)
        );
        bytes[20] = 4;
        bytes[21] = 32;
        bytes[6] = 4;
        assert_eq!(
            parse_streaming_extra(0x20, &bytes).unwrap().format_tag,
            FORMAT_TAG_IEEE_FLOAT
        );
        bytes[6] = 1;
        assert_eq!(
            parse_streaming_extra(0x20, &bytes).unwrap().format_tag,
            FORMAT_TAG_PCM
        );
    }
}

#[cfg(test)]
mod empty_reconfigure_drain_tests {
    use super::*;
    #[test]
    fn unprimed_empty_stream_drains_without_waiting_for_audio_that_will_never_arrive() {
        let stats = Arc::new(RuntimeStats::new(48_000, 2, 40, 20, 10, 10));
        let ring = Arc::new(Mutex::new(PcmRing::new(stats.buffer_capacity_samples, 2)));
        let shared = StreamShared::new(
            ring,
            stats.clone(),
            crate::events::EventHub::start(),
            test_pcm_format(),
            2,
        );
        assert!(!stats.started.load(Ordering::Acquire));
        shared.drain();
        assert!(shared.is_drained());
        shared.flush();
        assert!(!shared.is_drained());
        shared.write_bytes(&[1, 2, 3, 4]).unwrap();
        shared.drain();
        assert!(!shared.is_drained());
    }
}

#[test]
fn active_clock_evidence_keeps_a_mismatch_until_verified_retry() {
    use super::stream_open::active_rate_evidence;
    let mismatch = Some(44_100);
    for read in [None, Some(0), Some(48_000)] {
        assert_eq!(
            active_rate_evidence(48_000, mismatch, read, false),
            (mismatch, true)
        );
    }
    assert_eq!(
        active_rate_evidence(48_000, mismatch, Some(48_000), true),
        (Some(48_000), false)
    );
    assert_eq!(
        active_rate_evidence(48_000, None, None, false),
        (None, false)
    );
    assert_eq!(
        active_rate_evidence(48_000, None, Some(48_000), false),
        (Some(48_000), false)
    );
}

/// Hand-built AudioControl topologies for volume discovery, answered by the
/// fake DAC: which Feature Units a playback terminal's volume route drives, and
/// which control transfers reach each unit.
#[cfg(test)]
mod volume_topology_fixtures {
    use super::fake_dac::{self, FakeUnit, Registered, INTERFACE};
    use super::*;

    /// The USB streaming Input Terminal every fixture plays into.
    pub(crate) const USB_IT: u8 = 1;
    /// UAC2 bmaControls: mute read/write (bits 0-1), volume read/write (2-3).
    pub(crate) const UAC2_MUTE_VOLUME: u32 = 0b1111;
    /// UAC1 bmaControls: mute (bit 0), volume (bit 1).
    pub(crate) const UAC1_MUTE_VOLUME: u32 = 0b11;
    pub(crate) const UAC1_VOLUME: u32 = 0b10;

    /// `units` are (id, source, bmaControls); `outputs` are (id, source, wTerminalType).
    pub(crate) fn topology(
        protocol: AudioControlProtocol,
        units: &[(u8, u8, &[u32])],
        outputs: &[(u8, u8, u16)],
    ) -> AudioControlTopology {
        let mut sources = Vec::new();
        let feature_units = units
            .iter()
            .map(|&(id, source, controls)| {
                sources.push((id, vec![source]));
                FeatureUnit {
                    b_unit_id: id,
                    b_source_id: source,
                    b_control_size: if protocol == AudioControlProtocol::Uac1 {
                        1
                    } else {
                        4
                    },
                    bma_controls: controls.to_vec(),
                }
            })
            .collect();
        let output_terminals = outputs
            .iter()
            .map(|&(id, source, terminal_type)| {
                sources.push((id, vec![source]));
                OutputTerminal {
                    b_terminal_id: id,
                    w_terminal_type: terminal_type,
                    b_assoc_terminal: 0,
                    b_source_id: source,
                    i_terminal: 0,
                }
            })
            .collect();
        AudioControlTopology {
            interface_number: INTERFACE,
            protocol,
            streaming_interfaces: vec![1],
            input_terminals: vec![InputTerminal {
                b_terminal_id: USB_IT,
                w_terminal_type: 0x0101,
                b_assoc_terminal: 0,
                b_c_source_id: 0,
                b_nr_channels: 2,
                w_channel_config: 0,
                i_terminal: 0,
            }],
            feature_units,
            output_terminals,
            sources,
            invalid_units: Vec::new(),
            invalid_input_terminals: Vec::new(),
        }
    }

    /// The fake device as a DAC with this VID:PID (read from its fd at open).
    pub(crate) fn device_with_id(vendor_id: u16, product_id: u16) -> UsbDevice {
        let mut device = fake_dac::device();
        device.vendor_id = vendor_id;
        device.product_id = product_id;
        device
    }

    /// A registration with no control installed whose Feature Units `extra`
    /// (besides `fake_dac::UNIT`) start at `raw`.
    pub(crate) fn registered(extra: &[u8], raw: i16) -> Registered {
        let dac = Registered::new(false, false);
        dac.set_levels(raw, raw);
        {
            let mut fake = dac.dac.lock().unwrap();
            fake.volume[0] = raw;
            for &unit in extra {
                fake.units.insert(unit, FakeUnit::at(raw));
            }
        }
        dac
    }

    /// Discovery for `terminal` on `topology`, then what open does with it.
    /// `_stream_channels` is the width of the stream that opens; it names the
    /// case under test only, since a unit is driven on its own channels
    /// (`AudioControlProtocol::volume_channels`), whatever the stream's width.
    pub(crate) fn discover_and_adopt(
        dac: &Registered,
        device: &UsbDevice,
        topology: &AudioControlTopology,
        _stream_channels: u16,
    ) {
        dac.configure(crate::config::DacConfig::default());
        let _hold = HARDWARE_VOLUME_MUTEX.lock();
        let discovered = discover_hardware_volume_control_for_terminal(device, topology, USB_IT)
            .expect("discovery");
        adopt_volume_control(device, discovered);
    }
}

/// ALSA's per-device Feature Unit rules (VOL-1, VOL-4): exact VID:PID, and
/// discovery sends nothing to a unit ALSA never touches.
#[cfg(test)]
mod volume_unit_rule_tests {
    use super::fake_dac::{self, UNIT};
    use super::volume_topology_fixtures::*;
    use super::*;

    const DB: i16 = 256;
    const VOLUME: u16 = 0x0200;

    fn pcm2702_topology() -> AudioControlTopology {
        // linex_map (mixer_maps.c:212-216): "FU: master volume - left / right / mute".
        topology(
            AudioControlProtocol::Uac1,
            &[(3, USB_IT, &[UAC1_MUTE_VOLUME, UAC1_VOLUME, UAC1_VOLUME])],
            &[(2, 3, 0x0301)],
        )
    }

    #[test]
    fn pcm2702_is_attenuated_per_channel_not_through_its_dead_master_volume() {
        let dac = registered(&[3], 0);
        let device = device_with_id(0x08bb, 0x2702);
        discover_and_adopt(&dac, &device, &pcm2702_topology(), 2);

        let fake = dac.dac.lock().unwrap();
        let to_unit = fake.requests_to(3);
        assert!(
            to_unit
                .iter()
                .all(|request| request.selector != VOLUME || request.channel != 0),
            "the master volume is never read or written: {to_unit:?}"
        );
        assert_eq!(
            fake.units[&3].volume_writes,
            vec![(1, -40 * DB), (2, -40 * DB)],
            "left and right are lowered"
        );
        assert_eq!(fake.units[&3].volume[0], 0, "the master is left alone");
        drop(fake);
        assert!(has_hardware_volume());
        assert!(startup_report().unwrap().attenuated);
    }

    #[test]
    fn the_pcm2702_rule_is_exact_another_dac_keeps_its_master_volume() {
        let dac = registered(&[3], 0);
        let device = device_with_id(0x08bb, 0x2703);
        discover_and_adopt(&dac, &device, &pcm2702_topology(), 2);
        assert_eq!(
            dac.dac.lock().unwrap().units[&3].volume_writes,
            vec![(0, -40 * DB)]
        );
    }

    #[test]
    fn tenx_tp6911_per_channel_volume_is_never_used() {
        // mixer.c:2274-2279: "disable non-functional volume control", channels = 0.
        let per_channel_only = topology(
            AudioControlProtocol::Uac1,
            &[(3, USB_IT, &[0b01, UAC1_VOLUME, UAC1_VOLUME])],
            &[(2, 3, 0x0301)],
        );
        let dac = registered(&[3], 0);
        let device = device_with_id(0x1130, 0xf211);
        discover_and_adopt(&dac, &device, &per_channel_only, 2);
        assert!(!has_hardware_volume(), "no usable volume channel");
        assert!(
            dac.dac.lock().unwrap().requests_to(3).is_empty(),
            "nothing to probe"
        );
        assert_eq!(
            ensure_volume_if_required(true),
            Err(crate::Error::VolumeUnavailable)
        );
        drop(dac);

        // ALSA still builds the master controls of that unit.
        let dac = registered(&[3], 0);
        discover_and_adopt(&dac, &device, &pcm2702_topology(), 2);
        assert_eq!(
            dac.dac.lock().unwrap().units[&3].volume_writes,
            vec![(0, -40 * DB)]
        );
    }

    fn assert_untouched(dac: &fake_dac::Registered, unit: u8) {
        let requests = dac.dac.lock().unwrap().requests_to(unit);
        assert!(
            requests.is_empty(),
            "no control transfer may reach unit {unit}: {requests:?}"
        );
    }

    #[test]
    fn scms_usb3318_fu_10_is_never_touched() {
        // mixer_maps.c:325-331, 659-666: "a firmware lock up when anything
        // attempts to access FU 10".
        for (vendor, product) in [(0x27ac, 0x1000), (0x25c4, 0x0003)] {
            let only_fu_10 = topology(
                AudioControlProtocol::Uac2,
                &[(10, USB_IT, &[UAC2_MUTE_VOLUME])],
                &[(2, 10, 0x0301)],
            );
            let dac = registered(&[10], 0);
            discover_and_adopt(&dac, &device_with_id(vendor, product), &only_fu_10, 2);
            assert_untouched(&dac, 10);
            assert!(!has_hardware_volume());
            drop(dac);

            // A unit behind it is still found, and FU 10 is still not touched.
            let behind = topology(
                AudioControlProtocol::Uac2,
                &[
                    (10, USB_IT, &[UAC2_MUTE_VOLUME]),
                    (UNIT, 10, &[UAC2_MUTE_VOLUME]),
                ],
                &[(2, UNIT, 0x0301)],
            );
            let dac = registered(&[10], 0);
            discover_and_adopt(&dac, &device_with_id(vendor, product), &behind, 2);
            assert_untouched(&dac, 10);
            assert!(has_hardware_volume());
            assert_eq!(dac.dac.lock().unwrap().volume[0], -40 * DB);
        }
    }

    #[test]
    fn the_scms_rule_is_exact_to_the_device_and_the_unit() {
        let fu_10 = topology(
            AudioControlProtocol::Uac2,
            &[(10, USB_IT, &[UAC2_MUTE_VOLUME])],
            &[(2, 10, 0x0301)],
        );
        let dac = registered(&[10], 0);
        discover_and_adopt(&dac, &device_with_id(0x27ac, 0x1001), &fu_10, 2);
        assert!(has_hardware_volume(), "another product's FU 10 is used");
        drop(dac);
        let fu_11 = topology(
            AudioControlProtocol::Uac2,
            &[(11, USB_IT, &[UAC2_MUTE_VOLUME])],
            &[(2, 11, 0x0301)],
        );
        let dac = registered(&[11], 0);
        discover_and_adopt(&dac, &device_with_id(0x27ac, 0x1000), &fu_11, 2);
        assert!(has_hardware_volume(), "the KEF's other units are used");
    }

    #[test]
    fn dell_alc4020_fus_16_and_19_are_never_touched() {
        // mixer_maps.c:364-375: "got screwed up when zero volume is passed".
        let dock = topology(
            AudioControlProtocol::Uac1,
            &[
                (16, USB_IT, &[UAC1_MUTE_VOLUME]),
                (19, USB_IT, &[UAC1_MUTE_VOLUME]),
            ],
            &[(2, 16, 0x0301), (3, 19, 0x0302)],
        );
        let dac = registered(&[16, 19], 0);
        discover_and_adopt(&dac, &device_with_id(0x0bda, 0x4014), &dock, 2);
        assert_untouched(&dac, 16);
        assert_untouched(&dac, 19);
        assert!(!has_hardware_volume());
    }

    #[test]
    fn audient_fu_12_is_not_a_master_volume() {
        // mixer_maps.c:516-540: FU 12 "does not apply volume to all of its
        // channels"; ALSA renames it so that userspace does not adopt it.
        for product in [0x0002, 0x0008, 0x000d] {
            let only_fu_12 = topology(
                AudioControlProtocol::Uac2,
                &[(12, USB_IT, &[UAC2_MUTE_VOLUME])],
                &[(2, 12, 0x0301)],
            );
            let dac = registered(&[12], 0);
            discover_and_adopt(&dac, &device_with_id(0x2708, product), &only_fu_12, 2);
            assert_untouched(&dac, 12);
            assert!(!has_hardware_volume(), "product {product:04x}");
            assert_eq!(dac.dac.lock().unwrap().units[&12].volume, [0; 3]);
        }
        // The EVO4 (2708:0006) has no such rule.
        let dac = registered(&[12], 0);
        let only_fu_12 = topology(
            AudioControlProtocol::Uac2,
            &[(12, USB_IT, &[UAC2_MUTE_VOLUME])],
            &[(2, 12, 0x0301)],
        );
        discover_and_adopt(&dac, &device_with_id(0x2708, 0x0006), &only_fu_12, 2);
        assert!(has_hardware_volume());
    }

    /// The Plantronics GameCom 780 (CM6302): UAC1, FU 9 ("speaker out",
    /// mixer_maps.c:321) with master mute and volume, the only unit on the
    /// headset's playback path.
    fn gamecom780_topology(terminal_type: u16) -> AudioControlTopology {
        topology(
            AudioControlProtocol::Uac1,
            &[(9, USB_IT, &[UAC1_MUTE_VOLUME, UAC1_VOLUME, UAC1_VOLUME])],
            &[(2, 9, terminal_type)],
        )
    }

    #[test]
    fn gamecom780_fu_9_is_never_touched() {
        // VOL2-2. mixer_maps.c:319-322 (gamecom780_map, applied at 578-581):
        // "Plantronics Gamecom 780 has a broken volume control, better to
        // disable it", { 9, NULL }; quirks.c:802-811: "other values are either
        // too loud or silent due to firmware bug". No request may reach FU 9:
        // not the RANGE read, not the original record, not the start-up step.
        for terminal_type in [0x0301, 0x0402] {
            let dac = registered(&[9], 0);
            let device = device_with_id(0x047f, 0xc010);
            discover_and_adopt(&dac, &device, &gamecom780_topology(terminal_type), 2);
            assert_untouched(&dac, 9);
            assert!(
                !has_hardware_volume(),
                "FU 9 is not counted as a controlled unit"
            );
            assert!(startup_report().is_none(), "no start-up step was run");
            assert_eq!(
                ensure_volume_if_required(true),
                Err(crate::Error::VolumeUnavailable),
                "the headset is refused when a hardware volume is required"
            );
            assert_eq!(ensure_volume_if_required(false), Ok(()));
            // No control reaches FU 9 afterwards either.
            assert!(write_volume_fraction(0.5).is_err());
            assert!(write_volume_db(-20.0).is_err());
            assert!(step_volume(1, 1).is_err());
            assert!(write_mute(true).is_err());
            assert_eq!(hand_back_original_volume(), Ok(false));
            assert_untouched(&dac, 9);
            assert_eq!(dac.dac.lock().unwrap().units[&9].volume, [0; 3]);
        }
    }

    #[test]
    fn gamecom780_rule_applies_under_every_policy_and_is_exact() {
        // A safety rule (ruling 10): SourceBacked does not lift it.
        let dac = registered(&[9], 0);
        let device = device_with_id(0x047f, 0xc010);
        dac.configure(crate::config::DacConfig {
            quirk_policy: crate::quirk::QuirkPolicy::SourceBacked,
            ..crate::config::DacConfig::default()
        });
        {
            let _hold = HARDWARE_VOLUME_MUTEX.lock();
            let discovered = discover_hardware_volume_control_for_terminal(
                &device,
                &gamecom780_topology(0x0301),
                USB_IT,
            )
            .expect("discovery");
            adopt_volume_control(&device, discovered);
        }
        assert_untouched(&dac, 9);
        assert!(!has_hardware_volume());
        drop(dac);

        // Another Plantronics product's FU 9 is used.
        let dac = registered(&[9], 0);
        discover_and_adopt(
            &dac,
            &device_with_id(0x047f, 0xc011),
            &gamecom780_topology(0x0301),
            2,
        );
        assert!(has_hardware_volume());
        drop(dac);

        // A unit behind FU 9 on the same path is still found.
        let behind = topology(
            AudioControlProtocol::Uac1,
            &[
                (9, USB_IT, &[UAC1_MUTE_VOLUME]),
                (UNIT, 9, &[UAC1_MUTE_VOLUME]),
            ],
            &[(2, UNIT, 0x0301)],
        );
        let dac = registered(&[9], 0);
        discover_and_adopt(&dac, &device_with_id(0x047f, 0xc010), &behind, 2);
        assert_untouched(&dac, 9);
        assert!(has_hardware_volume());
    }

    #[test]
    fn the_rules_apply_under_the_default_policy() {
        assert_eq!(
            crate::config::DacConfig::default().quirk_policy,
            crate::quirk::QuirkPolicy::VerifiedOnly
        );
        let dac = registered(&[10], 0);
        let only_fu_10 = topology(
            AudioControlProtocol::Uac2,
            &[(10, USB_IT, &[UAC2_MUTE_VOLUME])],
            &[(2, 10, 0x0301)],
        );
        discover_and_adopt(&dac, &device_with_id(0x27ac, 0x1000), &only_fu_10, 2);
        assert_untouched(&dac, 10);
    }
}

/// VOL-2: every Feature Unit with a usable volume on a path from the stream's
/// USB Input Terminal to a non-USB Output Terminal is part of the route. The
/// start-up step, the original record, hand-back and the volume control cover
/// them all, and a route one of whose units cannot be made safe is refused.
#[cfg(test)]
mod volume_unit_set_tests {
    use super::fake_dac::{Registered, UNIT};
    use super::volume_topology_fixtures::*;
    use super::*;

    const DB: i16 = 256;
    const SECOND: u8 = 6;

    /// IT -> FU 5 -> OT headphones, IT -> FU 6 -> OT speaker (the shape of the
    /// KTMicro map, mixer_maps.c:396-401).
    fn fan_out() -> AudioControlTopology {
        topology(
            AudioControlProtocol::Uac2,
            &[
                (UNIT, USB_IT, &[UAC2_MUTE_VOLUME]),
                (SECOND, USB_IT, &[UAC2_MUTE_VOLUME]),
            ],
            &[(10, UNIT, 0x0302), (11, SECOND, 0x0301)],
        )
    }

    fn open(dac: &Registered, topology: &AudioControlTopology) {
        discover_and_adopt(dac, &fake_dac::device(), topology, 2);
    }

    fn levels(dac: &Registered) -> (i16, i16) {
        let fake = dac.dac.lock().unwrap();
        (fake.volume[0], fake.units[&SECOND].volume[0])
    }

    #[test]
    fn a_fan_out_attenuates_both_units_before_any_stream() {
        let dac = registered(&[SECOND], 0);
        open(&dac, &fan_out());
        assert_eq!(levels(&dac), (-40 * DB, -40 * DB));
        assert!(has_hardware_volume());
        let report = startup_report().unwrap();
        assert!(report.attenuated);
        assert_eq!(report.applied_db, vec![-40.0]);
    }

    #[test]
    fn both_originals_are_recorded_and_handed_back() {
        let dac = registered(&[SECOND], 0);
        dac.dac
            .lock()
            .unwrap()
            .units
            .get_mut(&SECOND)
            .unwrap()
            .volume = [-6 * DB; 3];
        open(&dac, &fan_out());
        assert_eq!(levels(&dac), (-40 * DB, -40 * DB));
        assert_eq!(hand_back_original_volume(), Ok(true));
        assert_eq!(
            levels(&dac),
            (0, -6 * DB),
            "each unit gets its own original"
        );
    }

    #[test]
    fn the_volume_control_drives_both_units_in_step() {
        let dac = registered(&[SECOND], 0);
        open(&dac, &fan_out());
        let state = write_volume_db(-20.0).unwrap();
        assert_eq!(state.db, -20.0);
        assert_eq!(levels(&dac), (-20 * DB, -20 * DB));
        write_volume_fraction(1.0).unwrap();
        assert_eq!(levels(&dac), (0, 0));
        step_volume(-1, 16).unwrap();
        let (first, second) = levels(&dac);
        assert!(first < 0 && first == second, "{first} {second}");
        assert_eq!(write_mute(true).unwrap().muted, Some(true));
        let fake = dac.dac.lock().unwrap();
        assert!(fake.muted && fake.units[&SECOND].muted, "both are muted");
    }

    #[test]
    fn units_with_different_ranges_follow_in_db_rounded_down_on_their_own_lattice() {
        let dac = registered(&[SECOND], 0);
        dac.dac.lock().unwrap().range = Some(RawRange {
            min: -60 * DB,
            max: 0,
            resolution: 3 * DB,
        });
        open(&dac, &fan_out());
        // The primary is the unit the walk meets first, FU 6 here (the one a
        // single-unit walk returned); FU 5 follows it.
        let route = crate::transport::api::volume_route_signature().unwrap();
        assert_eq!(route.primary().feature_unit_id, SECOND);
        // -40 dB on -60, -57, ... -42, -39 is -42 on FU 5; FU 6 then comes to
        // -42 too, so the reported level is that of every branch.
        assert_eq!(levels(&dac), (-42 * DB, -42 * DB));
        assert_eq!(cached_volume_state().unwrap().db, -42.0);
        assert_eq!(write_volume_db(-20.0).unwrap().db, -20.0);
        assert_eq!(levels(&dac), (-21 * DB, -20 * DB));
        // The control stops at FU 5's minimum, the highest minimum of the route:
        // below it FU 5 could not follow and would be louder than reported.
        assert_eq!(hardware_volume_range().unwrap().min_db, -60.0);
        assert_eq!(write_volume_db(-70.0).unwrap().db, -60.0);
        assert_eq!(levels(&dac), (-60 * DB, -60 * DB));
        assert_eq!(write_volume_fraction(0.0).unwrap().db, -60.0);
        assert_eq!(step_volume(-1, 16).unwrap().db, -60.0, "the bottom end");
        assert_eq!(levels(&dac), (-60 * DB, -60 * DB));
        // Each unit is read back against its own target.
        assert_eq!(read_volume_state().unwrap().db, -60.0);
    }

    fn set_unit(dac: &Registered, unit: u8, raw: i16) {
        let mut fake = dac.dac.lock().unwrap();
        match fake.units.get_mut(&unit) {
            Some(state) => state.volume = [raw; 3],
            None => fake.volume = [raw; 3],
        }
    }

    fn open_with(dac: &Registered, startup: crate::config::StartupVolume) {
        dac.configure(crate::config::DacConfig {
            startup_volume: startup,
            ..crate::config::DacConfig::default()
        });
        let _hold = HARDWARE_VOLUME_MUTEX.lock();
        let discovered =
            discover_hardware_volume_control_for_terminal(&fake_dac::device(), &fan_out(), USB_IT)
                .unwrap();
        adopt_volume_control(&fake_dac::device(), discovered);
    }

    const ATTENUATE: crate::config::StartupVolume =
        crate::config::StartupVolume::Attenuate { max_db: -40.0 };

    /// Review fix 1: after the start-up step every unit is at the quietest
    /// unit's level, so the reported (primary) level is that of every branch.
    #[test]
    fn after_start_up_every_unit_is_at_the_quietest_units_level() {
        // The primary (FU 6) was already quiet, the other loud.
        let dac = registered(&[SECOND], 0);
        set_unit(&dac, SECOND, -60 * DB);
        open_with(&dac, ATTENUATE);
        assert_eq!(levels(&dac), (-60 * DB, -60 * DB));
        assert_eq!(cached_volume_state().unwrap().db, -60.0);
        assert!(startup_report().unwrap().applied_db == vec![-60.0]);
        drop(dac);
        // The other way round.
        let dac = registered(&[SECOND], 0);
        set_unit(&dac, UNIT, -60 * DB);
        open_with(&dac, ATTENUATE);
        assert_eq!(levels(&dac), (-60 * DB, -60 * DB));
        let report = startup_report().unwrap();
        assert_eq!(report.original_db, vec![0.0]);
        assert_eq!(report.applied_db, vec![-60.0]);
        assert!(report.attenuated);
        assert_eq!(report.limit_db, -60.0);
    }

    #[test]
    fn keep_still_brings_the_louder_unit_down_to_the_quietest() {
        let dac = registered(&[SECOND], 0);
        set_unit(&dac, SECOND, -20 * DB);
        open_with(&dac, crate::config::StartupVolume::Keep);
        assert_eq!(levels(&dac), (-20 * DB, -20 * DB));
        assert_eq!(cached_volume_state().unwrap().db, -20.0);
        let writes = dac.dac.lock().unwrap().units[&SECOND].volume_writes.clone();
        assert!(
            writes.is_empty(),
            "the quietest unit is not touched: {writes:?}"
        );
        // Hand-back restores each unit's own original.
        assert_eq!(hand_back_original_volume(), Ok(true));
        assert_eq!(levels(&dac), (0, -20 * DB));
    }

    /// VOL2-3 (second grounding pass): a primary below another unit's minimum
    /// is a quiet, safe state. The route is kept: the primary is not touched
    /// (alignment only ever lowers), the other unit comes down to its own
    /// minimum, and the reported level is the loudest unit's, an upper bound on
    /// every branch. Under Attenuate and Keep alike.
    #[test]
    fn a_primary_below_another_units_minimum_keeps_the_route_at_the_loudest_level() {
        let coarse = RawRange {
            min: -60 * DB,
            max: 0,
            resolution: DB,
        };
        for startup in [ATTENUATE, crate::config::StartupVolume::Keep] {
            let dac = registered(&[SECOND], 0);
            dac.dac.lock().unwrap().range = Some(coarse);
            set_unit(&dac, SECOND, -70 * DB);
            open_with(&dac, startup);
            assert!(has_hardware_volume(), "{startup:?}");
            {
                let fake = dac.dac.lock().unwrap();
                assert!(
                    fake.units[&SECOND].volume_writes.is_empty(),
                    "the primary is never raised: {:?}",
                    fake.units[&SECOND].volume_writes
                );
            }
            // FU 5 at its minimum, the primary where it was.
            assert_eq!(levels(&dac), (-60 * DB, -70 * DB), "{startup:?}");
            // The reported level is the loudest branch's.
            assert_eq!(cached_volume_state().unwrap().db, -60.0, "{startup:?}");
            let report = startup_report().unwrap();
            assert_eq!(report.applied_db, vec![-60.0], "{startup:?}");
            assert!(report.attenuated, "{startup:?}");
            assert_eq!(read_volume_state().unwrap().db, -60.0);
            // A step down raises nothing; the bottom of the control neither.
            assert_eq!(step_volume(-1, 16).unwrap().db, -60.0);
            assert_eq!(write_volume_fraction(0.0).unwrap().db, -60.0);
            assert_eq!(levels(&dac), (-60 * DB, -70 * DB), "{startup:?}");
            assert!(dac.dac.lock().unwrap().units[&SECOND]
                .volume_writes
                .is_empty());
            // A raise the host asks for moves both.
            assert_eq!(write_volume_db(-50.0).unwrap().db, -50.0);
            assert_eq!(levels(&dac), (-50 * DB, -50 * DB), "{startup:?}");
        }
    }

    #[test]
    fn a_silent_primary_stays_silent_and_the_others_go_to_their_minimum() {
        for startup in [ATTENUATE, crate::config::StartupVolume::Keep] {
            let dac = registered(&[SECOND], 0);
            set_unit(&dac, SECOND, crate::volume::RAW_SILENCE);
            open_with(&dac, startup);
            assert!(has_hardware_volume(), "{startup:?}");
            let fake = dac.dac.lock().unwrap();
            assert!(fake.units[&SECOND].volume_writes.is_empty(), "{startup:?}");
            assert_eq!(fake.units[&SECOND].volume[0], crate::volume::RAW_SILENCE);
            assert_eq!(fake.volume[0], -80 * DB, "{startup:?}");
            drop(fake);
            // The reported level is the loudest branch's: FU 5 at its minimum.
            assert_eq!(cached_volume_state().unwrap().db, -80.0);
        }
    }

    #[test]
    fn an_off_lattice_primary_is_not_rounded_up() {
        // -40.5 dB on a 1 dB lattice: the step above is -40 dB, louder.
        let off = -40 * DB - 128;
        for startup in [ATTENUATE, crate::config::StartupVolume::Keep] {
            let dac = registered(&[SECOND], 0);
            set_unit(&dac, SECOND, off);
            open_with(&dac, startup);
            let fake = dac.dac.lock().unwrap();
            assert!(
                fake.units[&SECOND].volume_writes.is_empty(),
                "{startup:?}: {:?}",
                fake.units[&SECOND].volume_writes
            );
            assert_eq!(fake.units[&SECOND].volume[0], off);
            assert_eq!(fake.volume[0], -41 * DB, "{startup:?}: the step below");
        }
    }

    #[test]
    fn a_unit_that_cannot_come_down_to_the_primary_refuses_the_route() {
        // FU 5 cannot go below -30 dB, FU 6 (the primary) cannot go above -50.
        let dac = registered(&[SECOND], -50 * DB);
        dac.dac.lock().unwrap().range = Some(RawRange {
            min: -30 * DB,
            max: 0,
            resolution: DB,
        });
        set_unit(&dac, UNIT, 0);
        dac.dac
            .lock()
            .unwrap()
            .units
            .get_mut(&SECOND)
            .unwrap()
            .range = RawRange {
            min: -80 * DB,
            max: -50 * DB,
            resolution: DB,
        };
        open_with(&dac, ATTENUATE);
        assert!(
            !has_hardware_volume(),
            "the speaker branch would be louder than reported"
        );
    }

    /// Review fixes 3 and round 2: a write that raises and fails part-way is
    /// rolled back; the published level is the true one.
    #[test]
    fn a_volume_raise_that_fails_on_the_second_unit_restores_the_first() {
        let dac = registered(&[SECOND], 0);
        open(&dac, &fan_out());
        assert_eq!(levels(&dac), (-40 * DB, -40 * DB));
        // The primary (FU 6) is written first; FU 5 then STALLs.
        dac.dac.lock().unwrap().fail_writes = true;
        assert!(write_volume_db(-20.0).is_err());
        assert_eq!(levels(&dac), (-40 * DB, -40 * DB));
        assert_eq!(cached_volume_state().unwrap().db, -40.0);
        dac.dac.lock().unwrap().fail_writes = false;
        // FU 5 takes the SET but reads back its old level: the read-back
        // mismatch also restores FU 6, and the published level is the true one.
        dac.dac.lock().unwrap().ignore_volume_writes = true;
        assert!(write_volume_db(-20.0).is_err());
        assert_eq!(levels(&dac), (-40 * DB, -40 * DB));
        assert_eq!(cached_volume_state().unwrap().db, -40.0);
    }

    /// Round 2, fix 1: the rollback itself STALLs. The published level is the
    /// loudest unit's, never the primary's when another branch is louder.
    #[test]
    fn a_failed_rollback_publishes_the_loudest_unit() {
        let dac = registered(&[SECOND], 0);
        open(&dac, &fan_out());
        // A raise to -20 dB: the primary (FU 6) takes the SET but stays at
        // -40 dB, FU 5 takes it, the mismatch rolls the raise back, and FU 5's
        // restore STALLs.
        {
            let mut fake = dac.dac.lock().unwrap();
            fake.units.get_mut(&SECOND).unwrap().ignore_volume_writes = true;
            fake.writes_before_failing = Some(1);
        }
        assert!(write_volume_db(-20.0).is_err());
        assert_eq!(levels(&dac), (-20 * DB, -40 * DB), "FU 5's restore STALLed");
        assert_eq!(
            cached_volume_state().unwrap().db,
            -20.0,
            "the loudest branch"
        );
    }

    /// Round 2, fix 2: a lowering that fails part-way keeps what was lowered.
    #[test]
    fn a_volume_cut_that_fails_on_the_second_unit_keeps_the_first_lowered() {
        let dac = registered(&[SECOND], 0);
        open(&dac, &fan_out());
        write_volume_db(-20.0).unwrap();
        dac.dac.lock().unwrap().fail_writes = true;
        assert!(write_volume_db(-50.0).is_err());
        assert_eq!(levels(&dac), (-20 * DB, -50 * DB), "FU 6 stays down");
        assert_eq!(
            cached_volume_state().unwrap().db,
            -20.0,
            "the level of the louder branch"
        );
    }

    /// One unit, no master volume: a per-channel stereo route (PCM2702 after
    /// VOL-1, BADD FU 2, many UAC2 DACs).
    fn per_channel_unit() -> AudioControlTopology {
        topology(
            AudioControlProtocol::Uac2,
            &[(UNIT, USB_IT, &[0b0011, 0b1100, 0b1100])],
            &[(10, UNIT, 0x0302)],
        )
    }

    fn channels(dac: &Registered) -> (i16, i16) {
        let fake = dac.dac.lock().unwrap();
        (fake.volume[1], fake.volume[2])
    }

    /// What the next stream open does with the route it finds (the start-up
    /// step is not pending for it), and whether a stream may open.
    fn reopen(dac: &Registered) {
        discover_and_adopt(dac, &fake_dac::device(), &per_channel_unit(), 2);
        assert!(has_hardware_volume(), "the route is kept");
        assert_eq!(ensure_volume_if_required(true), Ok(()));
    }

    /// VOL2-1 (second grounding pass): on one unit a raise whose second
    /// channel STALLs is rolled back, as before 093c3e2 and as on several units
    /// (ruling 12), and the level published is the true one.
    #[test]
    fn a_one_unit_raise_that_fails_on_the_second_channel_is_rolled_back() {
        let dac = registered(&[], 0);
        open(&dac, &per_channel_unit());
        assert_eq!(channels(&dac), (-40 * DB, -40 * DB));
        dac.dac.lock().unwrap().fail_volume_channel = Some(2);
        assert!(write_volume_db(-20.0).is_err());
        assert_eq!(
            channels(&dac),
            (-40 * DB, -40 * DB),
            "the left channel is put back"
        );
        assert_eq!(cached_volume_state().unwrap().db, -40.0);
        dac.dac.lock().unwrap().fail_volume_channel = None;
        let stepped = step_volume(1, 16).unwrap();
        let (left, right) = channels(&dac);
        assert!(left > -40 * DB && left == right, "{left} {right}");
        assert_eq!(stepped.db, f64::from(left) / 256.0);
        reopen(&dac);
        assert_eq!(cached_volume_state().unwrap().db, stepped.db);
    }

    /// VOL2-1: on one unit a cut whose second channel STALLs keeps the channel
    /// it lowered (ruling 12). The published level is the louder channel's,
    /// and the split wedges neither the volume keys nor the next stream open.
    #[test]
    fn a_one_unit_cut_that_fails_on_the_second_channel_keeps_the_first_lowered() {
        let dac = registered(&[], 0);
        open(&dac, &per_channel_unit());
        write_volume_db(-20.0).unwrap();
        dac.dac.lock().unwrap().fail_volume_channel = Some(2);
        assert!(write_volume_db(-50.0).is_err());
        assert_eq!(channels(&dac), (-50 * DB, -20 * DB), "left stays down");
        assert_eq!(
            cached_volume_state().unwrap().db,
            -20.0,
            "the level of the louder channel"
        );
        dac.dac.lock().unwrap().fail_volume_channel = None;

        // The next stream open keeps the route and reports the louder channel.
        reopen(&dac);
        assert_eq!(channels(&dac), (-50 * DB, -20 * DB), "nothing is raised");
        assert_eq!(cached_volume_state().unwrap().db, -20.0);
        assert_eq!(read_volume_state().unwrap().db, -20.0);

        // A step down brings the louder channel down and raises neither.
        let down = step_volume(-1, 16).unwrap();
        let (left, right) = channels(&dac);
        assert_eq!(left, -50 * DB, "the quieter channel is not raised");
        assert!(right < -20 * DB, "{right}");
        assert_eq!(down.db, f64::from(right) / 256.0, "the louder channel");

        // A step up is a raise that was asked for: both channels go to one
        // level above the louder one.
        let up = step_volume(1, 16).unwrap();
        let (left, right) = channels(&dac);
        assert_eq!(left, right);
        assert_eq!(up.db, f64::from(left) / 256.0);
        assert!(up.db > down.db);

        // An absolute level puts both channels on it.
        write_volume_db(-30.0).unwrap();
        assert_eq!(channels(&dac), (-30 * DB, -30 * DB));
    }

    /// VOL2-1: a one-unit raise whose SETs pass but whose read-back fails is
    /// put back, and the level published is the louder of before and after
    /// (the restore is not confirmed either), never the old, quieter level.
    #[test]
    fn a_one_unit_raise_whose_read_back_fails_publishes_the_louder_level() {
        let dac = registered(&[], 0);
        open(&dac, &per_channel_unit());
        {
            let mut fake = dac.dac.lock().unwrap();
            fake.wrote = false;
            fake.reads_fail_after_a_write = true;
        }
        assert!(write_volume_db(-20.0).is_err());
        assert_eq!(
            channels(&dac),
            (-40 * DB, -40 * DB),
            "the raise is put back"
        );
        assert_eq!(cached_volume_state().unwrap().db, -20.0);
    }

    /// VOL2-1: a step down from a split one-unit state at the bottom keeps the
    /// quieter channel where it is.
    #[test]
    fn a_one_unit_step_down_from_split_channels_never_raises_one() {
        let dac = registered(&[], 0);
        open(&dac, &per_channel_unit());
        {
            // A knob, or a cut that stopped part-way.
            let mut fake = dac.dac.lock().unwrap();
            fake.volume[1] = -70 * DB;
            fake.volume[2] = -20 * DB;
        }
        assert_eq!(read_volume_state().unwrap().db, -20.0);
        let down = step_volume(-1, 2).unwrap();
        let (left, right) = channels(&dac);
        assert_eq!(left, -70 * DB);
        assert!(right < -20 * DB && right > -70 * DB, "{right}");
        assert_eq!(down.db, f64::from(right) / 256.0);
    }

    /// Round 3, fix 1: a unit that took a cut "OK" but cannot be read back is
    /// believed at the louder of before and after, not at the cut.
    #[test]
    fn a_cut_whose_unit_cannot_be_read_back_is_reported_at_the_louder_level() {
        let dac = registered(&[SECOND], 0);
        open(&dac, &fan_out());
        write_volume_db(-20.0).unwrap();
        {
            let mut fake = dac.dac.lock().unwrap();
            fake.ignore_volume_writes = true;
            fake.wrote = false;
            fake.reads_fail_after_a_write = true;
        }
        assert!(write_volume_db(-50.0).is_err());
        assert_eq!(levels(&dac), (-20 * DB, -50 * DB), "FU 5 never took it");
        assert_eq!(cached_volume_state().unwrap().db, -20.0);
    }

    /// Round 3, fix 2: an absolute level at or below the floor never lifts a
    /// silent primary out of silence.
    #[test]
    fn the_bottom_of_the_control_keeps_a_silent_primary_silent() {
        let dac = registered(&[SECOND], 0);
        set_unit(&dac, SECOND, crate::volume::RAW_SILENCE);
        open(&dac, &fan_out());
        write_volume_db(f64::NEG_INFINITY).unwrap();
        write_volume_db(-90.0).unwrap();
        write_volume_fraction(0.0).unwrap();
        let fake = dac.dac.lock().unwrap();
        assert!(
            fake.units[&SECOND].volume_writes.is_empty(),
            "{:?}",
            fake.units[&SECOND].volume_writes
        );
        assert_eq!(fake.units[&SECOND].volume[0], crate::volume::RAW_SILENCE);
        assert_eq!(fake.volume[0], -80 * DB, "the other unit at its minimum");
        drop(fake);
        // A level above the floor is the host's explicit choice.
        assert_eq!(write_volume_db(-30.0).unwrap().db, -30.0);
    }

    /// Clears every volume write the fake has recorded so far.
    fn forget_writes(dac: &Registered) {
        let mut fake = dac.dac.lock().unwrap();
        fake.volume_writes.clear();
        fake.units
            .values_mut()
            .for_each(|unit| unit.volume_writes.clear());
    }

    fn no_volume_writes(dac: &Registered) -> bool {
        let fake = dac.dac.lock().unwrap();
        fake.volume_writes.is_empty()
            && fake
                .units
                .values()
                .all(|unit| unit.volume_writes.is_empty())
    }

    /// Round 4, fix 1: alignment leaves a silent unit silent, so a DAC whose
    /// units both come up at 0x8000 is offered with both silent. The bottom of
    /// the control then writes nothing: no unit rises out of silence.
    #[test]
    fn the_bottom_of_the_control_keeps_every_silent_unit_silent() {
        let silence = crate::volume::RAW_SILENCE;
        let dac = registered(&[SECOND], silence);
        open(&dac, &fan_out());
        assert!(has_hardware_volume());
        assert_eq!(levels(&dac), (silence, silence));
        forget_writes(&dac);
        assert_eq!(
            write_volume_db(f64::NEG_INFINITY).unwrap().db,
            f64::NEG_INFINITY
        );
        assert_eq!(write_volume_fraction(0.0).unwrap().db, f64::NEG_INFINITY);
        assert_eq!(write_volume_db(-90.0).unwrap().db, f64::NEG_INFINITY);
        assert!(no_volume_writes(&dac), "a silent unit was written");
        assert_eq!(levels(&dac), (silence, silence));
    }

    /// Round 4, fix 1: the primary at the floor and a silent other unit. The
    /// bottom of the control does not give the silent unit the floor.
    #[test]
    fn the_bottom_of_the_control_does_not_lift_a_silent_other_unit() {
        let silence = crate::volume::RAW_SILENCE;
        let dac = registered(&[SECOND], 0);
        set_unit(&dac, UNIT, silence);
        open(&dac, &fan_out());
        let route = crate::transport::api::volume_route_signature().unwrap();
        assert_eq!(route.primary().feature_unit_id, SECOND);
        assert_eq!(levels(&dac).0, silence, "alignment leaves FU 5 silent");
        // -80 dB is the floor too: setting it must not lift FU 5 either.
        write_volume_db(-80.0).unwrap();
        assert_eq!(
            levels(&dac),
            (silence, -80 * DB),
            "the primary at the floor"
        );
        forget_writes(&dac);
        write_volume_db(f64::NEG_INFINITY).unwrap();
        write_volume_fraction(0.0).unwrap();
        let fake = dac.dac.lock().unwrap();
        assert!(
            fake.volume_writes.is_empty(),
            "FU 5 was written: {:?}",
            fake.volume_writes
        );
        assert_eq!(fake.volume[0], silence);
        drop(fake);
        // From above the floor the primary comes down; FU 5 stays silent.
        write_volume_db(-30.0).unwrap();
        set_unit(&dac, UNIT, silence);
        forget_writes(&dac);
        write_volume_db(f64::NEG_INFINITY).unwrap();
        assert_eq!(levels(&dac), (silence, -80 * DB));
        assert!(dac.dac.lock().unwrap().volume_writes.is_empty());
    }

    /// Round 4, fix 1: a unit below the level it would follow at the floor
    /// (its own minimum is lower than the route's floor) is not raised to it.
    #[test]
    fn the_bottom_of_the_control_does_not_raise_a_unit_below_the_floor() {
        let dac = registered(&[SECOND], 0);
        dac.dac
            .lock()
            .unwrap()
            .units
            .get_mut(&SECOND)
            .unwrap()
            .range = RawRange {
            min: -60 * DB,
            max: 0,
            resolution: DB,
        };
        set_unit(&dac, UNIT, -80 * DB);
        open(&dac, &fan_out());
        let route = crate::transport::api::volume_route_signature().unwrap();
        assert_eq!(route.primary().feature_unit_id, SECOND);
        assert_eq!(levels(&dac), (-80 * DB, -60 * DB));
        forget_writes(&dac);
        assert_eq!(write_volume_db(f64::NEG_INFINITY).unwrap().db, -60.0);
        assert_eq!(write_volume_fraction(0.0).unwrap().db, -60.0);
        assert!(no_volume_writes(&dac), "FU 5 was raised to -60 dB");
        assert_eq!(levels(&dac), (-80 * DB, -60 * DB));
    }

    /// Round 3, fix 3: after a cut that stopped part-way, a step down brings
    /// the louder branch down instead of stopping at the primary's floor.
    #[test]
    fn a_step_down_brings_a_louder_branch_down() {
        let dac = registered(&[SECOND], 0);
        open(&dac, &fan_out());
        write_volume_db(-20.0).unwrap();
        dac.dac.lock().unwrap().fail_writes = true;
        assert!(write_volume_db(-80.0).is_err());
        dac.dac.lock().unwrap().fail_writes = false;
        assert_eq!(levels(&dac), (-20 * DB, -80 * DB));
        let state = step_volume(-1, 16).unwrap();
        let (louder, primary) = levels(&dac);
        assert_eq!(primary, -80 * DB, "the primary is not raised");
        assert!(louder < -20 * DB, "the louder branch came down: {louder}");
        assert_eq!(state.db, f64::from(louder) / 256.0);
    }

    /// Round 3, fix 4: the start-up report agrees with the published state.
    #[test]
    fn the_start_up_report_of_a_silent_primary_names_the_loudest_branch() {
        let dac = registered(&[SECOND], 0);
        set_unit(&dac, SECOND, crate::volume::RAW_SILENCE);
        open(&dac, &fan_out());
        let report = startup_report().unwrap();
        assert_eq!(report.applied_db, vec![-80.0]);
        assert!(report.attenuated, "FU 5 came down from 0 dB");
        assert_eq!(cached_volume_state().unwrap().db, -80.0);
    }

    #[test]
    fn an_unmute_that_fails_on_the_second_unit_leaves_the_first_muted() {
        let dac = registered(&[SECOND], 0);
        open(&dac, &fan_out());
        write_mute(true).unwrap();
        dac.dac.lock().unwrap().fail_writes = true;
        assert!(write_mute(false).is_err());
        let fake = dac.dac.lock().unwrap();
        assert!(fake.muted && fake.units[&SECOND].muted, "both still muted");
        drop(fake);
        assert_eq!(cached_volume_state().unwrap().muted, Some(true));
    }

    #[test]
    fn a_mute_that_fails_on_the_second_unit_keeps_the_first_muted() {
        let dac = registered(&[SECOND], 0);
        open(&dac, &fan_out());
        dac.dac.lock().unwrap().fail_writes = true;
        assert!(write_mute(true).is_err());
        let fake = dac.dac.lock().unwrap();
        assert!(
            fake.units[&SECOND].muted,
            "the branch that could be silenced is"
        );
        assert!(!fake.muted);
        drop(fake);
        assert_eq!(
            cached_volume_state().unwrap().muted,
            None,
            "the units disagree"
        );
    }

    /// Round 2, fix 5: muting needs no pre-read, so a mute GET_CUR that would
    /// fail cannot stop it.
    #[test]
    fn muting_reads_nothing_before_it_writes() {
        let dac = registered(&[SECOND], 0);
        open(&dac, &fan_out());
        dac.dac.lock().unwrap().requests.clear();
        write_mute(true).unwrap();
        let fake = dac.dac.lock().unwrap();
        let first = fake.requests.first().copied().unwrap();
        assert!(
            first.is_set() && first.selector == 0x0100,
            "{:?}",
            fake.requests
        );
    }

    /// Final review, item 2 (hearing safety): every unit took the unmute, then
    /// the read-back failed. The unmute is rolled back (the raising direction)
    /// and the published state never says muted while the branches may play.
    #[test]
    fn an_unmute_whose_read_back_fails_is_rolled_back_and_never_reported_muted() {
        let dac = registered(&[SECOND], 0);
        open(&dac, &fan_out());
        write_mute(true).unwrap();
        assert_eq!(cached_volume_state().unwrap().muted, Some(true));
        {
            let mut fake = dac.dac.lock().unwrap();
            fake.wrote = false;
            fake.reads_fail_after_a_write = true;
        }
        assert!(write_mute(false).is_err());
        let fake = dac.dac.lock().unwrap();
        assert!(
            fake.muted && fake.units[&SECOND].muted,
            "both units are muted again"
        );
        assert_eq!(fake.mute_writes, vec![true, false, true], "unit 5");
        drop(fake);
        assert_ne!(
            cached_volume_state().and_then(|state| state.muted),
            Some(true),
            "a mute nothing read back is not published"
        );
    }

    #[test]
    fn a_route_with_a_unit_that_cannot_be_attenuated_is_not_controlled() {
        // The unit the walk finds first, then the other one.
        for stuck in [SECOND, UNIT] {
            a_route_with_a_stuck_unit_is_not_controlled(stuck);
        }
    }

    fn a_route_with_a_stuck_unit_is_not_controlled(stuck: u8) {
        let dac = registered(&[SECOND], 0);
        {
            let mut fake = dac.dac.lock().unwrap();
            match fake.units.get_mut(&stuck) {
                Some(unit) => unit.ignore_volume_writes = true,
                None => fake.ignore_volume_writes = true,
            }
        }
        open(&dac, &fan_out());
        assert!(
            !has_hardware_volume(),
            "the speaker branch would play at 0 dB"
        );
        assert_eq!(
            ensure_volume_if_required(true),
            Err(crate::Error::VolumeUnavailable)
        );
        let reason = SESSION_STATE
            .lock()
            .as_ref()
            .and_then(|state| state.hardware_volume_error.clone())
            .unwrap();
        assert!(
            reason.contains("start-up volume protection failed"),
            "{reason}"
        );
        // A unit lowered before the other one failed is still on record, and
        // hand-back puts it back.
        assert!(hand_back_original_volume().is_ok());
        assert_eq!(levels(&dac), (0, 0));
    }

    /// The control transfers of a one-unit route: open, set in dB, step, mute,
    /// read, hand back. Recorded on the code before the unit set (07a54c1); a
    /// single-unit route must send exactly these.
    #[test]
    fn a_single_unit_route_sends_the_same_transfers_as_before() {
        const IN: u8 = 0xa1;
        const OUT: u8 = 0x21;
        const VOL: u16 = 0x0200;
        const MUTE: u16 = 0x0100;
        let single = topology(
            AudioControlProtocol::Uac2,
            &[(UNIT, USB_IT, &[UAC2_MUTE_VOLUME])],
            &[(10, UNIT, 0x0302)],
        );
        let dac = registered(&[], 0);
        open(&dac, &single);
        write_volume_db(-20.0).unwrap();
        step_volume(1, 16).unwrap();
        write_mute(true).unwrap();
        read_volume_state().unwrap();
        hand_back_original_volume().unwrap();
        let fake = dac.dac.lock().unwrap();
        let transcript: Vec<_> = fake
            .requests
            .iter()
            .map(|r| (r.request_type, r.request, r.unit, r.selector, r.channel))
            .collect();
        let (get, set, range) = (1, 1, 2);
        #[rustfmt::skip]
        let before = vec![
            // Discovery: RANGE count, RANGE.
            (IN, range, UNIT, VOL, 0), (IN, range, UNIT, VOL, 0),
            // Original record, start-up read, write, read-back.
            (IN, get, UNIT, VOL, 0), (IN, get, UNIT, VOL, 0), (OUT, set, UNIT, VOL, 0),
            (IN, get, UNIT, VOL, 0),
            // Initial snapshot.
            (IN, get, UNIT, VOL, 0), (IN, get, UNIT, MUTE, 0),
            // set_db: rollback snapshot, write, verify.
            (IN, get, UNIT, VOL, 0), (OUT, set, UNIT, VOL, 0), (IN, get, UNIT, VOL, 0),
            (IN, get, UNIT, MUTE, 0),
            // step: snapshot, rollback snapshot, write, verify.
            (IN, get, UNIT, VOL, 0), (IN, get, UNIT, MUTE, 0), (IN, get, UNIT, VOL, 0),
            (OUT, set, UNIT, VOL, 0), (IN, get, UNIT, VOL, 0), (IN, get, UNIT, MUTE, 0),
            // mute, read-back.
            (OUT, set, UNIT, MUTE, 0), (IN, get, UNIT, VOL, 0), (IN, get, UNIT, MUTE, 0),
            // read.
            (IN, get, UNIT, VOL, 0), (IN, get, UNIT, MUTE, 0),
            // hand-back: read, write, read-back.
            (IN, get, UNIT, VOL, 0), (OUT, set, UNIT, VOL, 0), (IN, get, UNIT, VOL, 0),
        ];
        assert_eq!(transcript, before);
        assert_eq!(
            fake.volume_writes,
            vec![(0, -40 * DB), (0, -20 * DB), (0, -15 * DB), (0, 0)]
        );
        assert_eq!(fake.mute_writes, vec![true]);
    }

    /// Round 2, fix 3: on a one-unit route a step down from the silence code
    /// writes nothing (it must never raise the level out of silence).
    #[test]
    fn a_step_down_from_silence_writes_nothing() {
        let dac = Registered::new(false, true);
        dac.dac.lock().unwrap().volume = [crate::volume::RAW_SILENCE; 3];
        let state = step_volume(-1, 16).unwrap();
        assert_eq!(state.db, f64::NEG_INFINITY);
        assert!(dac.dac.lock().unwrap().volume_writes.is_empty());
    }

    /// Round 4, fix 2 (controller ruling): on a one-unit route the bottom of
    /// the control from the silence code writes nothing either; MIN would
    /// raise the level out of silence.
    #[test]
    fn the_bottom_of_the_control_from_silence_writes_nothing() {
        let dac = Registered::new(false, true);
        dac.dac.lock().unwrap().volume = [crate::volume::RAW_SILENCE; 3];
        assert_eq!(
            write_volume_db(f64::NEG_INFINITY).unwrap().db,
            f64::NEG_INFINITY
        );
        assert_eq!(write_volume_fraction(0.0).unwrap().db, f64::NEG_INFINITY);
        assert_eq!(write_volume_db(-200.0).unwrap().db, f64::NEG_INFINITY);
        let fake = dac.dac.lock().unwrap();
        assert!(fake.volume_writes.is_empty(), "{:?}", fake.volume_writes);
        assert_eq!(fake.volume, [crate::volume::RAW_SILENCE; 3]);
        drop(fake);
        // A level above MIN is the host's explicit choice.
        assert_eq!(write_volume_db(-30.0).unwrap().db, -30.0);
    }

    /// Round 4: a step up is the host's explicit raise, also from silence,
    /// where its first step can be MIN itself.
    #[test]
    fn a_step_up_from_silence_still_raises() {
        for steps in [16, 255] {
            let dac = Registered::new(false, true);
            dac.dac.lock().unwrap().volume = [crate::volume::RAW_SILENCE; 3];
            let state = step_volume(1, steps).unwrap();
            assert!(state.db >= -80.0, "{steps}: {}", state.db);
            assert!(!dac.dac.lock().unwrap().volume_writes.is_empty());
        }
        let silence = crate::volume::RAW_SILENCE;
        let dac = registered(&[SECOND], silence);
        open(&dac, &fan_out());
        for _ in 0..2 {
            step_volume(1, 255).unwrap();
        }
        let (other, primary) = levels(&dac);
        assert!(
            primary >= -80 * DB && other >= -80 * DB,
            "{other} {primary}"
        );
    }

    /// Round 4, fix 2: from any level other than silence the bottom of a
    /// one-unit route sends the transfers it always did, MIN included.
    #[test]
    fn the_bottom_of_a_one_unit_route_sends_the_same_transfers_as_before() {
        const IN: u8 = 0xa1;
        const OUT: u8 = 0x21;
        const VOL: u16 = 0x0200;
        const MUTE: u16 = 0x0100;
        let (get, set) = (1, 1);
        for start in [-30 * DB, -80 * DB] {
            let dac = Registered::new(false, true);
            dac.set_levels(start, start);
            dac.dac.lock().unwrap().requests.clear();
            assert_eq!(write_volume_db(f64::NEG_INFINITY).unwrap().db, -80.0);
            let fake = dac.dac.lock().unwrap();
            let transcript: Vec<_> = fake
                .requests
                .iter()
                .map(|r| (r.request_type, r.request, r.unit, r.selector, r.channel))
                .collect();
            #[rustfmt::skip]
            let before = vec![
                // Rollback snapshot, write, verify.
                (IN, get, UNIT, VOL, 1), (IN, get, UNIT, VOL, 2),
                (OUT, set, UNIT, VOL, 1), (OUT, set, UNIT, VOL, 2),
                (IN, get, UNIT, VOL, 1), (IN, get, UNIT, VOL, 2), (IN, get, UNIT, MUTE, 0),
            ];
            assert_eq!(transcript, before, "from {start}");
            assert_eq!(fake.volume_writes, vec![(1, -80 * DB), (2, -80 * DB)]);
        }
    }

    /// The same on a multi-unit route with a silent primary.
    #[test]
    fn a_step_down_from_a_silent_primary_writes_nothing() {
        let dac = registered(&[SECOND], 0);
        set_unit(&dac, SECOND, crate::volume::RAW_SILENCE);
        open(&dac, &fan_out());
        dac.dac
            .lock()
            .unwrap()
            .units
            .get_mut(&SECOND)
            .unwrap()
            .volume_writes
            .clear();
        dac.dac.lock().unwrap().volume_writes.clear();
        step_volume(-1, 16).unwrap();
        let fake = dac.dac.lock().unwrap();
        assert!(fake.volume_writes.is_empty() && fake.units[&SECOND].volume_writes.is_empty());
    }

    #[test]
    fn a_route_has_a_mute_only_if_every_unit_can_mute() {
        let mixed = topology(
            AudioControlProtocol::Uac2,
            &[
                (UNIT, USB_IT, &[UAC2_MUTE_VOLUME]),
                (SECOND, USB_IT, &[0b1100]),
            ],
            &[(10, UNIT, 0x0302), (11, SECOND, 0x0301)],
        );
        let dac = registered(&[SECOND], 0);
        open(&dac, &mixed);
        assert!(has_hardware_volume());
        assert!(
            write_mute(true).is_err(),
            "the speaker branch cannot be muted"
        );
        let fake = dac.dac.lock().unwrap();
        assert!(fake.mute_writes.is_empty() && !fake.units[&SECOND].muted);
        drop(fake);
        assert_eq!(cached_volume_state().unwrap().muted, None);
    }

    /// Controller ruling on VOL-2: one unit per path, the first usable one
    /// walking from the IT. A unit in series behind it is not touched at all.
    #[test]
    fn only_the_first_unit_in_series_is_touched() {
        let series = topology(
            AudioControlProtocol::Uac2,
            &[
                (UNIT, USB_IT, &[UAC2_MUTE_VOLUME]),
                (SECOND, UNIT, &[UAC2_MUTE_VOLUME]),
            ],
            &[(10, SECOND, 0x0302)],
        );
        let dac = registered(&[SECOND], 0);
        open(&dac, &series);
        write_volume_db(-20.0).unwrap();
        write_mute(true).unwrap();
        hand_back_original_volume().unwrap();
        assert_eq!(levels(&dac), (0, 0));
        let fake = dac.dac.lock().unwrap();
        assert!(
            fake.requests_to(SECOND).is_empty(),
            "no transfer reaches the unit behind the first: {:?}",
            fake.requests_to(SECOND)
        );
        assert_eq!(
            fake.volume_writes,
            vec![(0, -40 * DB), (0, -20 * DB), (0, 0)]
        );
    }

    /// IT -> FU 7 -> (FU 5 -> OT headphones, FU 6 -> OT speaker): FU 7 is the
    /// first unit on both paths, so it is the route, as before the unit set.
    #[test]
    fn a_shared_upstream_unit_is_the_only_unit() {
        const SHARED: u8 = 7;
        let shared = topology(
            AudioControlProtocol::Uac2,
            &[
                (SHARED, USB_IT, &[UAC2_MUTE_VOLUME]),
                (UNIT, SHARED, &[UAC2_MUTE_VOLUME]),
                (SECOND, SHARED, &[UAC2_MUTE_VOLUME]),
            ],
            &[(10, UNIT, 0x0302), (11, SECOND, 0x0301)],
        );
        let dac = registered(&[SECOND, SHARED], 0);
        open(&dac, &shared);
        let route = crate::transport::api::volume_route_signature().unwrap();
        assert_eq!(route.units().len(), 1);
        assert_eq!(route.primary().feature_unit_id, SHARED);
        let fake = dac.dac.lock().unwrap();
        assert_eq!(fake.units[&SHARED].volume[0], -40 * DB);
        assert!(fake.requests_to(UNIT).is_empty() && fake.requests_to(SECOND).is_empty());
    }

    /// The first unit on a path has no usable volume (no volume bit, or a
    /// RANGE with MIN == MAX): the next unit on that path is the one used.
    #[test]
    fn an_unusable_first_unit_hands_the_path_to_the_next_one() {
        let behind = |first: &'static [u32]| {
            topology(
                AudioControlProtocol::Uac2,
                &[(SECOND, USB_IT, first), (UNIT, SECOND, &[UAC2_MUTE_VOLUME])],
                &[(10, UNIT, 0x0302)],
            )
        };
        // Mute only: nothing to probe on FU 6.
        let dac = registered(&[SECOND], 0);
        open(&dac, &behind(&[0b0011]));
        assert_eq!(levels(&dac), (-40 * DB, 0));
        assert!(dac.dac.lock().unwrap().requests_to(SECOND).is_empty());
        drop(dac);
        // A fixed level: FU 6 is probed once (RANGE) and passed over.
        let dac = registered(&[SECOND], 0);
        dac.dac
            .lock()
            .unwrap()
            .units
            .get_mut(&SECOND)
            .unwrap()
            .range = RawRange {
            min: -10 * DB,
            max: -10 * DB,
            resolution: 0,
        };
        open(&dac, &behind(&[UAC2_MUTE_VOLUME]));
        assert_eq!(levels(&dac), (-40 * DB, 0));
        let to_second = dac.dac.lock().unwrap().requests_to(SECOND);
        assert!(
            to_second
                .iter()
                .all(|request| request.request == 2 && !request.is_set()),
            "{to_second:?}"
        );
    }

    #[test]
    fn a_unit_only_on_a_path_to_a_usb_terminal_is_not_part_of_the_route() {
        // FU 6 feeds a USB streaming OT (a loop-back to the host), not an output.
        let to_host = topology(
            AudioControlProtocol::Uac2,
            &[
                (UNIT, USB_IT, &[UAC2_MUTE_VOLUME]),
                (SECOND, USB_IT, &[UAC2_MUTE_VOLUME]),
            ],
            &[(10, UNIT, 0x0302), (11, SECOND, 0x0101)],
        );
        let dac = registered(&[SECOND], 0);
        open(&dac, &to_host);
        assert_eq!(levels(&dac), (-40 * DB, 0));
        assert!(dac.dac.lock().unwrap().requests_to(SECOND).is_empty());
    }
}

/// VOL-3: a stream whose volume discovery fails keeps the route found before
/// only when its terminal resolves to the same units; otherwise the route goes,
/// so the required-volume guard refuses the stream instead of letting it play
/// through a unit that was never lowered.
#[cfg(test)]
mod volume_rediscovery_tests {
    use super::fake_dac::UNIT;
    use super::volume_topology_fixtures::*;
    use super::*;

    const OTHER: u8 = 6;

    fn through(unit: u8) -> AudioControlTopology {
        topology(
            AudioControlProtocol::Uac2,
            &[(unit, USB_IT, &[UAC2_MUTE_VOLUME])],
            &[(10, unit, 0x0302)],
        )
    }

    fn rediscover(topology: &AudioControlTopology) {
        let _hold = HARDWARE_VOLUME_MUTEX.lock();
        let discovered =
            discover_hardware_volume_control_for_terminal(&fake_dac::device(), topology, USB_IT);
        assert!(discovered.is_err(), "{discovered:?}");
        settle_discovered_volume_route(&fake_dac::device(), discovered);
    }

    fn error() -> String {
        SESSION_STATE
            .lock()
            .as_ref()
            .and_then(|state| state.hardware_volume_error.clone())
            .unwrap_or_default()
    }

    #[test]
    fn a_failed_discovery_on_other_units_drops_the_route_and_the_stream_is_refused() {
        // Open found FU 5 through the first playback stream and lowered it.
        let dac = registered(&[], 0);
        discover_and_adopt(&dac, &fake_dac::device(), &through(UNIT), 2);
        assert!(has_hardware_volume());
        // The stream that opens plays through FU 6, whose RANGE read fails.
        rediscover(&through(OTHER));
        assert!(!has_hardware_volume(), "FU 6 was never lowered");
        assert_eq!(
            ensure_volume_if_required(true),
            Err(crate::Error::VolumeUnavailable)
        );
        assert!(error().contains("unit=6"), "{}", error());
        assert_eq!(dac.dac.lock().unwrap().volume[0], -40 * 256);
    }

    #[test]
    fn a_failed_discovery_on_the_same_units_keeps_the_route() {
        let dac = registered(&[], 0);
        discover_and_adopt(&dac, &fake_dac::device(), &through(UNIT), 2);
        let generation = dac.generation();
        dac.dac.lock().unwrap().unreachable = true;
        rediscover(&through(UNIT));
        dac.dac.lock().unwrap().unreachable = false;
        assert!(has_hardware_volume(), "the same unit, already lowered");
        assert_eq!(dac.generation(), generation, "not a new route");
        assert_eq!(ensure_volume_if_required(true), Ok(()));
        assert!(!error().is_empty(), "the failure is still reported");
    }

    #[test]
    fn a_wider_stream_on_the_same_per_channel_unit_is_the_same_route() {
        // FU 5 has no master volume: it is driven on both of its own channels
        // whatever the stream's width (mixer.c:2228-2245), so a six-channel
        // stream whose discovery fails on the same unit keeps the route the
        // stereo stream installed: it drives the same channels.
        let per_channel = topology(
            AudioControlProtocol::Uac2,
            &[(UNIT, USB_IT, &[0, 0b1100, 0b1100])],
            &[(10, UNIT, 0x0302)],
        );
        let dac = registered(&[], 0);
        discover_and_adopt(&dac, &fake_dac::device(), &per_channel, 2);
        assert!(has_hardware_volume());
        {
            let _hold = HARDWARE_VOLUME_MUTEX.lock();
            let resolved = VolumeUnitSet {
                interface_number: fake_dac::INTERFACE,
                unit_ids: vec![UNIT],
            };
            settle_discovered_volume_route(
                &fake_dac::device(),
                Err(VolumeDiscoveryError {
                    message: "RANGE read failed".into(),
                    unit_set: Some(resolved),
                }),
            );
        }
        assert!(has_hardware_volume());
        assert_eq!(dac.raw(), vec![-40 * 256; 2]);
    }

    // VOL-2 hand-back: an original is the level a channel had before this
    // library first wrote to it, kept per (interface, unit, channel). A
    // six-channel per-channel unit is lowered on all six channels by a stereo
    // stream (the unit's own cluster, mixer.c:2228-2245), and adopted again
    // by a six-channel stream it records nothing at the library's own -40 dB:
    // hand-back restores every channel to its true original.
    #[test]
    fn a_wider_stream_on_the_same_unit_hands_back_every_channel_to_its_true_original() {
        let mut per_channel = topology(
            AudioControlProtocol::Uac2,
            &[(
                UNIT,
                USB_IT,
                &[0, 0b1100, 0b1100, 0b1100, 0b1100, 0b1100, 0b1100],
            )],
            &[(10, UNIT, 0x0302)],
        );
        per_channel.input_terminals[0].b_nr_channels = 6;
        let dac = registered(&[], 0);
        let originals = [-5, -6, -3, -4, -7, -8].map(|db: i16| db * 256);
        {
            let mut fake = dac.dac.lock().unwrap();
            fake.volume[1..].copy_from_slice(&originals[..2]);
            fake.surround.copy_from_slice(&originals[2..]);
        }
        let levels = || {
            let fake = dac.dac.lock().unwrap();
            (1..=6)
                .map(|channel| fake.level(channel))
                .collect::<Vec<_>>()
        };
        discover_and_adopt(&dac, &fake_dac::device(), &per_channel, 2);
        assert_eq!(
            levels(),
            vec![-40 * 256; 6],
            "the stereo stream lowered every channel of the unit"
        );
        discover_and_adopt(&dac, &fake_dac::device(), &per_channel, 6);
        assert_eq!(levels(), vec![-40 * 256; 6]);

        assert_eq!(hand_back_original_volume(), Ok(true));
        assert_eq!(levels(), originals.to_vec());
        assert!(!dac.original_recorded(), "each channel restored once");
    }

    #[test]
    fn a_failure_before_the_units_are_known_drops_the_route() {
        let dac = registered(&[], 0);
        discover_and_adopt(&dac, &fake_dac::device(), &through(UNIT), 2);
        {
            let _hold = HARDWARE_VOLUME_MUTEX.lock();
            settle_discovered_volume_route(
                &fake_dac::device(),
                Err("USB playback AudioControl topology is missing or ambiguous"
                    .to_string()
                    .into()),
            );
        }
        assert!(!has_hardware_volume());
        assert_eq!(
            ensure_volume_if_required(true),
            Err(crate::Error::VolumeUnavailable)
        );
    }
}

/// VOL-8 / CAP-U1: the volume walk passes through Mixer, Selector, Processing,
/// Extension and Effect Units, parsed from the class-specific descriptors, and
/// keeps one unit per path where paths merge.
#[cfg(test)]
mod volume_pass_through_tests {
    use super::fake_dac::{self, UNIT};
    use super::volume_topology_fixtures::*;
    use super::*;

    const DB: i16 = 256;
    const FU: u8 = 9;
    const VIA: u8 = 3;
    const OT: u8 = 2;

    /// One class-specific descriptor: `body` from bDescriptorSubtype on.
    fn cs(body: &[u8]) -> Vec<u8> {
        let mut descriptor = vec![(body.len() + 2) as u8, 0x24];
        descriptor.extend_from_slice(body);
        descriptor
    }

    fn uac1(via: Vec<u8>) -> Vec<u8> {
        [
            cs(&[0x01, 0x00, 0x01, 0, 0, 1, 1]),
            // IT: USB streaming, 2 channels.
            cs(&[0x02, USB_IT, 0x01, 0x01, 0, 2, 0x03, 0x00, 0, 0]),
            via,
            // FU: master mute and volume, no per-channel controls.
            cs(&[0x06, FU, VIA, 1, 0x03, 0, 0, 0]),
            cs(&[0x03, OT, 0x01, 0x03, 0, FU, 0]),
        ]
        .concat()
    }

    fn uac2(via: Vec<u8>) -> Vec<u8> {
        let mut fu = vec![0x06, FU, VIA, 0x0f, 0, 0, 0];
        fu.extend_from_slice(&[0; 8]);
        fu.push(0);
        [
            cs(&[0x02, USB_IT, 0x01, 0x01, 0, 0x29, 2, 0, 0, 0, 0, 0, 0, 0, 0]),
            via,
            cs(&fu),
            cs(&[0x03, OT, 0x01, 0x03, 0, FU, 0x29, 0, 0, 0]),
        ]
        .concat()
    }

    fn uac3(via: Vec<u8>) -> Vec<u8> {
        let mut fu = vec![0x07, FU, VIA, 0x0f, 0, 0, 0];
        fu.extend_from_slice(&[0; 8]);
        fu.extend_from_slice(&[0, 0]);
        [
            cs(&[
                0x02, USB_IT, 0x01, 0x01, 0, 0x29, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0,
            ]),
            via,
            cs(&fu),
            cs(&[
                0x03, OT, 0x01, 0x03, 0, FU, 0x29, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            ]),
        ]
        .concat()
    }

    /// Mixer or Selector: bNrInPins at 4.
    fn pins_at_4(subtype: u8, sources: &[u8]) -> Vec<u8> {
        let mut body = vec![subtype, VIA, sources.len() as u8];
        body.extend_from_slice(sources);
        body.extend_from_slice(&[0, 0, 0, 0]);
        cs(&body)
    }

    /// Processing or Extension: bNrInPins at 6.
    fn pins_at_6(subtype: u8, sources: &[u8]) -> Vec<u8> {
        let mut body = vec![subtype, VIA, 0x01, 0x00, sources.len() as u8];
        body.extend_from_slice(sources);
        body.extend_from_slice(&[0, 0, 0, 0, 0]);
        cs(&body)
    }

    /// Effect: bSourceID at 6.
    fn effect(subtype: u8, source: u8) -> Vec<u8> {
        cs(&[subtype, VIA, 0x01, 0x00, source, 0, 0, 0, 0])
    }

    /// Opens on the topology parsed from `extra` and checks that FU 9, behind
    /// the unit under test, is the route and was lowered to -40 dB.
    fn assert_found_through(protocol_code: u8, extra: &[u8], what: &str) {
        let topology = parse_audio_control_topology(fake_dac::INTERFACE, protocol_code, extra)
            .expect("parse")
            .expect("a topology");
        let dac = registered(&[FU], 0);
        discover_and_adopt(&dac, &fake_dac::device(), &topology, 2);
        assert!(has_hardware_volume(), "{what}: no volume found");
        assert_eq!(
            dac.dac.lock().unwrap().units[&FU].volume[0],
            -40 * DB,
            "{what}: FU {FU} is lowered"
        );
        assert!(startup_report().unwrap().attenuated, "{what}");
    }

    #[test]
    fn an_audio_control_interface_with_an_unknown_protocol_is_read_as_uac1() {
        // Linux's mixer reads an unknown bInterfaceProtocol as UAC1
        // (mixer.c:3916-3926, "case UAC_VERSION_1: default:"), as card.c
        // does for the streams it creates (card.c:341-350, "assuming v1").
        for protocol in [0x01, 0x10, 0x21, 0xff] {
            let topology = parse_audio_control_topology(
                fake_dac::INTERFACE,
                protocol,
                &uac1(pins_at_6(0x07, &[USB_IT])),
            )
            .expect("parse")
            .expect("a topology");
            assert_eq!(
                topology.protocol,
                AudioControlProtocol::Uac1,
                "{protocol:#x}"
            );
            assert_found_through(protocol, &uac1(pins_at_6(0x07, &[USB_IT])), "unknown AC");
        }
    }

    #[test]
    fn uac1_processing_and_extension_units_are_walked_through() {
        assert_found_through(0x00, &uac1(pins_at_6(0x07, &[USB_IT])), "UAC1 processing");
        assert_found_through(0x00, &uac1(pins_at_6(0x08, &[USB_IT])), "UAC1 extension");
    }

    #[test]
    fn uac2_effect_processing_and_extension_units_are_walked_through() {
        assert_found_through(0x20, &uac2(effect(0x07, USB_IT)), "UAC2 effect");
        assert_found_through(0x20, &uac2(pins_at_6(0x08, &[USB_IT])), "UAC2 processing");
        assert_found_through(0x20, &uac2(pins_at_6(0x09, &[USB_IT])), "UAC2 extension");
    }

    #[test]
    fn full_adc3_mixer_selector_and_other_units_are_walked_through() {
        // CAP-U1: IT -> Mixer -> FU -> OT (sidetone shape), and the others.
        assert_found_through(0x30, &uac3(pins_at_4(0x05, &[USB_IT, 7])), "UAC3 mixer");
        assert_found_through(0x30, &uac3(pins_at_4(0x06, &[USB_IT])), "UAC3 selector");
        assert_found_through(0x30, &uac3(effect(0x08, USB_IT)), "UAC3 effect");
        assert_found_through(0x30, &uac3(pins_at_6(0x09, &[USB_IT])), "UAC3 processing");
        assert_found_through(0x30, &uac3(pins_at_6(0x0a, &[USB_IT])), "UAC3 extension");
    }

    #[test]
    fn a_selector_passes_every_input_without_reading_which_is_selected() {
        // Input 1 is another terminal (say an analog input), input 2 the USB IT.
        for protocol_code in [0x00, 0x20] {
            let via = pins_at_4(0x05, &[7, USB_IT]);
            let extra = if protocol_code == 0 {
                uac1(via)
            } else {
                uac2(via)
            };
            assert_found_through(protocol_code, &extra, "multi-input selector");
        }
        // Selector Control requests use selector 0x01 on the selector's own ID;
        // none is sent.
        let topology = parse_audio_control_topology(0, 0x20, &uac2(pins_at_4(0x05, &[7, 1])))
            .unwrap()
            .unwrap();
        let dac = registered(&[FU], 0);
        discover_and_adopt(&dac, &fake_dac::device(), &topology, 2);
        assert!(dac.dac.lock().unwrap().requests_to(VIA).is_empty());
    }

    /// A truncated unit adds no path, and (VOL-11) because it feeds an output
    /// through inputs nothing could read, the route is refused outright: the
    /// descriptors cause it, so it names no unit set.
    #[test]
    fn a_truncated_pass_through_unit_adds_no_path() {
        // bNrInPins says 3, but only one source byte follows.
        let truncated = cs(&[0x08, VIA, 0x01, 0x00, 3, USB_IT]);
        let topology = parse_audio_control_topology(0, 0x20, &uac2(truncated))
            .expect("a truncated unit does not fail the parse")
            .unwrap();
        assert_eq!(topology.invalid_units, vec![VIA]);
        let dac = registered(&[FU], 0);
        dac.configure(crate::config::DacConfig::default());
        {
            let _hold = HARDWARE_VOLUME_MUTEX.lock();
            let discovered = discover_hardware_volume_control_for_terminal(
                &fake_dac::device(),
                &topology,
                USB_IT,
            );
            assert_eq!(discovered.expect_err("refused").unit_set, None);
        }
        assert!(!has_hardware_volume());
        assert!(dac.dac.lock().unwrap().requests_to(FU).is_empty());
    }

    /// IT -> FU 5 -> Mixer 3, IT -> Mixer 3, Mixer 3 -> FU 6 -> OT 2.
    fn merge() -> AudioControlTopology {
        let mut merge = topology(
            AudioControlProtocol::Uac2,
            &[
                (UNIT, USB_IT, &[UAC2_MUTE_VOLUME]),
                (6, VIA, &[UAC2_MUTE_VOLUME]),
            ],
            &[(OT, 6, 0x0301)],
        );
        merge.sources.push((VIA, vec![UNIT, USB_IT]));
        merge
    }

    fn sets_to(dac: &fake_dac::Registered, unit: u8) -> Vec<fake_dac::FakeRequest> {
        dac.dac
            .lock()
            .unwrap()
            .requests_to(unit)
            .into_iter()
            .filter(|request| request.is_set())
            .collect()
    }

    #[test]
    fn where_paths_merge_one_unit_per_path_keeps_the_unit_behind_the_merge() {
        // FU 6 is on both paths; FU 5 only on one, in series in front of FU 6.
        let dac = registered(&[6], 0);
        discover_and_adopt(&dac, &fake_dac::device(), &merge(), 2);
        assert!(has_hardware_volume());
        let route = crate::transport::api::volume_route_signature().unwrap();
        let units: Vec<u8> = route.units().iter().map(|u| u.feature_unit_id).collect();
        assert_eq!(units, vec![6], "exactly one unit on each path");
        assert_eq!(route.unit_set().unit_ids, vec![6]);
        assert_eq!(dac.dac.lock().unwrap().units[&6].volume[0], -40 * DB);
        assert!(
            sets_to(&dac, UNIT).is_empty(),
            "the unit in front of the merge is never written"
        );
        write_volume_db(-20.0).unwrap();
        write_mute(true).unwrap();
        assert!(sets_to(&dac, UNIT).is_empty());
        assert_eq!(dac.dac.lock().unwrap().volume[0], 0);
    }

    #[test]
    fn a_merge_with_no_one_unit_per_path_set_is_refused() {
        // FU 5 also feeds OT 8 directly: FU 5 is the only unit of IT->FU5->OT8,
        // FU 6 the only unit of IT->Mixer->FU6->OT2, and IT->FU5->Mixer->FU6->OT2
        // holds both.
        let mut topology = merge();
        topology.sources.push((8, vec![UNIT]));
        topology.output_terminals.push(OutputTerminal {
            b_terminal_id: 8,
            w_terminal_type: 0x0302,
            b_assoc_terminal: 0,
            b_source_id: UNIT,
            i_terminal: 0,
        });
        let dac = registered(&[6], 0);
        dac.configure(crate::config::DacConfig::default());
        let _hold = HARDWARE_VOLUME_MUTEX.lock();
        let discovered =
            discover_hardware_volume_control_for_terminal(&fake_dac::device(), &topology, USB_IT);
        let error = discovered.expect_err("refused");
        assert!(error.message.contains("exactly one"), "{}", error.message);
        settle_discovered_volume_route(&fake_dac::device(), Err(error));
        drop(_hold);
        assert!(!has_hardware_volume());
        assert!(sets_to(&dac, UNIT).is_empty() && sets_to(&dac, 6).is_empty());
        assert_eq!(
            ensure_volume_if_required(true),
            Err(crate::Error::VolumeUnavailable)
        );
    }

    #[test]
    fn the_fan_out_and_series_shapes_are_unchanged_by_the_merge_rule() {
        // Series: IT -> FU 5 -> FU 6 -> OT: FU 5 only.
        let series = topology(
            AudioControlProtocol::Uac2,
            &[
                (UNIT, USB_IT, &[UAC2_MUTE_VOLUME]),
                (6, UNIT, &[UAC2_MUTE_VOLUME]),
            ],
            &[(OT, 6, 0x0301)],
        );
        let units = volume_unit_candidates(&fake_dac::device(), &series, USB_IT);
        assert_eq!(
            units.iter().map(|u| u.b_unit_id).collect::<Vec<_>>(),
            vec![UNIT]
        );
        // Fan-out: both, in walk order.
        let fan_out = topology(
            AudioControlProtocol::Uac2,
            &[
                (UNIT, USB_IT, &[UAC2_MUTE_VOLUME]),
                (6, USB_IT, &[UAC2_MUTE_VOLUME]),
            ],
            &[(10, UNIT, 0x0302), (11, 6, 0x0301)],
        );
        let units = volume_unit_candidates(&fake_dac::device(), &fan_out, USB_IT);
        assert_eq!(
            units.iter().map(|u| u.b_unit_id).collect::<Vec<_>>(),
            vec![6, UNIT]
        );
    }
}

/// VOL-7: a Feature Unit whose range cannot be read or used no longer ends the
/// search; the next unit on its path is tried, and a path left with no unit
/// that was lowered and verified leaves the route uncontrolled.
#[cfg(test)]
mod volume_degraded_discovery_tests {
    use super::fake_dac::{self, Registered, UNIT};
    use super::volume_topology_fixtures::*;
    use super::*;

    const DB: i16 = 256;
    /// A unit no fake answers: every request to it fails, as a STALL would.
    const BROKEN: u8 = 7;

    fn discover(
        dac: &Registered,
        topology: &AudioControlTopology,
        config: crate::config::DacConfig,
    ) -> Result<Option<HardwareVolumeRoute>, VolumeDiscoveryError> {
        dac.configure(config);
        let _hold = HARDWARE_VOLUME_MUTEX.lock();
        let discovered =
            discover_hardware_volume_control_for_terminal(&fake_dac::device(), topology, USB_IT);
        settle_discovered_volume_route(&fake_dac::device(), discovered.clone());
        discovered
    }

    fn sets_to(dac: &Registered, unit: u8) -> usize {
        dac.dac
            .lock()
            .unwrap()
            .requests_to(unit)
            .iter()
            .filter(|request| request.is_set())
            .count()
    }

    #[test]
    fn a_uac1_get_res_failure_falls_back_to_resolution_1() {
        let unit = topology(
            AudioControlProtocol::Uac1,
            &[(UNIT + 1, USB_IT, &[UAC1_MUTE_VOLUME])],
            &[(2, UNIT + 1, 0x0301)],
        );
        let dac = registered(&[UNIT + 1], 0);
        dac.dac
            .lock()
            .unwrap()
            .units
            .get_mut(&(UNIT + 1))
            .unwrap()
            .fail_get_res = true;
        discover_and_adopt(&dac, &fake_dac::device(), &unit, 2);
        assert!(has_hardware_volume(), "mixer.c:462-465: res = 1");
        let route = crate::transport::api::volume_route_signature().unwrap();
        assert_eq!(route.primary().ranges[0].resolution, 1);
        assert_eq!(route.primary().ranges[0].min, -80 * DB);
        assert_eq!(
            dac.dac.lock().unwrap().units[&(UNIT + 1)].volume_writes,
            vec![(0, -40 * DB)]
        );
    }

    #[test]
    fn a_broken_unit_hands_its_path_to_the_unit_behind_it() {
        // IT -> FU 7 (every request fails) -> FU 5 -> OT.
        let series = topology(
            AudioControlProtocol::Uac2,
            &[
                (BROKEN, USB_IT, &[UAC2_MUTE_VOLUME]),
                (UNIT, BROKEN, &[UAC2_MUTE_VOLUME]),
            ],
            &[(2, UNIT, 0x0301)],
        );
        let dac = registered(&[], 0);
        let route = discover(&dac, &series, Default::default())
            .expect("a broken unit does not abort the search")
            .expect("FU 5 is the route");
        assert_eq!(route.primary().feature_unit_id, UNIT);
        adopt_volume_control(&fake_dac::device(), Some(route));
        assert!(has_hardware_volume());
        assert_eq!(dac.dac.lock().unwrap().volume[0], -40 * DB);
        assert_eq!(sets_to(&dac, BROKEN), 0);
    }

    #[test]
    fn a_branch_whose_only_unit_failed_leaves_the_route_uncontrolled() {
        // Task 3 concern 2. IT -> FU 5 -> OT hp, IT -> FU 7 (fails) -> OT spk:
        // the speaker branch would play at its own level while FU 5 was
        // reported lowered. That holds under IGNORE_CTL_ERROR too.
        let fan_out = topology(
            AudioControlProtocol::Uac2,
            &[
                (UNIT, USB_IT, &[UAC2_MUTE_VOLUME]),
                (BROKEN, USB_IT, &[UAC2_MUTE_VOLUME]),
            ],
            &[(10, UNIT, 0x0302), (11, BROKEN, 0x0301)],
        );
        let ignore_errors = crate::config::DacConfig {
            quirks: vec![crate::config::QuirkOverride {
                vendor_id: 0x1234,
                product_id: 0x5678,
                name_contains: None,
                quirks: vec![crate::Quirk::IgnoreOptionalControlErrors],
            }],
            ..Default::default()
        };
        for config in [ignore_errors, crate::config::DacConfig::default()] {
            let dac = registered(&[], 0);
            let error = discover(&dac, &fan_out, config).expect_err("not controlled");
            assert!(
                error.message.contains("feature unit 7"),
                "{}",
                error.message
            );
            assert!(error.unit_set.is_some(), "the units are named (VOL-3)");
            assert!(!has_hardware_volume());
            assert_eq!(
                ensure_volume_if_required(true),
                Err(crate::Error::VolumeUnavailable)
            );
            assert_eq!(sets_to(&dac, UNIT), 0, "nothing is written");
        }
    }

    #[test]
    fn a_unit_whose_range_is_reversed_is_not_used() {
        let series = topology(
            AudioControlProtocol::Uac2,
            &[
                (6, USB_IT, &[UAC2_MUTE_VOLUME]),
                (UNIT, 6, &[UAC2_MUTE_VOLUME]),
            ],
            &[(2, UNIT, 0x0301)],
        );
        let dac = registered(&[6], 0);
        dac.dac.lock().unwrap().units.get_mut(&6).unwrap().range = RawRange {
            min: 0,
            max: -80 * DB,
            resolution: DB,
        };
        let route = discover(&dac, &series, Default::default())
            .unwrap()
            .unwrap();
        assert_eq!(route.primary().feature_unit_id, UNIT);
        assert_eq!(sets_to(&dac, 6), 0);
    }

    fn per_channel() -> AudioControlTopology {
        // No master volume: left and right are set one by one.
        topology(
            AudioControlProtocol::Uac2,
            &[(6, USB_IT, &[0b0011, 0b1100, 0b1100])],
            &[(2, 6, 0x0301)],
        )
    }

    fn with_channel_range(right: RawRange) -> Registered {
        let dac = registered(&[6], 0);
        dac.dac
            .lock()
            .unwrap()
            .units
            .get_mut(&6)
            .unwrap()
            .channel_ranges = vec![(2, right)];
        dac
    }

    #[test]
    fn differing_channel_ranges_use_the_range_both_share() {
        let dac = with_channel_range(RawRange {
            min: -60 * DB,
            max: 6 * DB,
            resolution: DB,
        });
        let route = discover(&dac, &per_channel(), Default::default())
            .expect("not refused")
            .unwrap();
        assert_eq!(
            route.primary().ranges,
            vec![RawRange {
                min: -60 * DB,
                max: 0,
                resolution: DB
            }]
        );
        adopt_volume_control(&fake_dac::device(), Some(route));
        assert!(has_hardware_volume());
        let unit = dac.dac.lock().unwrap().units[&6].clone();
        assert_eq!(unit.volume_writes, vec![(1, -40 * DB), (2, -40 * DB)]);
        // The slider never leaves what both channels take.
        assert_eq!(
            crate::transport::api::volume_route_signature()
                .unwrap()
                .primary()
                .min_volume_raw,
            -60 * DB
        );
        write_volume_fraction(0.0).unwrap();
        assert_eq!(dac.dac.lock().unwrap().units[&6].volume[1..], [-60 * DB; 2]);
    }

    #[test]
    fn channel_ranges_with_no_common_lattice_make_the_unit_unusable() {
        // Steps of 1 dB on the left, 0.5 dB on the right.
        let dac = with_channel_range(RawRange {
            min: -80 * DB,
            max: 0,
            resolution: DB / 2,
        });
        let error = discover(&dac, &per_channel(), Default::default()).expect_err("refused");
        assert!(
            error.message.contains("no common lattice"),
            "{}",
            error.message
        );
        assert!(!has_hardware_volume());
        assert_eq!(sets_to(&dac, 6), 0);
        drop(dac);

        // The next unit on the path is used instead.
        let mut series = per_channel();
        series.feature_units.push(FeatureUnit {
            b_unit_id: UNIT,
            b_source_id: 6,
            b_control_size: 4,
            bma_controls: vec![UAC2_MUTE_VOLUME],
        });
        series.sources.push((UNIT, vec![6]));
        series.output_terminals[0].b_source_id = UNIT;
        series.sources.retain(|(id, _)| *id != 2);
        series.sources.push((2, vec![UNIT]));
        let dac = with_channel_range(RawRange {
            min: -80 * DB,
            max: 0,
            resolution: DB / 2,
        });
        let route = discover(&dac, &series, Default::default())
            .unwrap()
            .unwrap();
        assert_eq!(route.primary().feature_unit_id, UNIT);
    }
}

/// VOL-5: a read-back is accepted when it equals the write or lies at most one
/// device step below it (UAC1 §5.2.2.4.3.2 lets a DAC round; a DAC whose RES is
/// finer than its real step clips down, ALSA mixer.c:1366-1371), never when it
/// is louder; the level reported is the one read back.
#[cfg(test)]
mod volume_readback_tolerance_tests {
    use super::fake_dac::{self, Registered, UNIT};
    use super::volume_topology_fixtures::*;
    use super::*;

    const DB: i16 = 256;

    fn one_unit() -> AudioControlTopology {
        topology(
            AudioControlProtocol::Uac2,
            &[(UNIT, USB_IT, &[UAC2_MUTE_VOLUME])],
            &[(2, UNIT, 0x0301)],
        )
    }

    /// A DAC advertising `resolution`, whose level starts at 0 dB.
    fn dac_with(resolution: i16) -> Registered {
        let dac = registered(&[], 0);
        dac.dac.lock().unwrap().range = Some(RawRange {
            min: -80 * DB,
            max: 0,
            resolution,
        });
        dac
    }

    fn open_with(dac: &Registered, startup: crate::config::StartupVolume) {
        dac.configure(crate::config::DacConfig {
            startup_volume: startup,
            ..Default::default()
        });
        let _hold = HARDWARE_VOLUME_MUTEX.lock();
        let route =
            discover_hardware_volume_control_for_terminal(&fake_dac::device(), &one_unit(), USB_IT)
                .unwrap();
        adopt_volume_control(&fake_dac::device(), route);
    }

    fn level(dac: &Registered) -> i16 {
        dac.dac.lock().unwrap().volume[0]
    }

    #[test]
    fn a_dac_that_steps_coarser_than_its_res_is_verified_at_the_level_it_took() {
        // RES 1/256 dB advertised, 1 dB applied: writes clip down to a whole dB.
        let dac = dac_with(1);
        dac.dac.lock().unwrap().applies_step = Some(DB);
        open_with(&dac, crate::config::StartupVolume::Keep);
        assert!(has_hardware_volume());
        // -20.3 dB is raw -5197; the DAC takes -21 dB.
        let state = write_volume_db(-20.3).expect("accepted");
        assert_eq!(level(&dac), -21 * DB);
        assert_eq!(state.db, -21.0, "the reported level is the read-back");
        assert_eq!(cached_volume_state().unwrap().db, -21.0);
    }

    #[test]
    fn one_device_step_below_is_accepted_two_or_louder_are_not() {
        let dac = dac_with(DB);
        open_with(&dac, crate::config::StartupVolume::Keep);
        dac.dac.lock().unwrap().readback_offset = -DB;
        let state = write_volume_db(-20.0).expect("one step below");
        assert_eq!(state.db, -21.0);

        dac.dac.lock().unwrap().readback_offset = -2 * DB;
        assert!(write_volume_db(-10.0).is_err(), "two steps below");

        dac.dac.lock().unwrap().readback_offset = 1;
        let error = write_volume_db(-30.0).expect_err("louder than the write");
        assert!(error.contains("verification failed"), "{error}");
    }

    #[test]
    fn the_start_up_cut_is_verified_at_the_quieter_level_the_dac_took() {
        let dac = dac_with(1);
        dac.dac.lock().unwrap().applies_step = Some(DB);
        // -40.3 dB is raw -10317 on the advertised lattice; the DAC takes -41 dB.
        open_with(
            &dac,
            crate::config::StartupVolume::Attenuate { max_db: -40.3 },
        );
        assert!(has_hardware_volume(), "the cut happened and was read back");
        assert_eq!(level(&dac), -41 * DB);
        let report = startup_report().unwrap();
        assert!(report.attenuated);
        assert_eq!(
            report.applied_db,
            vec![-41.0],
            "the read-back, not the target"
        );
        assert!(!report.clamped_to_minimum);
    }

    #[test]
    fn a_start_up_cut_that_reads_back_louder_than_asked_is_not_a_cut() {
        let dac = dac_with(DB);
        dac.dac.lock().unwrap().readback_offset = DB;
        open_with(&dac, crate::config::StartupVolume::default());
        assert!(!has_hardware_volume(), "-39 dB is not the -40 dB asked");
        assert_eq!(
            ensure_volume_if_required(true),
            Err(crate::Error::VolumeUnavailable)
        );
    }
}

/// VOL-6: ALSA's per-device volume range and dB corrections, exact to the
/// VID:PID (and unit) ALSA names, at the tier each row needs.
#[cfg(test)]
mod volume_correction_tests {
    use super::fake_dac::Registered;
    use super::volume_topology_fixtures::*;
    use super::*;
    use crate::quirk::QuirkPolicy::{SourceBacked, VerifiedOnly};

    const DB: i16 = 256;

    fn range(min: i16, max: i16, resolution: i16) -> RawRange {
        RawRange {
            min,
            max,
            resolution,
        }
    }

    /// Opens `vid:pid` with one Feature Unit `unit` reporting `reported`, at
    /// raw level `start`, under `policy` and the default start-up step.
    fn open(
        (vid, pid): (u16, u16),
        unit: u8,
        reported: RawRange,
        start: i16,
        policy: crate::quirk::QuirkPolicy,
        manufacturer: Option<&str>,
    ) -> Registered {
        let dac = registered(&[unit], start);
        dac.dac.lock().unwrap().units.get_mut(&unit).unwrap().range = reported;
        let mut info = crate::capabilities::DeviceInfo::new(vid, pid, "test DAC");
        if let Some(name) = manufacturer {
            info = info.with_manufacturer_name(name);
        }
        crate::settings::install(crate::settings::Settings::for_device(
            crate::config::DacConfig {
                quirk_policy: policy,
                ..Default::default()
            },
            &info,
        ));
        let topology = topology(
            AudioControlProtocol::Uac2,
            &[(unit, USB_IT, &[UAC2_MUTE_VOLUME])],
            &[(20, unit, 0x0301)],
        );
        let device = device_with_id(vid, pid);
        let _hold = HARDWARE_VOLUME_MUTEX.lock();
        let route = discover_hardware_volume_control_for_terminal(&device, &topology, USB_IT)
            .expect("discovery");
        adopt_volume_control(&device, route);
        dac
    }

    fn writes(dac: &Registered, unit: u8) -> Vec<(u16, i16)> {
        dac.dac.lock().unwrap().units[&unit].volume_writes.clone()
    }

    fn primary() -> HardwareVolumeControl {
        crate::transport::api::volume_route_signature()
            .unwrap()
            .primary()
            .clone()
    }

    #[test]
    fn ess_asus_dac_range_is_scaled_down_under_source_backed_only() {
        // mixer.c:1256-1263: min >>= 8, max = 0, res = 1.
        let reported = range(-100 * DB, 4 * DB, DB);
        let dac = open((0x0495, 0x3042), 3, reported, 0, SourceBacked, None);
        assert_eq!(primary().ranges, vec![range(-100, 0, 1)]);
        assert_eq!(
            writes(&dac, 3),
            vec![(0, -100)],
            "the start-up step goes to its minimum"
        );
        let report = startup_report().unwrap();
        assert!(report.clamped_to_minimum && report.attenuated);
        drop(dac);
        // VerifiedOnly: the range as reported, as before.
        let dac = open((0x0495, 0x3042), 3, reported, 0, VerifiedOnly, None);
        assert_eq!(primary().ranges, vec![reported]);
        assert_eq!(writes(&dac, 3), vec![(0, -40 * DB)]);
        drop(dac);
        // Another product keeps its range under SourceBacked too.
        let _dac = open((0x0495, 0x3043), 3, reported, 0, SourceBacked, None);
        assert_eq!(primary().ranges, vec![reported]);
    }

    #[test]
    fn m_audio_fast_track_c400_c600_playback_range_is_replaced_under_source_backed_only() {
        // mixer.c:1165-1190: every "Playback Volume" of the C400 (0763:2030)
        // and C600 (0763:2031) gets "cval->min = 0xb5fb; cval->max = 0xfcfe;
        // cval->res = 0x0073;", -74.0 dB to -3.0 dB in steps of 115/256 dB.
        let reported = range(-127 * DB, 0, DB);
        let corrected = range(0xb5fb_u16 as i16, 0xfcfe_u16 as i16, 0x0073);
        for id in [(0x0763, 0x2030), (0x0763, 0x2031)] {
            let dac = open(id, 3, reported, 0, SourceBacked, None);
            assert_eq!(primary().ranges, vec![corrected], "{id:04x?}");
            // -40 dB rounded down on the corrected lattice:
            // -18949 + 115 * floor((-10240 + 18949) / 115) = -10324.
            assert_eq!(writes(&dac, 3), vec![(0, -10324)], "{id:04x?}");
            assert!(startup_report().unwrap().attenuated);
            drop(dac);
            let dac = open(id, 3, reported, 0, VerifiedOnly, None);
            assert_eq!(primary().ranges, vec![reported], "{id:04x?}");
            assert_eq!(writes(&dac, 3), vec![(0, -40 * DB)]);
            drop(dac);
        }
        // Exact IDs: the Fast Track Ultra (0763:2080) is another row.
        let _dac = open((0x0763, 0x2032), 3, reported, 0, SourceBacked, None);
        assert_eq!(primary().ranges, vec![reported]);
    }

    #[test]
    fn mute_under_it_minimums_are_raised_under_source_backed_only() {
        let reported = range(-127 * DB, 0, DB);
        for (id, min) in [
            ((0x3302, 0x12db), -14208), // MOONDROP Quark2, mixer.c:1274-1280
            ((0x12d1, 0x3a07), -11264), // Huawei CM-Q3, mixer.c:1281-1287
            ((0x31b2, 0x0111), -10880), // MOONDROP JU Jiu, mixer.c:1288-1294
            ((0x0d8c, 0x0103), -256),   // CM102-A+/102S+, mixer.c:1213-1219
        ] {
            let dac = open(id, 3, reported, 0, SourceBacked, None);
            assert_eq!(primary().ranges, vec![range(min, 0, DB)], "{id:x?}");
            assert_eq!(
                hardware_volume_range().unwrap().min_db,
                f64::from(min) / 256.0
            );
            write_volume_fraction(0.0).unwrap();
            assert_eq!(dac.dac.lock().unwrap().units[&3].volume[0], min, "{id:x?}");
            drop(dac);
            let dac = open(id, 3, reported, 0, VerifiedOnly, None);
            assert_eq!(primary().ranges, vec![reported], "{id:x?}");
            write_volume_fraction(0.0).unwrap();
            assert_eq!(dac.dac.lock().unwrap().units[&3].volume[0], -127 * DB);
        }
    }

    #[test]
    fn a_level_below_a_raised_minimum_is_still_read() {
        // Quark2 at -60 dB, below the -55.5 dB ALSA calls mute: the start-up
        // step leaves it, and the level reads back as the DAC's own.
        let dac = open(
            (0x3302, 0x12db),
            3,
            range(-127 * DB, 0, DB),
            -60 * DB,
            SourceBacked,
            None,
        );
        assert!(has_hardware_volume());
        assert!(writes(&dac, 3).is_empty(), "nothing is raised");
        assert_eq!(cached_volume_state().unwrap().db, -60.0);
    }

    #[test]
    fn cm102_start_up_goes_to_its_raised_minimum_and_says_so() {
        // Its corrected range ends at -1 dB, above the -40 dB ceiling.
        let dac = open(
            (0x0d8c, 0x0103),
            3,
            range(-127 * DB, 0, DB),
            0,
            SourceBacked,
            None,
        );
        assert_eq!(writes(&dac, 3), vec![(0, -256)]);
        let report = startup_report().unwrap();
        assert!(report.clamped_to_minimum);
        assert_eq!(report.applied_db, vec![-1.0]);
    }

    #[test]
    fn uda1321_maximum_is_lowered_only_for_the_minimum_alsa_names() {
        // mixer.c:1229-1244: "cval->min == -15616" -> max = -256.
        for id in [
            (0x0471, 0x0101),
            (0x0471, 0x0104),
            (0x0471, 0x0105),
            (0x0672, 0x1041),
        ] {
            let dac = open(id, 3, range(-15616, 0, DB), 0, SourceBacked, None);
            assert_eq!(primary().ranges, vec![range(-15616, -256, DB)], "{id:x?}");
            write_volume_fraction(1.0).unwrap();
            assert_eq!(dac.dac.lock().unwrap().units[&3].volume[0], -256);
        }
        let _dac = open(
            (0x0471, 0x0101),
            3,
            range(-15360, 0, DB),
            0,
            SourceBacked,
            None,
        );
        assert_eq!(primary().ranges, vec![range(-15360, 0, DB)]);
    }

    #[test]
    fn ms_lifechat_lx3000_steps_are_192() {
        // mixer.c:1221-1227: res = 192.
        let dac = open(
            (0x045e, 0x070f),
            3,
            range(-48 * DB, 0, DB),
            0,
            SourceBacked,
            None,
        );
        assert_eq!(primary().ranges, vec![range(-48 * DB, 0, 192)]);
        // -40 dB on steps of 192 from -48 dB: -48 dB + 10 * 192.
        assert_eq!(writes(&dac, 3), vec![(0, -48 * DB + 1920)]);
    }

    #[test]
    fn dragonfly_fu_7_uses_the_measured_db_table() {
        // mixer_quirks.c:4654-4686: raw 0..50, -53 dB .. 0 dB in ten segments.
        let dac = open((0x21b4, 0x0081), 7, range(0, 50, 1), 50, SourceBacked, None);
        // The loudest raw at or below -40 dB is 5 (-41.60 dB); 6 is -38.84 dB.
        assert_eq!(writes(&dac, 7), vec![(0, 5)]);
        let report = startup_report().unwrap();
        assert!((report.applied_db[0] + 41.6).abs() < 1e-9);
        assert!(!report.clamped_to_minimum);
        let range_db = hardware_volume_range().unwrap();
        assert_eq!((range_db.min_db, range_db.max_db), (-53.0, 0.0));
        let state = write_volume_db(-20.0).unwrap();
        assert!(state.db <= -20.0, "never louder than asked: {}", state.db);
        assert_eq!(dac.dac.lock().unwrap().units[&7].volume[0], 19);
        drop(dac);
        // VerifiedOnly: 0..50 read as 1/256 dB, so the step clamps to raw 0.
        let dac = open((0x21b4, 0x0081), 7, range(0, 50, 1), 50, VerifiedOnly, None);
        assert_eq!(writes(&dac, 7), vec![(0, 0)]);
        assert!(startup_report().unwrap().clamped_to_minimum);
        drop(dac);
        // Another unit of the DragonFly has no table.
        let _dac = open((0x21b4, 0x0081), 8, range(0, 50, 1), 50, SourceBacked, None);
        assert_eq!(primary().curve_override, None);
    }

    #[test]
    fn mv_silicon_0_4096_1_is_linear_volume() {
        // mixer_quirks.c:4689-4705, 4783-4785: longname "MV-SILICON".
        let reported = range(0, 4096, 1);
        let dac = open(
            (0x1234, 0x5678),
            3,
            reported,
            4096,
            SourceBacked,
            Some("MV-SILICON"),
        );
        // -40 dB is 1 % amplitude: 40.96 of 4096, rounded down.
        assert_eq!(writes(&dac, 3), vec![(0, 40)]);
        assert!(!startup_report().unwrap().clamped_to_minimum);
        drop(dac);
        // Another manufacturer, or another range, is left alone.
        let dac = open(
            (0x1234, 0x5678),
            3,
            reported,
            4096,
            SourceBacked,
            Some("Other"),
        );
        assert_eq!(writes(&dac, 3), vec![(0, 0)]);
        drop(dac);
        let _dac = open(
            (0x1234, 0x5678),
            3,
            range(0, 4096, 2),
            4096,
            SourceBacked,
            Some("MV-SILICON"),
        );
        assert_eq!(primary().curve_override, None);
    }

    #[test]
    fn bose_companion_5_db_map_needs_source_backed() {
        // mixer_maps.c:333-338: "the dB conversion factor is 16 instead of
        // 256": FU 3 spans -50.06 .. -0.06 dB.
        let reported = range(-801, -1, 1);
        let dac = open((0x05a7, 0x1020), 3, reported, -1, SourceBacked, None);
        assert_eq!(writes(&dac, 3), vec![(0, -641)]);
        let applied = startup_report().unwrap().applied_db[0];
        assert!((applied + 40.06).abs() < 1e-9, "{applied}");
        drop(dac);
        // VerifiedOnly: read as 1/256 dB, -40 dB is below the range.
        let dac = open((0x05a7, 0x1020), 3, reported, -1, VerifiedOnly, None);
        assert_eq!(writes(&dac, 3), vec![(0, -801)]);
    }

    #[test]
    fn sennheiser_pc8_db_map_applies_under_the_default_policy() {
        // mixer_maps.c:357-362: "the dB value is reported as -6 negative
        // maximum". On a -95..-6 dB report the map reads every value at least
        // as loud as raw / 256 does, so it only lowers what is written.
        let reported = range(-95 * DB, -6 * DB, DB);
        let dac = open((0x1395, 0x0025), 9, reported, -6 * DB, VerifiedOnly, None);
        // -40 dB on the map is step 51 of 87 (-40.56 dB), not raw -40 dB
        // (-10240, which the map puts at -36.3 dB).
        assert_eq!(writes(&dac, 9), vec![(0, -95 * DB + 51 * DB)]);
        let applied = startup_report().unwrap().applied_db[0];
        assert!(applied <= -40.0 && applied > -41.0, "{applied}");
        assert_eq!(hardware_volume_range().unwrap().max_db, 0.0);
    }

    #[test]
    fn capabilities_report_the_range_on_the_units_own_scale() {
        // Task 4 review, fix round 1: capabilities() and range() agree.
        let check = |what: &str, expected: (f64, f64, f64)| {
            SESSION_STATE.lock().as_mut().unwrap().capability_model =
                Some(CapabilityModel::default());
            let capabilities = crate::transport::api::capabilities().unwrap();
            let volume = capabilities.volume.unwrap();
            let range = hardware_volume_range().unwrap();
            assert_eq!(
                (volume.min_db, volume.max_db, volume.res_db),
                (range.min_db, range.max_db, range.res_db),
                "{what}"
            );
            assert_eq!(
                (volume.min_db, volume.max_db, volume.res_db),
                expected,
                "{what}"
            );
        };
        // Sennheiser PC 8 under the default policy: -95..-6 dB raw is the
        // -95..0 dB map.
        let dac = open(
            (0x1395, 0x0025),
            9,
            range(-95 * DB, -6 * DB, DB),
            -6 * DB,
            VerifiedOnly,
            None,
        );
        check("Sennheiser PC 8", (-95.0, 0.0, 0.0));
        drop(dac);
        // DragonFly FU 7 under SourceBacked: the table, -53..0 dB.
        let dac = open((0x21b4, 0x0081), 7, range(0, 50, 1), 50, SourceBacked, None);
        check("DragonFly", (-53.0, 0.0, 0.0));
        drop(dac);
        // An uncorrected unit: raw / 256, as before.
        let _dac = open(
            (0x1234, 0x5678),
            3,
            range(-80 * DB, 0, DB),
            0,
            VerifiedOnly,
            None,
        );
        check("plain", (-80.0, 0.0, 1.0));
    }

    #[test]
    fn the_other_db_maps_and_their_tiers() {
        use crate::quirk::{volume_correction, CorrectionTier};
        // Razer Barracuda X 2.4 FU 2 (mixer_maps.c:347-355): on its -16800..0
        // report the map is raw / 256 within rounding, never quieter.
        let razer =
            volume_correction(0x1532, 0x0552, 2, None, &[range(-16800, 0, 1)], false).unwrap();
        assert_eq!(razer.tier, CorrectionTier::Default);
        // Bose Revolve+ FU 2 and MS USB Link FU 9 mute their minimum: that
        // reports a quieter level than raw / 256, so SourceBacked.
        for (vid, pid, unit, min_db) in [(0x05a7, 0x40fa, 2, -82.83), (0x045e, 0x083c, 9, -32.25)] {
            let reported = [range(2, 129, 1)];
            let correction = volume_correction(vid, pid, unit, None, &reported, false).unwrap();
            assert_eq!(correction.tier, CorrectionTier::SourceBacked);
            let curve = correction.curve.unwrap();
            assert_eq!(curve.db(2, &reported), f64::NEG_INFINITY);
            assert!((curve.db(3, &reported) - (min_db + (-min_db) / 127.0)).abs() < 1e-9);
            assert_eq!(curve.db(129, &reported), 0.0);
        }
        // Exact to the unit and the device.
        assert!(volume_correction(0x05a7, 0x1020, 4, None, &[range(-801, -1, 1)], false).is_none());
        assert!(volume_correction(0x05a7, 0x1021, 3, None, &[range(-801, -1, 1)], false).is_none());
        // Bose Companion 5 fails the never-quieter test, so SourceBacked.
        let bose =
            volume_correction(0x05a7, 0x1020, 3, None, &[range(-801, -1, 1)], false).unwrap();
        assert_eq!(bose.tier, CorrectionTier::SourceBacked);
    }
}

/// Task 4 review, fix round 1: a path from the USB input that passes no chosen
/// unit and merges into an output a chosen unit feeds leaves that output
/// unlowered, so the route is not controlled.
#[cfg(test)]
mod volume_bypass_tests {
    use super::fake_dac::{self, UNIT};
    use super::volume_topology_fixtures::*;
    use super::*;

    const FU: u8 = 9;
    const VIA: u8 = 3;
    const OT: u8 = 2;

    fn cs(body: &[u8]) -> Vec<u8> {
        let mut descriptor = vec![(body.len() + 2) as u8, 0x24];
        descriptor.extend_from_slice(body);
        descriptor
    }

    /// IT -> FU 9 -> unit 3 (input 1), IT -> unit 3 (input 2), unit 3 -> OT.
    fn bypass(protocol_code: u8, via: Vec<u8>) -> Vec<u8> {
        match protocol_code {
            0x00 => [
                cs(&[0x01, 0x00, 0x01, 0, 0, 1, 1]),
                cs(&[0x02, USB_IT, 0x01, 0x01, 0, 2, 0x03, 0x00, 0, 0]),
                cs(&[0x06, FU, USB_IT, 1, 0x03, 0, 0, 0]),
                via,
                cs(&[0x03, OT, 0x01, 0x03, 0, VIA, 0]),
            ]
            .concat(),
            0x20 => {
                let mut fu = vec![0x06, FU, USB_IT, 0x0f, 0, 0, 0];
                fu.extend_from_slice(&[0; 9]);
                [
                    cs(&[0x02, USB_IT, 0x01, 0x01, 0, 0x29, 2, 0, 0, 0, 0, 0, 0, 0, 0]),
                    cs(&fu),
                    via,
                    cs(&[0x03, OT, 0x01, 0x03, 0, VIA, 0x29, 0, 0, 0]),
                ]
                .concat()
            }
            _ => {
                let mut fu = vec![0x07, FU, USB_IT, 0x0f, 0, 0, 0];
                fu.extend_from_slice(&[0; 10]);
                [
                    cs(&[
                        0x02, USB_IT, 0x01, 0x01, 0, 0x29, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0,
                    ]),
                    cs(&fu),
                    via,
                    cs(&[
                        0x03, OT, 0x01, 0x03, 0, VIA, 0x29, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
                    ]),
                ]
                .concat()
            }
        }
    }

    fn pins_at_4(subtype: u8) -> Vec<u8> {
        cs(&[subtype, VIA, 2, FU, USB_IT, 0, 0, 0, 0])
    }

    fn pins_at_6(subtype: u8) -> Vec<u8> {
        cs(&[subtype, VIA, 0x01, 0x00, 2, FU, USB_IT, 0, 0, 0, 0, 0])
    }

    fn assert_refused(protocol_code: u8, via: Vec<u8>, what: &str) {
        let topology = parse_audio_control_topology(
            fake_dac::INTERFACE,
            protocol_code,
            &bypass(protocol_code, via),
        )
        .unwrap()
        .unwrap();
        let dac = registered(&[FU], 0);
        dac.configure(crate::config::DacConfig::default());
        let _hold = HARDWARE_VOLUME_MUTEX.lock();
        let discovered =
            discover_hardware_volume_control_for_terminal(&fake_dac::device(), &topology, USB_IT);
        let error = discovered.clone().expect_err(what);
        assert!(
            error.message.contains("no volume unit"),
            "{what}: {}",
            error.message
        );
        assert!(
            error.unit_set.is_none(),
            "{what}: a structural refusal never keeps an earlier route"
        );
        settle_discovered_volume_route(&fake_dac::device(), discovered);
        drop(_hold);
        assert!(!has_hardware_volume(), "{what}");
        assert_eq!(
            ensure_volume_if_required(true),
            Err(crate::Error::VolumeUnavailable),
            "{what}"
        );
        assert!(
            dac.dac.lock().unwrap().units[&FU].volume_writes.is_empty(),
            "{what}: no cut is reported or written"
        );
    }

    #[test]
    fn a_selector_with_a_bare_usb_input_is_not_controlled() {
        // The reviewer's probe: route {5} was reported attenuated -40 dB.
        let mut probe = topology(
            AudioControlProtocol::Uac2,
            &[(UNIT, USB_IT, &[UAC2_MUTE_VOLUME])],
            &[(OT, VIA, 0x0301)],
        );
        probe.sources.push((VIA, vec![UNIT, USB_IT]));
        let dac = registered(&[], 0);
        dac.configure(crate::config::DacConfig::default());
        let _hold = HARDWARE_VOLUME_MUTEX.lock();
        let discovered =
            discover_hardware_volume_control_for_terminal(&fake_dac::device(), &probe, USB_IT);
        settle_discovered_volume_route(&fake_dac::device(), discovered);
        drop(_hold);
        assert!(!has_hardware_volume());
        assert!(startup_report().is_none());
        assert!(dac.dac.lock().unwrap().volume_writes.is_empty());
        drop(dac);
        assert_refused(0x00, pins_at_4(0x05), "UAC1 selector");
        assert_refused(0x20, pins_at_4(0x05), "UAC2 selector");
        assert_refused(0x30, pins_at_4(0x06), "UAC3 selector");
    }

    #[test]
    fn a_mixer_with_a_bare_usb_input_is_not_controlled() {
        assert_refused(0x00, pins_at_4(0x04), "UAC1 mixer");
        assert_refused(0x20, pins_at_4(0x04), "UAC2 mixer");
        assert_refused(0x30, pins_at_4(0x05), "UAC3 mixer");
    }

    #[test]
    fn a_multi_input_processing_or_extension_unit_with_a_bare_input_is_not_controlled() {
        assert_refused(0x00, pins_at_6(0x07), "UAC1 processing");
        assert_refused(0x00, pins_at_6(0x08), "UAC1 extension");
        assert_refused(0x20, pins_at_6(0x08), "UAC2 processing");
        assert_refused(0x20, pins_at_6(0x09), "UAC2 extension");
        assert_refused(0x30, pins_at_6(0x09), "UAC3 processing");
        assert_refused(0x30, pins_at_6(0x0a), "UAC3 extension");
    }

    #[test]
    fn a_separate_output_with_no_unit_is_still_accepted() {
        // IT -> FU 5 -> headphones; IT -> S/PDIF out (0x0605) with no unit.
        let separate = topology(
            AudioControlProtocol::Uac2,
            &[(UNIT, USB_IT, &[UAC2_MUTE_VOLUME])],
            &[(10, UNIT, 0x0302), (11, USB_IT, 0x0605)],
        );
        let dac = registered(&[], 0);
        discover_and_adopt(&dac, &fake_dac::device(), &separate, 2);
        assert!(has_hardware_volume());
        assert_eq!(dac.dac.lock().unwrap().volume[0], -40 * 256);
        // A mixer below a unit, fed from the unit only, is still covered.
        let mut covered = topology(
            AudioControlProtocol::Uac2,
            &[(UNIT, USB_IT, &[UAC2_MUTE_VOLUME])],
            &[(OT, VIA, 0x0301)],
        );
        covered.sources.push((VIA, vec![UNIT, 7]));
        drop(dac);
        let dac = registered(&[], 0);
        discover_and_adopt(&dac, &fake_dac::device(), &covered, 2);
        assert!(has_hardware_volume());
        // A line connector (0x0603) with no unit is not a listener terminal.
        let line = topology(
            AudioControlProtocol::Uac2,
            &[(UNIT, USB_IT, &[UAC2_MUTE_VOLUME])],
            &[(10, UNIT, 0x0302), (11, USB_IT, 0x0603)],
        );
        drop(dac);
        let dac = registered(&[], 0);
        discover_and_adopt(&dac, &fake_dac::device(), &line, 2);
        assert!(has_hardware_volume());
    }

    /// Final review ruling (hearing safety): an Output Terminal of type
    /// 0x0300-0x03FF produces "audible signals that are intended to be heard
    /// by the user" (uac2_termt20.txt:319-323 §2.3; uac1_termt10.txt:253-259).
    /// One that the USB input reaches with no unit plays at a level nothing
    /// lowered, so the route beside it is not controlled.
    #[test]
    fn a_separate_listener_output_with_no_unit_is_not_controlled() {
        for listener in [
            0x0300, 0x0301, 0x0302, 0x0303, 0x0304, 0x0305, 0x0306, 0x0307,
        ] {
            assert_bare_listener_output_refused(listener);
        }
        // A route whose only Output Terminal is the controlled one is unchanged.
        let only = topology(
            AudioControlProtocol::Uac2,
            &[(UNIT, USB_IT, &[UAC2_MUTE_VOLUME])],
            &[(10, UNIT, 0x0302)],
        );
        let dac = registered(&[], 0);
        discover_and_adopt(&dac, &fake_dac::device(), &only, 2);
        assert!(has_hardware_volume());
        assert_eq!(dac.dac.lock().unwrap().volume[0], -40 * 256);
    }

    /// Follow-up F2 (hearing safety): the bi-directional types play to the
    /// user's ear or room ("Hand-held", "Head-mounted bi-directional audio
    /// device", "hands-free audio device", uac2_termt20.txt:360-394 §2.4
    /// Table 2-4; uac1_termt10.txt:294-328), and so do the telephony terminals
    /// with a handset or telephone set (0x0502, 0x0503, uac2_termt20.txt:
    /// 411-418 §2.5 Table 2-5; uac1_termt10.txt:346-353). One the USB input reaches with no
    /// unit refuses the route as a speaker or headphone output does.
    #[test]
    fn a_separate_headset_handset_speakerphone_or_telephone_with_no_unit_is_not_controlled() {
        for listener in [
            0x0400, 0x0401, 0x0402, 0x0403, 0x0404, 0x0405, 0x0500, 0x0502, 0x0503,
        ] {
            assert_bare_listener_output_refused(listener);
        }
    }

    /// Follow-up F2: a phone line (0x0501, "an analog telephone line jack, an
    /// ISDN line, a proprietary PBX interface, or a wireless link",
    /// uac2_termt20.txt:407-409) and the embedded sinks (0x07xx, "connections
    /// to internal audio sources or sinks", :476-480) are lines, not listener
    /// transducers: a unit-free one beside the controlled output is accepted.
    #[test]
    fn a_separate_phone_line_or_embedded_sink_with_no_unit_is_still_accepted() {
        for line in [0x0501, 0x0701, 0x0702, 0x0711] {
            let separate = topology(
                AudioControlProtocol::Uac2,
                &[(UNIT, USB_IT, &[UAC2_MUTE_VOLUME])],
                &[(10, UNIT, 0x0402), (11, USB_IT, line)],
            );
            let dac = registered(&[], 0);
            discover_and_adopt(&dac, &fake_dac::device(), &separate, 2);
            assert!(has_hardware_volume(), "{line:#06x}");
            assert_eq!(dac.dac.lock().unwrap().volume[0], -40 * 256, "{line:#06x}");
        }
    }

    /// IT -> FU 5 -> line out; IT -> `listener` with no unit: the route is
    /// refused from the descriptors alone and nothing is written.
    fn assert_bare_listener_output_refused(listener: u16) {
        {
            // IT -> FU 5 -> line out; IT -> headphones (or speaker) with no unit.
            let separate = topology(
                AudioControlProtocol::Uac2,
                &[(UNIT, USB_IT, &[UAC2_MUTE_VOLUME])],
                &[(10, UNIT, 0x0603), (11, USB_IT, listener)],
            );
            let dac = registered(&[], 0);
            dac.configure(crate::config::DacConfig::default());
            let _hold = HARDWARE_VOLUME_MUTEX.lock();
            let discovered = discover_hardware_volume_control_for_terminal(
                &fake_dac::device(),
                &separate,
                USB_IT,
            );
            let error = discovered.clone().expect_err("a bare listener output");
            assert!(
                error.message.contains("no volume unit"),
                "{listener:#06x}: {}",
                error.message
            );
            assert!(error.unit_set.is_none(), "{listener:#06x}: structural");
            settle_discovered_volume_route(&fake_dac::device(), discovered);
            drop(_hold);
            assert!(!has_hardware_volume(), "{listener:#06x}");
            assert_eq!(
                ensure_volume_if_required(true),
                Err(crate::Error::VolumeUnavailable),
                "{listener:#06x}"
            );
            assert!(
                dac.dac.lock().unwrap().volume_writes.is_empty(),
                "{listener:#06x}: no cut is reported or written"
            );
        }
    }
}

/// Task 4 review, fix round 2: a refusal that the descriptors themselves cause
/// (a unit-free path merging into a controlled output, or no set with exactly
/// one unit per path) is not a transient failure, so it never keeps the route
/// an earlier stream installed on the same units.
#[cfg(test)]
mod volume_structural_refusal_tests {
    use super::fake_dac::{self, UNIT};
    use super::volume_topology_fixtures::*;
    use super::*;

    const IT_B: u8 = 12;

    fn discover(topology: &AudioControlTopology, terminal: u8) {
        let _hold = HARDWARE_VOLUME_MUTEX.lock();
        let discovered =
            discover_hardware_volume_control_for_terminal(&fake_dac::device(), topology, terminal);
        settle_discovered_volume_route(&fake_dac::device(), discovered);
    }

    fn assert_dropped(what: &str) {
        assert!(!has_hardware_volume(), "{what}: the earlier route is kept");
        assert_eq!(
            ensure_volume_if_required(true),
            Err(crate::Error::VolumeUnavailable),
            "{what}"
        );
    }

    #[test]
    fn a_bypass_on_another_terminal_drops_the_route_on_the_same_units() {
        // Mixer 4 <- [IT A, IT B] -> FU 9 -> Selector 3 <- [FU 9, IT B] -> OT 2.
        let mut topology = topology(
            AudioControlProtocol::Uac2,
            &[(9, 4, &[UAC2_MUTE_VOLUME])],
            &[(2, 3, 0x0301)],
        );
        topology.input_terminals.push(InputTerminal {
            b_terminal_id: IT_B,
            ..topology.input_terminals[0].clone()
        });
        topology.sources.push((4, vec![USB_IT, IT_B]));
        topology.sources.push((3, vec![9, IT_B]));
        let dac = registered(&[9], 0);
        dac.configure(crate::config::DacConfig::default());
        discover(&topology, USB_IT);
        assert!(has_hardware_volume(), "terminal A plays only through FU 9");
        assert_eq!(dac.dac.lock().unwrap().units[&9].volume[0], -40 * 256);
        // Terminal B also reaches Selector 3 directly: OT 2 can play unlowered.
        discover(&topology, IT_B);
        assert_dropped("bypass");
    }

    #[test]
    fn a_two_units_on_one_path_refusal_drops_the_route_on_the_same_units() {
        // Open found FU 5 and FU 6 as a fan-out; the stream's terminal resolves
        // to the same units in a shape with no one-unit-per-path set.
        let fan_out = topology(
            AudioControlProtocol::Uac2,
            &[
                (UNIT, USB_IT, &[UAC2_MUTE_VOLUME]),
                (6, USB_IT, &[UAC2_MUTE_VOLUME]),
            ],
            &[(10, UNIT, 0x0302), (11, 6, 0x0301)],
        );
        let mut conflict = topology(
            AudioControlProtocol::Uac2,
            &[
                (UNIT, USB_IT, &[UAC2_MUTE_VOLUME]),
                (6, 3, &[UAC2_MUTE_VOLUME]),
            ],
            &[(2, 6, 0x0301), (8, UNIT, 0x0302)],
        );
        conflict.sources.push((3, vec![UNIT, USB_IT]));
        let dac = registered(&[6], 0);
        dac.configure(crate::config::DacConfig::default());
        discover(&fan_out, USB_IT);
        assert!(has_hardware_volume());
        {
            let _hold = HARDWARE_VOLUME_MUTEX.lock();
            let error = discover_hardware_volume_control_for_terminal(
                &fake_dac::device(),
                &conflict,
                USB_IT,
            )
            .expect_err("no one-unit-per-path set");
            assert!(error.message.contains("exactly one"), "{}", error.message);
            assert_eq!(error.unit_set, None);
        }
        discover(&conflict, USB_IT);
        assert_dropped("two units on one path");
    }

    #[test]
    fn a_transient_failure_on_the_same_units_still_keeps_the_route() {
        // VOL-3 is unchanged for a failure that is not structural.
        let only = topology(
            AudioControlProtocol::Uac2,
            &[(UNIT, USB_IT, &[UAC2_MUTE_VOLUME])],
            &[(2, UNIT, 0x0301)],
        );
        let dac = registered(&[], 0);
        dac.configure(crate::config::DacConfig::default());
        discover(&only, USB_IT);
        dac.dac.lock().unwrap().unreachable = true;
        let discovered = {
            let _hold = HARDWARE_VOLUME_MUTEX.lock();
            discover_hardware_volume_control_for_terminal(&fake_dac::device(), &only, USB_IT)
        };
        assert!(discovered.is_err(), "{discovered:?}");
        discover(&only, USB_IT);
        dac.dac.lock().unwrap().unreachable = false;
        assert!(has_hardware_volume());
    }

    /// Round 3: the same refusals when a unit's RANGE read also fails, which
    /// used to hide the structural refusal behind a transfer failure.
    fn bypass_topology() -> AudioControlTopology {
        let mut topology = topology(
            AudioControlProtocol::Uac2,
            &[(9, 4, &[UAC2_MUTE_VOLUME])],
            &[(2, 3, 0x0301)],
        );
        topology.input_terminals.push(InputTerminal {
            b_terminal_id: IT_B,
            ..topology.input_terminals[0].clone()
        });
        topology.sources.push((4, vec![USB_IT, IT_B]));
        topology.sources.push((3, vec![9, IT_B]));
        topology
    }

    #[test]
    fn a_bypass_behind_a_failing_unit_still_drops_the_route() {
        let topology = bypass_topology();
        let dac = registered(&[9], 0);
        dac.configure(crate::config::DacConfig::default());
        discover(&topology, USB_IT);
        assert!(has_hardware_volume());
        // FU 9 now STALLs every request: on terminal B it fails, nothing is
        // chosen, and the bypass to OT 2 is only visible from the descriptors.
        dac.dac.lock().unwrap().units.remove(&9);
        {
            let _hold = HARDWARE_VOLUME_MUTEX.lock();
            let error =
                discover_hardware_volume_control_for_terminal(&fake_dac::device(), &topology, IT_B)
                    .expect_err("refused");
            assert_eq!(error.unit_set, None, "{}", error.message);
        }
        discover(&topology, IT_B);
        assert_dropped("bypass behind a failing unit");
    }

    #[test]
    fn a_two_units_on_one_path_refusal_behind_a_failing_unit_still_drops_the_route() {
        let fan_out = topology(
            AudioControlProtocol::Uac2,
            &[
                (UNIT, USB_IT, &[UAC2_MUTE_VOLUME]),
                (6, USB_IT, &[UAC2_MUTE_VOLUME]),
            ],
            &[(10, UNIT, 0x0302), (11, 6, 0x0301)],
        );
        let mut conflict = topology(
            AudioControlProtocol::Uac2,
            &[
                (UNIT, USB_IT, &[UAC2_MUTE_VOLUME]),
                (6, 3, &[UAC2_MUTE_VOLUME]),
            ],
            &[(2, 6, 0x0301), (8, UNIT, 0x0302)],
        );
        conflict.sources.push((3, vec![UNIT, USB_IT]));
        let dac = registered(&[6], 0);
        dac.configure(crate::config::DacConfig::default());
        discover(&fan_out, USB_IT);
        assert!(has_hardware_volume());
        // FU 6 fails its RANGE read: the transfer walk sees an uncovered
        // path, the descriptors a set with no one unit per path.
        dac.dac.lock().unwrap().units.remove(&6);
        {
            let _hold = HARDWARE_VOLUME_MUTEX.lock();
            let error = discover_hardware_volume_control_for_terminal(
                &fake_dac::device(),
                &conflict,
                USB_IT,
            )
            .expect_err("refused");
            assert_eq!(error.unit_set, None, "{}", error.message);
        }
        discover(&conflict, USB_IT);
        assert_dropped("two units on one path behind a failing unit");
    }
}

#[cfg(test)]
mod big_endian_pcm_tests {
    use super::pcm_ring_hold_tests::pcm_candidate;
    use super::*;

    /// One transfer of `candidate` from a ring filled through the host's
    /// wire-byte path (`DacStream::write`, the bit-perfect path).
    fn encode_from_wire_bytes(candidate: &IsoStreamCandidate, host_bytes: &[u8]) -> Vec<u8> {
        let _latch = PAYLOAD_LATCH_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let ss = usize::from(candidate.subslot_size);
        let stats = RuntimeStats::new(48_000, 2, 100, 50, 0, 10);
        let ring = Arc::new(Mutex::new(PcmRing::new(stats.buffer_capacity_samples, 2)));
        // Enough audio for a whole transfer; the test bytes come first.
        let mut bytes = host_bytes.to_vec();
        bytes.resize(48 * 2 * ss * 8, 0x11);
        assert_eq!(ring.lock().push_bytes(&bytes, ss, false), bytes.len());
        let mut scheduler = IsoPacketScheduler::new(48_000, 1, 1_000);
        let payload = prepare_iso_transfer_payload(
            &mut scheduler,
            &ring,
            &stats,
            candidate,
            ss,
            2,
            2 * ss,
            DsdTransportMode::None,
            false,
            false,
        )
        .unwrap()
        .unwrap();
        payload.transfer_buffer
    }

    #[test]
    fn a_big_endian_alternate_sends_each_16_bit_subslot_msb_first() {
        let mut candidate = pcm_candidate();
        candidate.service_interval_us = 1_000;
        candidate.pcm_big_endian = true;
        // Host writes little-endian 0x1234 (L) and 0xabcd (R).
        let wire = encode_from_wire_bytes(&candidate, &[0x34, 0x12, 0xcd, 0xab]);
        assert_eq!(wire[..4], [0x12, 0x34, 0xab, 0xcd]);

        candidate.pcm_big_endian = false;
        let wire = encode_from_wire_bytes(&candidate, &[0x34, 0x12, 0xcd, 0xab]);
        assert_eq!(
            wire[..4],
            [0x34, 0x12, 0xcd, 0xab],
            "standard alternates stay LE"
        );
    }

    #[test]
    fn a_big_endian_alternate_sends_each_24_bit_subslot_msb_first() {
        let mut candidate = pcm_candidate();
        candidate.service_interval_us = 1_000;
        candidate.subslot_size = 3;
        candidate.bit_resolution = 24;
        candidate.pcm_big_endian = true;
        let wire = encode_from_wire_bytes(&candidate, &[0x56, 0x34, 0x12, 0xcc, 0xbb, 0xaa]);
        assert_eq!(wire[..6], [0x12, 0x34, 0x56, 0xaa, 0xbb, 0xcc]);
    }

    #[test]
    fn big_endian_alternates_are_exactly_the_alsa_list() {
        // references/linux/sound/usb/quirks.c:1809-1831.
        let audiophile = Some((0x0763, 0x2003));
        let fast_track_pro = Some((0x0763, 0x2012));
        let quattro = Some((0x0763, 0x2001));
        for alt in 0..=8 {
            assert!(
                big_endian_pcm_alternate(audiophile, alt),
                "Audiophile alt {alt}"
            );
            let listed = matches!(alt, 2 | 3 | 5 | 6);
            assert_eq!(big_endian_pcm_alternate(fast_track_pro, alt), listed);
            assert_eq!(big_endian_pcm_alternate(quattro, alt), listed);
        }
        for other in [None, Some((0x0763, 0x2004)), Some((0x0764, 0x2003))] {
            assert!(!big_endian_pcm_alternate(other, 1));
        }
    }

    fn request(dsd_transport: DsdTransportMode, is_dop: bool, bit_depth: u8) -> PlaybackFormat {
        PlaybackFormat {
            pcm_encoding: PcmEncoding::Signed,
            sample_rate: 48_000,
            bit_depth,
            channels: 2,
            is_dop,
            dsd_transport,
            dsd_bit_rate: if dsd_transport == DsdTransportMode::None {
                0
            } else {
                2_822_400
            },
        }
    }

    #[test]
    fn selection_flags_m_audio_pcm_and_refuses_dsd_on_those_alternates() {
        // The per-alternate decision select_stream_candidates applies
        // (references/linux/sound/usb/quirks.c:1809-1831, format.c:111-125).
        let pcm = request(DsdTransportMode::None, false, 24);
        let dop = request(DsdTransportMode::DoP, true, 24);
        let native = request(DsdTransportMode::Native, false, 1);
        let audiophile = Some((0x0763, 0x2003));
        let fast_track_pro = Some((0x0763, 0x2012));
        assert_eq!(
            big_endian_alternate_admission(audiophile, 1, FORMAT_TAG_PCM, 3, pcm),
            Some(true)
        );
        assert_eq!(
            big_endian_alternate_admission(audiophile, 1, FORMAT_TAG_PCM, 2, pcm),
            Some(true)
        );
        // 4-byte subslots stay S32_LE in Linux.
        assert_eq!(
            big_endian_alternate_admission(audiophile, 1, FORMAT_TAG_PCM, 4, pcm),
            Some(false)
        );
        assert_eq!(
            big_endian_alternate_admission(fast_track_pro, 2, FORMAT_TAG_PCM, 3, pcm),
            Some(true)
        );
        assert_eq!(
            big_endian_alternate_admission(fast_track_pro, 1, FORMAT_TAG_PCM, 2, pcm),
            Some(false)
        );
        for dsd in [dop, native] {
            assert_eq!(
                big_endian_alternate_admission(audiophile, 1, FORMAT_TAG_PCM, 3, dsd),
                None,
                "DSD refused on a big-endian alternate"
            );
            assert_eq!(
                big_endian_alternate_admission(fast_track_pro, 2, FORMAT_TAG_PCM, 3, dsd),
                None
            );
            // Fast Track Pro alternate 1 is little-endian: DSD is not refused here.
            assert_eq!(
                big_endian_alternate_admission(fast_track_pro, 1, FORMAT_TAG_PCM, 3, dsd),
                Some(false)
            );
        }
        assert_eq!(
            big_endian_alternate_admission(None, 1, FORMAT_TAG_PCM, 3, dop),
            Some(false)
        );
    }

    #[test]
    fn swapping_reverses_only_two_and_three_byte_subslots() {
        let mut two = [1u8, 2, 3, 4];
        swap_pcm_subslots(&mut two, 2);
        assert_eq!(two, [2, 1, 4, 3]);
        let mut three = [1u8, 2, 3, 4, 5, 6];
        swap_pcm_subslots(&mut three, 3);
        assert_eq!(three, [3, 2, 1, 6, 5, 4]);
    }
}

#[cfg(test)]
mod bit_resolution_container_tests {
    use super::*;

    fn encode(subslot: u8, bits: u8, sample: i32) -> Vec<u8> {
        let mut out = vec![0u8; usize::from(subslot)];
        encode_usb_pcm_slots(
            &[sample],
            &mut out,
            subslot,
            bits,
            DsdTransportMode::None,
            1,
            false,
            false,
        )
        .unwrap();
        out
    }

    #[test]
    fn a_narrow_resolution_is_packed_left_justified_and_masked() {
        // Frmts20 §2.3.1.3 / §2.3.1.7.1: the top bBitResolution bits, the
        // rest of the subslot zero.
        assert_eq!(encode(3, 20, 0x1234_5678), [0x50, 0x34, 0x12]);
        assert_eq!(encode(3, 16, 0x1234_5678), [0x00, 0x34, 0x12]);
        assert_eq!(encode(4, 20, 0x1234_5678), [0x00, 0x50, 0x34, 0x12]);
        assert_eq!(encode(2, 12, 0x1234_5678), [0x30, 0x12]);
        // The standard layouts are unchanged.
        assert_eq!(encode(3, 24, 0x1234_5678), [0x56, 0x34, 0x12]);
        assert_eq!(encode(2, 16, 0x1234_5678), [0x34, 0x12]);
        assert_eq!(encode(4, 32, 0x1234_5678), [0x78, 0x56, 0x34, 0x12]);
    }

    #[test]
    fn a_resolution_wider_than_the_subslot_fills_the_subslot() {
        assert_eq!(encode(2, 24, 0x1234_5678), [0x34, 0x12]);
        assert_eq!(encode(3, 32, 0x1234_5678), [0x56, 0x34, 0x12]);
    }
}

#[cfg(test)]
mod dop_flush_phase_tests {
    use super::pcm_ring_hold_tests::pcm_candidate;
    use super::*;

    /// DoP on a 3-byte stereo alternate, one packet of three frames (an odd
    /// number) per transfer.
    struct Wire {
        ring: Arc<Mutex<PcmRing>>,
        stats: RuntimeStats,
        scheduler: IsoPacketScheduler,
        candidate: IsoStreamCandidate,
    }

    impl Wire {
        fn new() -> Self {
            let mut candidate = pcm_candidate();
            candidate.subslot_size = 3;
            candidate.bit_resolution = 24;
            let stats = RuntimeStats::new(24_000, 2, 100, 50, 0, 10);
            // Held silence: the markers alternate exactly as for music.
            stats.paused.store(true, Ordering::Release);
            Self {
                ring: Arc::new(Mutex::new(PcmRing::new(4_800, 2))),
                stats,
                scheduler: IsoPacketScheduler::new(24_000, 6, 125),
                candidate,
            }
        }

        fn prepare(&mut self) -> IsoTransferPayload {
            self.scheduler.set_packet_pattern(vec![18]);
            prepare_iso_transfer_payload(
                &mut self.scheduler,
                &self.ring,
                &self.stats,
                &self.candidate,
                3,
                2,
                6,
                DsdTransportMode::DoP,
                false,
                false,
            )
            .unwrap()
            .unwrap()
        }
    }

    /// The marker byte of every frame on the wire.
    fn markers(payload: &IsoTransferPayload) -> Vec<u8> {
        payload
            .transfer_buffer
            .chunks_exact(6)
            .map(|frame| {
                assert_eq!(frame[2], frame[5], "both channels share the marker");
                frame[2]
            })
            .collect()
    }

    #[test]
    fn after_a_cancelling_flush_the_next_frame_follows_the_last_frame_played() {
        let mut wire = Wire::new();
        let played = wire.prepare();
        let cancelled: Vec<_> = (0..3).map(|_| wire.prepare()).collect();
        assert_eq!(markers(&played).len(), 3, "odd frame count per transfer");

        flush_ring(&wire.ring, &wire.stats);
        let mut rewind = DopFlushRewind::default();
        rewind.begin(
            cancelled
                .iter()
                .enumerate()
                .map(|(index, payload)| (index + 1, payload.dop_span)),
            std::iter::empty(),
        );
        assert!(rewind.holds_refills());
        assert!(rewind.waits_for(2));
        assert_eq!(
            rewind.resolve(3, false),
            None,
            "two cancellations outstanding"
        );
        assert_eq!(
            rewind.resolve(1, false),
            None,
            "one cancellation outstanding"
        );
        assert!(rewind.holds_refills());
        let phase = rewind
            .resolve(2, false)
            .expect("last cancellation returned");
        assert!(!rewind.holds_refills());
        let last_played = *markers(&played).last().unwrap();
        // Without the rewind the ring would continue after the nine cancelled
        // frames and repeat the last marker that played (FMT-1).
        let unrewound = if wire.ring.lock().dop_marker_is_fa {
            0xFA
        } else {
            0x05
        };
        assert_eq!(unrewound, last_played);
        wire.ring.lock().set_dop_marker_phase(phase);

        let next = wire.prepare();
        let first_sent = markers(&next)[0];
        assert_ne!(
            first_sent, last_played,
            "the first frame after the flush must not repeat the last marker on the bus"
        );
    }

    // FORCE_IFACE_RESET (iface_reset): the reset ends everything on the bus,
    // the new position too, and the marker phase still continues from the
    // last frame that reached the bus.
    #[test]
    fn a_force_iface_reset_flush_continues_the_marker_phase_across_the_reset() {
        let mut wire = Wire::new();
        let finished = wire.prepare(); // old position, done before the cancel took
        let cut = wire.prepare(); // old position
        flush_ring(&wire.ring, &wire.stats);
        let new_music = wire.prepare(); // new position, already on the bus
        let new_silence = wire.prepare();
        let payloads = [&finished, &cut, &new_music, &new_silence];
        // (in flight, epoch, music frames) at the flush, epoch 1 being new.
        let slots = [(true, 0, 3), (true, 0, 3), (true, 1, 3), (true, 1, 0)];

        let stale = flush_cancel_targets(1, slots);
        let unflagged = with_held_dop_transfers(stale.clone(), 1, slots);
        assert_eq!(
            unflagged,
            vec![0, 1, 3],
            "without the flag the new music is kept"
        );
        let targets = reset_targets(&stale, slots.iter().map(|slot| slot.0));
        assert_eq!(
            targets,
            vec![0, 1, 2, 3],
            "the reset stops everything on the bus"
        );

        let mut rewind = DopFlushRewind::default();
        rewind.begin(
            targets
                .iter()
                .map(|&index| (index, payloads[index].dop_span)),
            slots
                .iter()
                .enumerate()
                .filter(|(index, slot)| slot.0 && !targets.contains(index))
                .map(|(index, _)| payloads[index].dop_span),
        );
        // The reset runs only once every transfer is back; then they retire.
        assert_eq!(rewind.resolve(0, true), None);
        assert_eq!(rewind.resolve(1, false), None);
        assert_eq!(rewind.resolve(2, false), None);
        let phase = rewind.resolve(3, false).expect("all back");
        wire.ring.lock().set_dop_marker_phase(phase);

        let next = wire.prepare();
        assert_ne!(
            markers(&next)[0],
            *markers(&finished).last().unwrap(),
            "the first frame after the reset must not repeat the last marker on the bus"
        );
    }

    #[test]
    fn a_transfer_that_finished_before_its_cancellation_counts_as_played() {
        let mut wire = Wire::new();
        let _before = wire.prepare();
        let finished = wire.prepare();
        let cancelled = wire.prepare();

        flush_ring(&wire.ring, &wire.stats);
        let mut rewind = DopFlushRewind::default();
        rewind.begin(
            [(1, finished.dop_span), (2, cancelled.dop_span)],
            std::iter::empty(),
        );
        assert_eq!(rewind.resolve(1, true), None);
        let phase = rewind.resolve(2, false).unwrap();
        wire.ring.lock().set_dop_marker_phase(phase);

        let next = wire.prepare();
        assert_ne!(markers(&next)[0], *markers(&finished).last().unwrap());
    }

    #[test]
    fn a_transfer_the_flush_kept_on_the_bus_sets_the_phase() {
        let mut wire = Wire::new();
        let cancelled = wire.prepare();
        let kept = wire.prepare();

        let mut rewind = DopFlushRewind::default();
        rewind.begin([(0, cancelled.dop_span)], [kept.dop_span]);
        let phase = rewind.resolve(0, false).unwrap();
        wire.ring.lock().set_dop_marker_phase(phase);

        let next = wire.prepare();
        assert_ne!(markers(&next)[0], *markers(&kept).last().unwrap());
    }

    /// ISO2-3 / FMT2-4: the host's flush and its first write of the new
    /// position can both land after the output loop has looked for a flush
    /// and before that pass refills. Such a refill is held silence on a DoP
    /// stream: the next pass cancels it with the old position, rewinds the
    /// phase, and the new music then follows the last frame on the bus.
    #[test]
    fn a_dop_refill_before_the_loop_handles_the_flush_is_held_silence() {
        let mut wire = Wire::new();
        wire.stats.paused.store(false, Ordering::Release);
        // The loop has handled epoch 0, and its flushes cancel the bus.
        wire.stats
            .dop_handled_flush_epoch
            .store(0, Ordering::Release);
        let old_music = [0x0011_2200i32; 12];
        wire.ring.lock().push_samples(&old_music);
        let played = wire.prepare(); // finishes before the cancel takes
        let cut = wire.prepare();
        assert_eq!((played.music_frames, cut.music_frames), (3, 3));

        flush_ring(&wire.ring, &wire.stats);
        let new_music = [0x0033_4400i32; 12];
        wire.ring.lock().push_samples(&new_music);
        let filled_early = wire.prepare();
        assert!(filled_early.held, "the new position waits for the rewind");
        assert_eq!((filled_early.music_frames, filled_early.epoch), (0, 1));

        // The loop's next pass: the old music and the held silence are cut.
        let slots = [(false, 0, 3), (true, 0, 3), (true, 1, 0)];
        let targets = with_held_dop_transfers(flush_cancel_targets(1, slots), 1, slots);
        assert_eq!(targets, vec![1, 2]);
        wire.stats
            .dop_handled_flush_epoch
            .store(1, Ordering::Release);
        let mut rewind = DopFlushRewind::default();
        rewind.begin(
            [(1, cut.dop_span), (2, filled_early.dop_span)],
            std::iter::empty(),
        );
        assert_eq!(rewind.resolve(2, false), None);
        let phase = rewind.resolve(1, false).expect("all back");
        wire.ring.lock().set_dop_marker_phase(phase);

        let next = wire.prepare();
        assert_eq!(next.music_frames, 3, "no new music was consumed early");
        assert_eq!(&next.transfer_buffer[..2], &[0x44, 0x33]);
        assert_ne!(
            markers(&next)[0],
            *markers(&played).last().unwrap(),
            "the first new frame must not repeat the last marker on the bus"
        );
    }

    #[test]
    fn a_flush_that_cancels_nothing_tracks_nothing() {
        let mut wire = Wire::new();
        let mut rewind = DopFlushRewind::default();
        for _ in 0..100 {
            let kept = wire.prepare();
            rewind.begin(std::iter::empty(), [kept.dop_span]);
        }
        assert_eq!(rewind.tracked_spans(), 0);
        assert!(!rewind.holds_refills());
    }

    #[test]
    fn an_implicit_dop_seek_that_cancels_every_out_transfer_is_not_an_xrun() {
        // Implicit feedback, DoP, a flush whose cancellations take every OUT
        // transfer off the bus: the batch that brings the last one back sees
        // an empty queue before the implicit refill runs.
        let mut wire = Wire::new();
        let a = wire.prepare();
        let b = wire.prepare();
        let geometry = IsoQueueGeometry::default_for(125);
        let mut rewind = DopFlushRewind::default();
        rewind.begin([(0, a.dop_span), (1, b.dop_span)], std::iter::empty());

        let batch = rewind.batch_window();
        assert!(rewind.resolve(0, false).is_none());
        assert!(rewind.resolve(1, false).is_some());
        let active_slots = 0;
        let now = Instant::now();
        assert_eq!(
            implicit_out_queue_failure_this_batch(
                batch.defers_queue_check(&rewind),
                now,
                now,
                active_slots,
                std::iter::empty(),
                &geometry,
            ),
            None,
            "the rewind's own empty queue is refilled, not failed"
        );

        // The next batch is outside the rewind: an empty bus fails as before.
        let next = rewind.batch_window();
        assert!(!next.defers_queue_check(&rewind));
        assert_eq!(
            implicit_out_queue_failure_this_batch(
                next.defers_queue_check(&rewind),
                now,
                now,
                active_slots,
                std::iter::empty(),
                &geometry,
            ),
            Some("implicit_xrun: empty OUT bus queue")
        );
    }

    #[test]
    fn a_dop_flush_also_cuts_held_silence_filled_after_it() {
        // (in_flight, epoch, music frames); the flush is epoch 2.
        let slots = [(true, 1, 5), (true, 2, 0), (true, 2, 4), (false, 2, 0)];
        let base = flush_cancel_targets(2, slots);
        assert_eq!(base, vec![0]);
        assert_eq!(with_held_dop_transfers(base, 2, slots), vec![0, 1]);
        // Nothing to cut: nothing extra either.
        assert!(with_held_dop_transfers(vec![], 2, slots).is_empty());
    }

    #[test]
    fn the_phase_rule_continues_from_the_last_transfer_on_the_bus() {
        let span = |sequence, first_is_fa, frames| DopSpan {
            sequence,
            first_is_fa,
            frames,
        };
        // Nothing cancelled: the ring's own phase is right.
        assert_eq!(phase_after_flush(&[span(1, false, 3)], &[]), None);
        // Everything after transfer 1 cancelled: continue where 2 began.
        assert_eq!(
            phase_after_flush(&[span(1, false, 3)], &[span(2, true, 3), span(3, false, 3)]),
            Some(true)
        );
        // A transfer after the first cancelled one still played: follow it.
        assert_eq!(
            phase_after_flush(&[span(3, false, 3)], &[span(2, true, 3)]),
            Some(true)
        );
        assert_eq!(
            phase_after_flush(&[span(3, false, 2)], &[span(2, true, 3)]),
            Some(false)
        );
    }
}

#[cfg(test)]
mod implicit_pcm_flush_queue_tests {
    use super::*;

    /// ISO2-1: the PCM twin of
    /// `an_implicit_dop_seek_that_cancels_every_out_transfer_is_not_an_xrun`.
    /// An implicit-feedback PCM stream, a seek whose flush cancels every OUT
    /// transfer on the bus (`flush_cancel_targets` takes them all in steady
    /// state), and every cancelled transfer back in one event batch, as xHCI
    /// hands them back for one stop-endpoint command. That batch sees an empty
    /// OUT queue before the implicit refill runs. ALSA never treats an empty
    /// OUT queue as an xrun on an implicit-feedback sink
    /// (`references/linux/sound/usb/endpoint.c:575-584`).
    #[test]
    fn an_implicit_pcm_seek_that_cancels_every_out_transfer_is_not_an_xrun() {
        let geometry = IsoQueueGeometry::default_for(125);
        // PCM: no DoP rewind is ever begun.
        let rewind = DopFlushRewind::default();
        // (in_flight, epoch, music frames): four transfers of the old position.
        let before = [(true, 1, 6); 4];
        let targets = flush_cancel_targets(2, before);
        assert_eq!(targets, vec![0, 1, 2, 3], "the seek cuts the whole queue");
        // (in_flight, cancelled_for_flush) once the cancellations are requested.
        let requested = [(true, true); 4];
        let returned = [(false, false); 4];

        // The batch that brings every cancelled transfer back.
        let rewind_batch = rewind.batch_window();
        let flush_batch = FlushBatch::taken(flush_cancellations_outstanding(requested));
        let deferred = implicit_queue_check_deferred(
            rewind_batch,
            &rewind,
            flush_batch,
            flush_cancellations_outstanding(returned),
        );
        let active_slots = 0;
        let now = Instant::now();
        assert_eq!(
            implicit_out_queue_failure_this_batch(
                deferred,
                now,
                now,
                active_slots,
                std::iter::empty(),
                &geometry,
            ),
            None,
            "the flush's own empty queue is refilled, not failed"
        );

        // A batch while some cancellations are still outstanding defers too.
        let partly = [(true, true), (false, false), (false, false), (false, false)];
        assert!(implicit_queue_check_deferred(
            rewind.batch_window(),
            &rewind,
            FlushBatch::taken(flush_cancellations_outstanding(partly)),
            flush_cancellations_outstanding(partly),
        ));

        // The next batch is outside the flush window: an empty bus fails as
        // before.
        let next = implicit_queue_check_deferred(
            rewind.batch_window(),
            &rewind,
            FlushBatch::taken(flush_cancellations_outstanding(returned)),
            flush_cancellations_outstanding(returned),
        );
        assert!(!next);
        assert_eq!(
            implicit_out_queue_failure_this_batch(
                next,
                now,
                now,
                active_slots,
                std::iter::empty(),
                &geometry,
            ),
            Some("implicit_xrun: empty OUT bus queue")
        );
    }

    /// Without a flush, a transfer that completed normally is no reason to
    /// defer: an implicit stream whose queue drained is an xrun as before.
    #[test]
    fn an_implicit_queue_that_drains_without_a_flush_still_fails() {
        let rewind = DopFlushRewind::default();
        let played = [(false, false); 4];
        assert!(!implicit_queue_check_deferred(
            rewind.batch_window(),
            &rewind,
            FlushBatch::taken(flush_cancellations_outstanding(played)),
            flush_cancellations_outstanding(played),
        ));
        // A transfer still on the bus but not cancelled is no flush either.
        let on_bus = [(true, false); 4];
        assert!(!flush_cancellations_outstanding(on_bus));
    }
}

/// VOL-9 of the 2026-11-28 grounding review: ALSA's bounded retry of a mixer
/// control transfer. A UAC1 GET is sent up to 10 times while it fails or
/// comes back short (mixer.c:321-334, request_get_ctl_v1), a SET_CUR of any
/// protocol up to 10 times while it fails (mixer.c:565-575,
/// snd_usb_mixer_set_ctl_value); a timeout is never retried, and a UAC2 GET is
/// sent once (mixer.c:351-381, request_get_ctl_v2).
#[cfg(test)]
mod volume_control_retry_tests {
    use super::fake_dac::{device, Registered, INTERFACE, START_RAW, UNIT};
    use super::*;

    fn get(request: u8) -> Result<i16, String> {
        read_feature_unit_i16_control(
            &device(),
            INTERFACE,
            UNIT,
            1,
            request,
            UAC2_FEATURE_UNIT_VOLUME_CONTROL,
        )
    }

    fn set(raw: i16) -> Result<(), String> {
        write_feature_unit_i16_control(
            &device(),
            INTERFACE,
            UNIT,
            1,
            UAC2_FEATURE_UNIT_VOLUME_CONTROL,
            raw,
        )
    }

    fn sent(dac: &Registered) -> usize {
        dac.dac.lock().unwrap().requests.len()
    }

    #[test]
    fn a_uac1_get_is_retried_after_a_stall_or_a_short_reply() {
        let dac = Registered::new(false, false);
        dac.dac.lock().unwrap().stall_next = 3;
        assert_eq!(get(UAC1_REQUEST_GET_CUR), Ok(START_RAW));
        assert_eq!(sent(&dac), 4);
        dac.dac.lock().unwrap().requests.clear();
        dac.dac.lock().unwrap().short_reads_next = 2;
        assert_eq!(get(UAC1_REQUEST_GET_CUR), Ok(START_RAW));
        assert_eq!(sent(&dac), 3);
        // The mute read too.
        dac.dac.lock().unwrap().stall_next = 2;
        assert_eq!(
            read_feature_unit_bool_control(
                &device(),
                INTERFACE,
                UNIT,
                0,
                AudioControlProtocol::Uac1,
                UAC2_FEATURE_UNIT_MUTE_CONTROL,
            ),
            Ok(false)
        );
    }

    #[test]
    fn a_uac1_get_is_sent_at_most_ten_times() {
        let dac = Registered::new(false, false);
        dac.dac.lock().unwrap().stall_next = 9;
        assert_eq!(get(UAC1_REQUEST_GET_CUR), Ok(START_RAW));
        dac.dac.lock().unwrap().requests.clear();
        dac.dac.lock().unwrap().stall_next = 10;
        assert!(get(UAC1_REQUEST_GET_CUR).is_err());
        assert_eq!(sent(&dac), 10);
    }

    #[test]
    fn a_timeout_and_a_uac2_get_are_sent_once() {
        let dac = Registered::new(false, false);
        dac.dac.lock().unwrap().time_out_next = 1;
        assert!(get(UAC1_REQUEST_GET_CUR).is_err());
        assert_eq!(sent(&dac), 1);
        dac.dac.lock().unwrap().requests.clear();
        dac.dac.lock().unwrap().stall_next = 1;
        assert!(get(UAC2_REQUEST_GET_CUR).is_err());
        assert_eq!(sent(&dac), 1);
    }

    #[test]
    fn a_set_cur_is_retried_after_a_stall_but_not_after_a_timeout() {
        let dac = Registered::new(false, false);
        dac.dac.lock().unwrap().stall_next = 2;
        assert_eq!(set(-30 * 256), Ok(()));
        assert_eq!(sent(&dac), 3);
        assert_eq!(dac.dac.lock().unwrap().volume[1], -30 * 256);
        // A timeout may have reached the DAC: it is reported, not resent.
        dac.dac.lock().unwrap().requests.clear();
        dac.dac.lock().unwrap().time_out_next = 1;
        assert!(set(-50 * 256).is_err());
        assert_eq!(sent(&dac), 1);
        // Ten STALLs fail the write.
        dac.dac.lock().unwrap().requests.clear();
        dac.dac.lock().unwrap().stall_next = 10;
        assert!(set(-50 * 256).is_err());
        assert_eq!(sent(&dac), 10);
        assert_eq!(dac.dac.lock().unwrap().volume[1], -30 * 256);
        // The mute write too.
        dac.dac.lock().unwrap().stall_next = 1;
        assert_eq!(
            write_feature_unit_bool_control(
                &device(),
                INTERFACE,
                UNIT,
                0,
                UAC2_FEATURE_UNIT_MUTE_CONTROL,
                true,
            ),
            Ok(())
        );
        assert!(dac.dac.lock().unwrap().muted);
    }
}

/// VOL-12 of the 2026-11-28 grounding review: a DAC whose CUR is below MIN at
/// connect (not the silence code) keeps its volume. Nothing is raised: the
/// start-up step writes nothing, the reported level is the raw value's own
/// and the position is the bottom of the control (mixer.c:257-267).
#[cfg(test)]
mod volume_out_of_range_tests {
    use super::fake_dac::{self, UNIT};
    use super::volume_topology_fixtures::*;
    use super::*;

    #[test]
    fn a_level_below_the_minimum_at_connect_keeps_the_control() {
        let below = -32767;
        let dac = registered(&[], below);
        let topology = topology(
            AudioControlProtocol::Uac2,
            &[(UNIT, USB_IT, &[UAC2_MUTE_VOLUME])],
            &[(10, UNIT, 0x0302)],
        );
        discover_and_adopt(&dac, &fake_dac::device(), &topology, 2);
        assert!(has_hardware_volume());
        assert!(dac.dac.lock().unwrap().volume_writes.is_empty());
        let state = cached_volume_state().unwrap();
        assert_eq!(state.db, f64::from(below) / 256.0);
        assert_eq!(state.fraction, 0.0);
        let report = startup_report().unwrap();
        assert!(!report.attenuated);
        assert_eq!(report.applied_db, vec![f64::from(below) / 256.0]);
        // A step down and the bottom of the control raise nothing.
        assert_eq!(step_volume(-1, 16).unwrap().db, f64::from(below) / 256.0);
        assert_eq!(
            write_volume_fraction(0.0).unwrap().db,
            f64::from(below) / 256.0
        );
        assert!(dac.dac.lock().unwrap().volume_writes.is_empty());
        // A level the host asks for is written and read back.
        assert_eq!(write_volume_db(-60.0).unwrap().db, -60.0);
    }
}

/// CAP-U2 of the 2026-11-28 grounding review: BADD FU 2 has a Volume control
/// per channel of the cluster (uac3_badd30.txt:994-1018), and the Headphone
/// profile has one stereo configuration with optional mono alternates
/// (uac3_badd30.txt:1566-1567). ALSA sizes FU 2 from the stream interface's
/// wMaxPacketSize, not from the stream that is playing (mixer.c:3424-3466,
/// 3494-3498), so a mono stream on a stereo headphone attenuates both sides.
#[cfg(test)]
mod badd_volume_cluster_tests {
    use super::adc3::badd_playback_volume_topology;
    use super::fake_dac::{self, FakeUnit};
    use super::*;

    const DB: i16 = 256;

    #[test]
    fn a_mono_stream_on_a_stereo_badd_headphone_attenuates_both_channels() {
        // Alt 1 stereo 16-bit (192), alt 2 mono 16-bit (96), synchronous.
        let topology = badd_playback_volume_topology(0, 1, 1, 1, &[192, 96]).unwrap();
        assert_eq!(topology.input_terminals[0].b_nr_channels, 2);
        assert_eq!(topology.feature_units[0].bma_controls, vec![3, 12, 12]);
        let dac = super::volume_topology_fixtures::registered(&[2], 0);
        dac.configure(crate::config::DacConfig::default());
        {
            let _hold = HARDWARE_VOLUME_MUTEX.lock();
            let discovered =
                discover_hardware_volume_control_for_terminal(&fake_dac::device(), &topology, 1)
                    .unwrap();
            adopt_volume_control(&fake_dac::device(), discovered);
        }
        assert!(has_hardware_volume());
        let unit: FakeUnit = dac.dac.lock().unwrap().units[&2].clone();
        assert_eq!(unit.volume[1..], [-40 * DB, -40 * DB], "both sides");
    }

    #[test]
    fn the_cluster_is_the_widest_alternate_and_never_narrower_than_the_stream() {
        let width = |channels, sizes: &[u16]| {
            badd_playback_volume_topology(0, 1, 1, channels, sizes)
                .unwrap()
                .input_terminals[0]
                .b_nr_channels
        };
        // Every BADD 1 ms packet size (audio-v3.h:438-445).
        assert_eq!(width(1, &[0x60, 0x62, 0x90, 0x93]), 1);
        assert_eq!(width(1, &[0x60, 0xc0]), 2);
        assert_eq!(width(1, &[0xc4]), 2);
        assert_eq!(width(1, &[0x120, 0x60]), 2);
        assert_eq!(width(1, &[0x126]), 2);
        // An unknown size says nothing; the stream's own width stays.
        assert_eq!(width(2, &[0x60, 0x1234]), 2);
        assert_eq!(width(1, &[]), 1);
    }
}

/// VOL-11 of the 2026-11-28 grounding review: one odd AudioControl
/// descriptor no longer disables the volume of the whole device. ALSA accepts
/// a Feature Unit at or above its minimum length and counts its channels by
/// integer division (validate.c:191-211, mixer.c:2229-2243), and skips an
/// invalid unit (mixer.c:3197-3200, "skip invalid unit"). Hearing safety: a
/// unit that is skipped and could carry the stream to a non-USB output (its
/// inputs are unknown) refuses the route, so a bad descriptor on a playback
/// path never yields a "controlled" claim for the other paths.
#[cfg(test)]
mod volume_descriptor_tolerance_tests {
    use super::fake_dac;
    use super::volume_topology_fixtures::*;
    use super::*;

    const DB: i16 = 256;
    const FU: u8 = 9;
    const OT: u8 = 2;
    const MIC: u8 = 4;
    const CAPTURE_FU: u8 = 6;
    const CAPTURE_OT: u8 = 7;

    fn cs(body: &[u8]) -> Vec<u8> {
        let mut descriptor = vec![(body.len() + 2) as u8, 0x24];
        descriptor.extend_from_slice(body);
        descriptor
    }

    fn input(id: u8, terminal_type: u16) -> Vec<u8> {
        let [low, high] = terminal_type.to_le_bytes();
        cs(&[0x02, id, low, high, 0, 0x29, 2, 0, 0, 0, 0, 0, 0, 0, 0])
    }

    fn output(id: u8, terminal_type: u16, source: u8) -> Vec<u8> {
        let [low, high] = terminal_type.to_le_bytes();
        cs(&[0x03, id, low, high, 0, source, 0x29, 0, 0, 0])
    }

    /// A UAC2 Feature Unit with a master mute and volume, two channels, and
    /// `pad` extra bytes before iFeature.
    fn feature(id: u8, source: u8, pad: usize) -> Vec<u8> {
        let mut body = vec![0x06, id, source, 0x0f, 0, 0, 0];
        body.extend_from_slice(&[0; 8]);
        body.extend(std::iter::repeat(0).take(pad));
        body.push(0);
        cs(&body)
    }

    /// A UAC2 Feature Unit below ALSA's minimum length (no bmaControls(0)).
    fn short_feature(id: u8, source: u8) -> Vec<u8> {
        cs(&[0x06, id, source, 0, 0, 0])
    }

    /// The USB input -> FU 9 -> headphones, plus `capture` (a microphone path).
    fn device(capture: &[Vec<u8>]) -> Vec<u8> {
        let mut extra = vec![
            input(USB_IT, 0x0101),
            feature(FU, USB_IT, 0),
            output(OT, 0x0302, FU),
        ];
        extra.extend(capture.iter().cloned());
        extra.concat()
    }

    fn opens_with_volume(extra: &[u8]) {
        let topology = parse_audio_control_topology(fake_dac::INTERFACE, 0x20, extra)
            .expect("parse")
            .expect("a topology");
        let dac = registered(&[FU], 0);
        discover_and_adopt(&dac, &fake_dac::device(), &topology, 2);
        assert!(has_hardware_volume());
        assert_eq!(dac.dac.lock().unwrap().units[&FU].volume[0], -40 * DB);
    }

    #[test]
    fn a_padded_feature_unit_is_read_by_whole_control_words() {
        // Two bytes of padding: (bLength - 6) is no multiple of 4.
        let unit = AudioControlParser
            .parse_feature_unit(&feature(FU, USB_IT, 2))
            .unwrap();
        assert_eq!(unit.bma_controls, vec![0x0f, 0, 0]);
        // A UAC1 unit with bControlSize 2 missing its iFeature byte: the last
        // byte is taken as iFeature, as ALSA does, so master and channel 1.
        let unit = AudioControlParser
            .parse_feature_unit_v1(&[12, 0x24, 6, FU, USB_IT, 2, 3, 0, 2, 0, 2, 0])
            .unwrap();
        assert_eq!(unit.bma_controls, vec![3, 2]);
        // A UAC3 unit two bytes longer than its control words.
        let mut uac3 = vec![0x07, FU, USB_IT, 0x0f, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        uac3.extend_from_slice(&[0, 0]);
        let unit = crate::descriptors::uac3::parse_feature_unit(&cs(&uac3)).unwrap();
        assert_eq!(unit.controls.len(), 2);
        // Below the minimum is still invalid.
        assert!(AudioControlParser
            .parse_feature_unit(&short_feature(FU, USB_IT))
            .is_err());
    }

    #[test]
    fn a_padded_unit_on_the_capture_side_leaves_the_playback_volume() {
        opens_with_volume(&device(&[
            input(MIC, 0x0201),
            feature(CAPTURE_FU, MIC, 2),
            output(CAPTURE_OT, 0x0101, CAPTURE_FU),
        ]));
    }

    #[test]
    fn an_invalid_unit_or_terminal_on_the_capture_side_is_skipped() {
        opens_with_volume(&device(&[
            input(MIC, 0x0201),
            short_feature(CAPTURE_FU, MIC),
            output(CAPTURE_OT, 0x0101, CAPTURE_FU),
        ]));
        // A truncated microphone terminal, and a truncated USB streaming OT.
        let mut mic = input(MIC, 0x0201);
        mic.truncate(9);
        mic[0] = 9;
        let mut usb_out = output(CAPTURE_OT, 0x0101, CAPTURE_FU);
        usb_out.truncate(8);
        usb_out[0] = 8;
        opens_with_volume(&device(&[mic, feature(CAPTURE_FU, MIC, 0), usb_out]));
    }

    #[test]
    fn an_invalid_unit_on_a_playback_branch_refuses_the_route() {
        // USB IT -> FU 9 -> headphones, and USB IT -> invalid FU 6 -> speaker.
        let extra = device(&[
            short_feature(CAPTURE_FU, USB_IT),
            output(11, 0x0301, CAPTURE_FU),
        ]);
        let topology = parse_audio_control_topology(fake_dac::INTERFACE, 0x20, &extra)
            .expect("parse")
            .expect("a topology");
        let dac = registered(&[FU], 0);
        dac.configure(crate::config::DacConfig::default());
        let _hold = HARDWARE_VOLUME_MUTEX.lock();
        let discovered =
            discover_hardware_volume_control_for_terminal(&fake_dac::device(), &topology, USB_IT);
        let error = discovered.expect_err("the speaker branch is not known to be lowered");
        assert_eq!(error.unit_set, None, "a refusal the descriptors cause");
        assert!(dac.dac.lock().unwrap().requests_to(FU).is_empty());
    }

    #[test]
    fn an_invalid_output_that_may_be_a_listener_still_fails_the_parse() {
        let mut speaker = output(11, 0x0301, FU);
        speaker.truncate(8);
        speaker[0] = 8;
        assert!(parse_audio_control_topology(0, 0x20, &device(&[speaker])).is_err());
    }
}

/// VOL-10 of the 2026-11-28 grounding review: a Feature Unit change notice on
/// the AudioControl interrupt endpoint (a knob or button on the DAC) makes the
/// library read the unit again and publish what it reads, as ALSA invalidates
/// its cache and notifies (mixer.c:3737-3802 for UAC2/3, 3813-3828 for UAC1;
/// UAC2 §6.1, uac2_audio20.txt:7092-7097: "It is then the responsibility of
/// the Host to query the audio function").
#[cfg(test)]
mod volume_notification_tests {
    use super::fake_dac::{Registered, INTERFACE, UNIT};
    use super::*;

    const DB: i16 = 256;

    #[test]
    fn a_notice_for_the_installed_unit_reads_and_publishes_its_level() {
        let dac = Registered::new(false, true);
        // The knob: the DAC is louder than the cached level.
        dac.set_levels(-30 * DB, -30 * DB);
        let Some(VolumeNotice::Changed(state)) = refresh_notified_volume() else {
            panic!("the level changed");
        };
        assert_eq!(state.db, -30.0);
        assert_eq!(cached_volume_state(), Some(state));
        // Nothing changed since: no event.
        assert_eq!(refresh_notified_volume(), None);
    }

    #[test]
    fn a_notice_whose_read_fails_forgets_the_cached_level() {
        let dac = Registered::new(false, true);
        assert!(cached_volume_state().is_some());
        dac.dac.lock().unwrap().unreachable = true;
        assert!(matches!(
            refresh_notified_volume(),
            Some(VolumeNotice::Unknown(_))
        ));
        assert_eq!(
            cached_volume_state(),
            None,
            "a level the DAC may have left is not kept"
        );
    }

    #[test]
    fn only_a_notice_for_a_unit_of_the_route_is_acted_on() {
        let _dac = Registered::new(false, true);
        assert!(route_drives_any(&[(INTERFACE, UNIT)]));
        assert!(!route_drives_any(&[(INTERFACE, UNIT + 1)]));
        assert!(!route_drives_any(&[(INTERFACE + 1, UNIT)]));
    }

    // LIFE2-3 with VOL-10: on a CTL_MSG_DELAY row the gap follows every class
    // request to the device (quirks.c:2221-2236). The notice the re-read
    // follows is also checked by the status monitor (for UAC1 its GET_STAT),
    // so the re-read's GET_CURs wait for the monitor's request and its gap,
    // and leave their own gap for the monitor's next one.
    #[test]
    fn a_re_read_on_a_delay_row_keeps_the_gap_with_the_status_monitor() {
        let dac = Registered::new(false, true);
        // MOONDROP Moonriver2 Ti: CTL_MSG_DELAY, 20 ms (quirks.c:2839-2840).
        crate::settings::install(crate::settings::Settings::for_device(
            crate::config::DacConfig::default(),
            &crate::capabilities::DeviceInfo::new(0x2fc6, 0xf06b, "Moonriver2 Ti"),
        ));
        crate::settings::install_descriptor_identity(0x2fc6, 0xf06b, 0x0100);
        let delay = Duration::from_micros(settings().control_delay_us());
        assert_eq!(delay, Duration::from_millis(20));
        dac.set_levels(-30 * DB, -30 * DB);
        dac.dac.lock().unwrap().requests.clear();
        let gap = super::class_gap::device_class_gap();
        // The monitor's request for the same notice is in flight.
        while !gap.monitor_claim(Instant::now()) {
            thread::sleep(Duration::from_millis(1));
        }
        let context = context::current();
        let reader = thread::spawn(move || {
            let _scope = context.enter();
            refresh_notified_volume()
        });
        thread::sleep(Duration::from_millis(15));
        assert!(
            dac.dac.lock().unwrap().requests.is_empty(),
            "the re-read went out while the monitor's request was in flight"
        );
        let replied = Instant::now();
        gap.monitor_release(replied, delay);
        let Some(VolumeNotice::Changed(state)) = reader.join().unwrap() else {
            panic!("the level changed");
        };
        assert_eq!(state.db, -30.0);
        let finished = Instant::now();
        assert!(finished >= replied + delay);
        assert!(!dac.dac.lock().unwrap().requests.is_empty());
        // The re-read's last GET_CUR leaves the gap before the monitor's next.
        assert!(gap.next().is_some_and(|next| next > finished));
        assert!(!gap.monitor_claim(Instant::now()));
        while !gap.monitor_claim(Instant::now()) {
            thread::sleep(Duration::from_millis(1));
        }
        gap.monitor_release(Instant::now(), Duration::ZERO);
    }

    #[test]
    fn a_notice_is_published_as_a_volume_change_event() {
        let dac = Registered::new(false, true);
        let hub = crate::events::EventHub::start();
        let (sender, receiver) = crossbeam_channel::unbounded();
        let listener: Arc<dyn crate::events::DacListener> =
            Arc::new(move |event: crate::events::DacEvent| {
                let _ = sender.send(event);
            });
        hub.set_dac_listener(Some(listener));
        dac.set_levels(-25 * DB, -25 * DB);
        let notifications = VolumeNotifications::default();
        // Another unit: nothing is read.
        notifications.notify(&[(INTERFACE, UNIT + 1)], &hub);
        assert!(receiver.recv_timeout(Duration::from_millis(100)).is_err());
        notifications.notify(&[(INTERFACE, UNIT)], &hub);
        match receiver.recv_timeout(Duration::from_secs(5)) {
            Ok(crate::events::DacEvent::VolumeChanged(state)) => assert_eq!(state.db, -25.0),
            other => panic!("expected a volume change, got {other:?}"),
        }
        hub.shutdown();
    }

    // VOL-10 (whole-Low-wave review): a notice whose read fails forgets the
    // cached level, and the host is told so. Without the signal the Kotlin
    // DacVolume.state could keep an older, possibly quieter level and
    // knownState would stay non-null. The signal carries the route's upper
    // bound, as a route whose first read fails is shown (VOL2-4 residual).
    #[test]
    fn a_notice_whose_read_fails_sends_the_level_unknown_at_the_upper_bound() {
        let dac = Registered::new(false, true);
        let hub = crate::events::EventHub::start();
        let (sender, receiver) = crossbeam_channel::unbounded();
        let listener: Arc<dyn crate::events::DacListener> =
            Arc::new(move |event: crate::events::DacEvent| {
                let _ = sender.send(event);
            });
        hub.set_dac_listener(Some(listener));
        let max_db = hardware_volume_range().expect("a route").max_db;
        dac.dac.lock().unwrap().unreachable = true;
        VolumeNotifications::default().notify(&[(INTERFACE, UNIT)], &hub);
        match receiver.recv_timeout(Duration::from_secs(5)) {
            Ok(crate::events::DacEvent::VolumeLevelUnknown(state)) => {
                assert_eq!(state.db, max_db);
                assert_eq!(state.fraction, 1.0);
                assert_eq!(state.muted, None);
            }
            other => panic!("expected the level unknown, got {other:?}"),
        }
        assert_eq!(cached_volume_state(), None);
        hub.shutdown();
    }
}

/// A UAC1 or UAC2 Feature Unit without a master volume is driven on every
/// channel of its own cluster, whatever the width of the stream that plays.
/// ALSA counts a unit's channels from its bmaControls (mixer.c:2228-2245,
/// parse_audio_feature_unit: "channels = (hdr->bLength - 7) / csize - 1" and
/// "(hdr->bLength - 6) / 4 - 1") and builds one control over every channel
/// whose bit is set (mixer.c:2282-2350); the bmaControls follow the unit's
/// input cluster, one per logical channel (UAC1 §4.3.2.5, UAC2 §4.7.2.8). A
/// mono stream on a stereo per-channel unit must lower, control and hand back
/// both channels, as CAP-U2 does for BADD FU 2.
#[cfg(test)]
mod volume_unit_cluster_tests {
    use super::fake_dac::{self, UNIT};
    use super::volume_topology_fixtures::*;
    use super::*;

    const DB: i16 = 256;
    const UAC2_MUTE: u32 = 0b11;
    const UAC2_VOLUME: u32 = 0b1100;

    fn stereo_per_channel(protocol: AudioControlProtocol, unit: u8) -> AudioControlTopology {
        let (mute, volume) = if protocol == AudioControlProtocol::Uac1 {
            (0b01, UAC1_VOLUME)
        } else {
            (UAC2_MUTE, UAC2_VOLUME)
        };
        let mut topology = topology(
            protocol,
            &[(unit, USB_IT, &[mute, volume, volume])],
            &[(10, unit, 0x0302)],
        );
        topology.input_terminals[0].b_nr_channels = 1;
        topology
    }

    #[test]
    fn a_mono_stream_on_a_stereo_uac2_per_channel_unit_drives_both_channels() {
        let dac = registered(&[], 0);
        dac.set_levels(-5 * DB, -6 * DB);
        discover_and_adopt(
            &dac,
            &fake_dac::device(),
            &stereo_per_channel(AudioControlProtocol::Uac2, UNIT),
            1,
        );
        assert!(has_hardware_volume());
        assert_eq!(
            dac.raw(),
            vec![-40 * DB, -40 * DB],
            "start-up lowers both sides"
        );
        let report = startup_report().unwrap();
        assert!(report.attenuated);
        assert_eq!(report.original_db, vec![-5.0, -6.0]);
        assert_eq!(report.applied_db, vec![-40.0, -40.0]);

        assert_eq!(write_volume_db(-30.0).unwrap().db, -30.0);
        assert_eq!(
            dac.raw(),
            vec![-30 * DB, -30 * DB],
            "the slider drives both"
        );
        // A louder right channel is what the state reports.
        dac.dac.lock().unwrap().volume[2] = -20 * DB;
        assert_eq!(read_volume_state().unwrap().db, -20.0);

        assert_eq!(hand_back_original_volume(), Ok(true));
        assert_eq!(dac.raw(), vec![-5 * DB, -6 * DB], "both handed back");
    }

    #[test]
    fn a_mono_stream_on_a_stereo_uac1_per_channel_unit_drives_both_channels() {
        let dac = registered(&[3], 0);
        discover_and_adopt(
            &dac,
            &fake_dac::device(),
            &stereo_per_channel(AudioControlProtocol::Uac1, 3),
            1,
        );
        assert!(has_hardware_volume());
        assert_eq!(
            dac.dac.lock().unwrap().units[&3].volume_writes,
            vec![(1, -40 * DB), (2, -40 * DB)],
            "left and right are lowered"
        );
        assert!(startup_report().unwrap().attenuated);
    }

    #[test]
    fn a_unit_channel_without_a_volume_is_not_controlled_whatever_the_stream() {
        // Channel 2 has no volume: a mono stream would leave it unlowered.
        let mut topology = topology(
            AudioControlProtocol::Uac2,
            &[(UNIT, USB_IT, &[UAC2_MUTE, UAC2_VOLUME, 0])],
            &[(10, UNIT, 0x0302)],
        );
        topology.input_terminals[0].b_nr_channels = 1;
        let dac = registered(&[], 0);
        discover_and_adopt(&dac, &fake_dac::device(), &topology, 1);
        assert!(!has_hardware_volume());
        assert!(dac.dac.lock().unwrap().volume_writes.is_empty());
        assert_eq!(
            ensure_volume_if_required(true),
            Err(crate::Error::VolumeUnavailable)
        );
    }

    #[test]
    fn a_stream_wider_than_the_unit_drives_the_unit_s_own_channels() {
        // A downmix ahead of the unit: the unit carries two channels.
        let dac = registered(&[], 0);
        let topology = topology(
            AudioControlProtocol::Uac2,
            &[(UNIT, USB_IT, &[UAC2_MUTE, UAC2_VOLUME, UAC2_VOLUME])],
            &[(10, UNIT, 0x0302)],
        );
        discover_and_adopt(&dac, &fake_dac::device(), &topology, 6);
        assert!(has_hardware_volume());
        assert_eq!(dac.raw(), vec![-40 * DB, -40 * DB]);
    }
}
