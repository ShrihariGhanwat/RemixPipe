package dev.usbdac

/**
 * The signed PCM request depth (16, 24 or 32) an alternate of this geometry carries, as the core's
 * `capabilities::pcm_request_depth`: its valid bits when standard, otherwise the smallest standard
 * depth above them that fits the subslot; `null` for a subslot outside 1 to 4 bytes or no room for
 * any standard depth. Linux sizes the format from bSubslotSize alone
 * (`references/linux/sound/usb/format.c:104-130`, `parse_audio_format_i_type`), and the device
 * discards the trailing bits it does not use (Frmts20 §2.3.1.3), so a 3/20 alternate carries a
 * 24-bit request.
 */
internal fun pcmRequestDepth(subslotBytes: Int, validBits: Int): Int? {
    if (subslotBytes !in 1..4 || validBits <= 0) return null
    val container = subslotBytes * 8
    val bits = minOf(validBits, container)
    return listOf(16, 24, 32).firstOrNull { it >= bits && it <= container }
}

/** Descriptor-only PCM admission. This does not establish that a clock can be programmed. */
public fun pcmAlternateSupports(alt: AltSetting, request: StreamRequest): Boolean {
    val format = when (request.encoding) {
        StreamEncoding.PCM -> AltFormat.PCM
        StreamEncoding.PCM_U8 -> AltFormat.PCM_U8
        StreamEncoding.PCM_FLOAT32 -> AltFormat.PCM_FLOAT32
        else -> return false
    }
    if (request.encoding == StreamEncoding.PCM_U8 && (request.bitDepth != 8 || alt.subslotBytes != 1)) return false
    if (request.encoding == StreamEncoding.PCM_FLOAT32 && (request.bitDepth != 32 || alt.subslotBytes != 4)) return false
    val rate = request.sampleRate
    val rateSupported = rate in alt.sampleRates || alt.rateRanges.any { range ->
        rate in range.minHz..range.maxHz && if (range.stepHz > 0)
            (rate.toLong() - range.minHz) % range.stepHz == 0L
        else range.stepHz == 0 && range.minHz == range.maxHz
    }
    // Signed PCM matches on the depth the container carries (pcmRequestDepth, the core's
    // negotiate.rs alternate_carries_depth); PCM8 and float keep their one resolution.
    val carries = if (request.encoding == StreamEncoding.PCM) pcmRequestDepth(alt.subslotBytes, alt.validBits) == request.bitDepth
        else alt.validBits == request.bitDepth
    if (rate <= 0 || alt.format != format || alt.channels != request.channels || alt.channels <= 0 ||
        !carries || alt.subslotBytes !in 1..4 ||
        alt.validBits <= 0 || alt.validBits > alt.subslotBytes * 8 || alt.pacing == null ||
        alt.serviceIntervalUs <= 0 || alt.maxPacketBytes <= 0) return false
    val frames = (rate.toLong() * alt.serviceIntervalUs + 999_999L) / 1_000_000L
    val stride = alt.channels.toLong() * alt.subslotBytes
    return rateSupported && frames <= alt.maxPacketBytes.toLong() / stride
}
