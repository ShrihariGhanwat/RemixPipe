/*
 * SPDX-FileCopyrightText: 2026 NewPipe contributors <https://newpipe.net>
 * SPDX-License-Identifier: GPL-3.0-or-later
 */

package org.schabi.newpipe.player.usb

import android.util.Log
import com.google.android.exoplayer2.C
import com.google.android.exoplayer2.Format
import com.google.android.exoplayer2.PlaybackParameters
import com.google.android.exoplayer2.analytics.PlayerId
import com.google.android.exoplayer2.audio.AudioAttributes
import com.google.android.exoplayer2.audio.AudioProcessor
import com.google.android.exoplayer2.audio.AudioSink
import com.google.android.exoplayer2.audio.AuxEffectInfo
import com.google.android.exoplayer2.audio.SonicAudioProcessor
import com.google.android.exoplayer2.util.MimeTypes
import dev.usbdac.DacErrorCode
import dev.usbdac.DacException
import dev.usbdac.DacSession
import dev.usbdac.DacState
import dev.usbdac.DacStream
import dev.usbdac.StreamFormat
import dev.usbdac.StreamRequest
import java.nio.ByteBuffer
import java.nio.ByteOrder
import kotlin.math.min

/**
 * ExoPlayer [AudioSink] that writes PCM straight to a USB DAC through [UsbDacManager], never
 * touching `AudioTrack`/`AudioFlinger`.
 *
 * - The stream is opened lazily on the first buffer, at the sample rate of the audio (the DAC is
 *   never asked to resample). Mono is duplicated to stereo.
 * - Without a ready DAC [handleBuffer] just returns `false`, so playback stalls instead of failing.
 * - The playback position comes from the frames the DAC reports as played, so ExoPlayer's clock
 *   (and the video) follows the hardware.
 * - Speed and pitch changes use [SonicAudioProcessor] (16-bit input only); at normal speed the
 *   audio is passed through untouched.
 */
class UsbDacAudioSink(private val manager: UsbDacManager) : AudioSink {

    private class Segment(val startFrame: Long, val startMediaUs: Long, val speed: Float)

    private var listener: AudioSink.Listener? = null

    // Input format
    private var inputFormat: Format? = null
    private var pendingFormat: Format? = null
    private var inputBytesPerSample = 2
    private var inputChannels = 2
    private var sampleRate = 0

    // Rate sent to the DAC; differs from sampleRate when resampling
    private var wireRate = 0

    // Output stream
    private var stream: DacStream? = null
    private var boundSession: DacSession? = null
    private var wireFormat: StreamFormat? = null
    private var wireValidMask = -1
    private var wireSubslotBytes = 0
    private var wireFrameBytes = 0
    private var fastCopy = false
    private var stage: ByteBuffer = ByteBuffer.allocateDirect(0)
    private var failures = 0

    // Playback state
    private var playing = false
    private var gain = 1f
    private var appliedGain = 1f
    private var parameters = PlaybackParameters.DEFAULT
    private var handledEndOfStream = false
    private var sonicEndQueued = false

    // Buffer being worked off
    private var accepted = false
    private var pending: ByteBuffer? = null

    // Position tracking, in wire frames
    private val sonic = SonicAudioProcessor()
    private var sonicActive = false
    private var sonicSpeed = 1f
    private var sonicPitch = 1f
    private var sonicOutputRate = 0
    private val segments = ArrayList<Segment>()
    private var queuedFrames = 0L
    private var needsSync = true
    private var positionAdvancingReported = false

    override fun setListener(listener: AudioSink.Listener) {
        this.listener = listener
    }

    override fun setPlayerId(playerId: PlayerId?) = Unit

    override fun supportsFormat(format: Format): Boolean = getFormatSupport(format) != AudioSink.SINK_FORMAT_UNSUPPORTED

    override fun getFormatSupport(format: Format): Int {
        if (format.sampleMimeType != MimeTypes.AUDIO_RAW) {
            return AudioSink.SINK_FORMAT_UNSUPPORTED
        }
        if (bytesPerSample(format.pcmEncoding) == 0 || format.channelCount !in 1..2) {
            manager.sinkStatus = "rejected ${format.pcmEncoding} encoding, ${format.channelCount} ch"
            return AudioSink.SINK_FORMAT_UNSUPPORTED
        }
        // 16-bit audio at a rate the DAC lacks is resampled
        if (format.pcmEncoding != C.ENCODING_PCM_16BIT && !dacSupportsRate(format.sampleRate)) {
            manager.sinkStatus = "rejected ${format.sampleRate} Hz"
            return AudioSink.SINK_FORMAT_UNSUPPORTED
        }
        return AudioSink.SINK_FORMAT_SUPPORTED_DIRECTLY
    }

    private fun dacSupportsRate(rate: Int): Boolean {
        val supportedRates = manager.session?.capabilities?.pcmSampleRates
        return supportedRates.isNullOrEmpty() || rate in supportedRates
    }

    // The input rate if the DAC has it, else the closest rate above it, else the highest one
    private fun chooseWireRate(session: DacSession): Int {
        val rates = session.capabilities.pcmSampleRates
        if (rates.isEmpty() || sampleRate in rates) {
            return sampleRate
        }
        return rates.filter { it >= sampleRate }.minOrNull() ?: rates.maxOrNull() ?: sampleRate
    }

    override fun getCurrentPositionUs(sourceEnded: Boolean): Long {
        val current = stream
        if (current == null || segments.isEmpty() || wireRate == 0) {
            return AudioSink.CURRENT_POSITION_NOT_SET
        }
        val counterRate = wireFormat?.counterRateHz?.takeIf { it > 0 } ?: wireRate
        val played = min(current.playedFrames * wireRate / counterRate, queuedFrames)
        if (played > 0 && !positionAdvancingReported) {
            positionAdvancingReported = true
            listener?.onPositionAdvancing(System.currentTimeMillis())
        }
        return mediaUsAt(played)
    }

    override fun configure(inputFormat: Format, specifiedBufferSize: Int, outputChannels: IntArray?) {
        val bytes = bytesPerSample(inputFormat.pcmEncoding)
        if (inputFormat.sampleMimeType != MimeTypes.AUDIO_RAW || bytes == 0) {
            throw AudioSink.ConfigurationException("Unsupported audio encoding for USB DAC output", inputFormat)
        }
        if (inputFormat.channelCount !in 1..2) {
            throw AudioSink.ConfigurationException("USB DAC output supports mono and stereo only", inputFormat)
        }
        if (inputFormat.pcmEncoding != C.ENCODING_PCM_16BIT && !dacSupportsRate(inputFormat.sampleRate)) {
            throw AudioSink.ConfigurationException(
                "The USB DAC does not support ${inputFormat.sampleRate} Hz",
                inputFormat
            )
        }
        manager.sinkStatus = "configured ${inputFormat.sampleRate} Hz, ${inputFormat.channelCount} ch"
        pendingFormat = inputFormat
    }

    override fun play() {
        playing = true
        runStream { it.play() }
    }

    override fun pause() {
        playing = false
        runStream { it.pause() }
    }

    override fun handleDiscontinuity() {
        needsSync = true
    }

    override fun handleBuffer(buffer: ByteBuffer, presentationTimeUs: Long, encodedAccessUnitCount: Int): Boolean {
        if (!accepted) {
            if (!applyPendingFormat()) {
                return false
            }
            if (!ensureStream()) {
                return false
            }
            accept(buffer, presentationTimeUs)
        }
        if (!pump()) {
            return false
        }
        applyGain()
        if (hasUnwrittenData()) {
            return false
        }
        accepted = false
        return true
    }

    override fun playToEndOfStream() {
        if (handledEndOfStream) {
            return
        }
        val current = if (ensureStream()) stream else null
        if (current == null) {
            return
        }
        if (sonicActive && !sonicEndQueued) {
            sonic.queueEndOfStream()
            sonicEndQueued = true
            pending = sonic.output
        }
        if (!pump() || hasUnwrittenData()) {
            return
        }
        pending = null
        accepted = false
        runStream {
            it.drain()
            handledEndOfStream = true
        }
    }

    override fun isEnded(): Boolean {
        if (!handledEndOfStream) {
            return false
        }
        val current = stream ?: return true
        return try {
            current.isDrained
        } catch (e: DacException) {
            true
        }
    }

    override fun hasPendingData(): Boolean {
        if (hasUnwrittenData()) {
            return true
        }
        val current = stream ?: return false
        return try {
            current.playedFrames < queuedFrames
        } catch (e: DacException) {
            false
        }
    }

    override fun setPlaybackParameters(playbackParameters: PlaybackParameters) {
        parameters = playbackParameters
    }

    override fun getPlaybackParameters(): PlaybackParameters = parameters

    // Silence skipping is not supported; the DAC always gets the exact samples
    override fun setSkipSilenceEnabled(skipSilenceEnabled: Boolean) = Unit

    override fun getSkipSilenceEnabled(): Boolean = false

    private var audioAttributes: AudioAttributes? = null

    override fun getAudioAttributes(): AudioAttributes? = audioAttributes

    override fun setAudioAttributes(audioAttributes: AudioAttributes) {
        this.audioAttributes = audioAttributes
    }

    override fun setAudioSessionId(audioSessionId: Int) = Unit

    override fun setAuxEffectInfo(auxEffectInfo: AuxEffectInfo) = Unit

    // Tunneling needs an AudioTrack, which is exactly what must be avoided
    override fun enableTunnelingV21() = Unit

    override fun disableTunneling() = Unit

    override fun setVolume(volume: Float) {
        gain = volume
        applyGain()
    }

    // The player's volume (mute) times the app's software volume for DACs without hardware volume
    private fun applyGain() {
        val effective = gain * manager.softwareGain
        if (effective == appliedGain) {
            return
        }
        runStream {
            it.setSoftwareGain(effective)
            appliedGain = effective
        }
    }

    override fun flush() {
        pending = null
        accepted = false
        stage.limit(0)
        handledEndOfStream = false
        sonicEndQueued = false
        resetPositionTracking()
        if (sonicActive) {
            sonic.flush()
        }
        runStream {
            it.flush()
            if (playing) it.play() else it.pause()
        }
    }

    override fun experimentalFlushWithoutAudioTrackRelease() = flush()

    override fun reset() {
        flush()
        dropStream()
        pendingFormat = inputFormat ?: pendingFormat
        playing = false
    }

    override fun release() = reset()

    private fun bytesPerSample(encoding: Int) = when (encoding) {
        C.ENCODING_PCM_16BIT -> 2
        C.ENCODING_PCM_24BIT -> 3
        C.ENCODING_PCM_32BIT -> 4
        else -> 0
    }

    private fun resetPositionTracking() {
        segments.clear()
        queuedFrames = 0
        needsSync = true
        positionAdvancingReported = false
    }

    private fun hasUnwrittenData() = pending?.hasRemaining() == true || stage.hasRemaining()

    private fun effectiveSpeed() = if (sonicActive) parameters.speed else 1f

    private fun mediaUsAt(frame: Long): Long {
        val segment = segments.lastOrNull { it.startFrame <= frame } ?: segments.first()
        val seconds = (frame - segment.startFrame).toDouble() / wireRate
        return segment.startMediaUs + (seconds * 1_000_000 * segment.speed).toLong()
    }

    // Takes a new input buffer; the stage is empty at this point
    private fun accept(buffer: ByteBuffer, presentationTimeUs: Long) {
        updateSonic()
        val speed = effectiveSpeed()
        if (needsSync || segments.isEmpty()) {
            segments.add(Segment(queuedFrames, presentationTimeUs, speed))
            needsSync = false
        } else if (segments.last().speed != speed) {
            segments.add(Segment(queuedFrames, mediaUsAt(queuedFrames), speed))
        }
        buffer.order(ByteOrder.LITTLE_ENDIAN)
        if (sonicActive) {
            sonic.queueInput(buffer)
            pending = sonic.output
        } else {
            pending = buffer
        }
        accepted = true
    }

    private fun updateSonic() {
        val resample = wireRate != sampleRate
        val shouldBeActive = inputBytesPerSample == 2 &&
            (resample || parameters.speed != 1f || parameters.pitch != 1f)
        if (shouldBeActive) {
            if (!sonicActive || sonicSpeed != parameters.speed || sonicPitch != parameters.pitch ||
                sonicOutputRate != wireRate
            ) {
                try {
                    sonic.setSpeed(parameters.speed)
                    sonic.setPitch(parameters.pitch)
                    sonic.setOutputSampleRateHz(wireRate)
                    sonic.configure(
                        AudioProcessor.AudioFormat(sampleRate, inputChannels, C.ENCODING_PCM_16BIT)
                    )
                    sonic.flush()
                    sonicSpeed = parameters.speed
                    sonicPitch = parameters.pitch
                    sonicOutputRate = wireRate
                    sonicActive = true
                } catch (e: AudioProcessor.UnhandledAudioFormatException) {
                    Log.w(TAG, "Speed/pitch change is not possible for this format", e)
                    sonicActive = false
                }
            }
        } else if (sonicActive) {
            sonicActive = false
            sonic.reset()
        }
    }

    // Switches to a new input format once the old one has fully played
    private fun applyPendingFormat(): Boolean {
        val format = pendingFormat ?: return true
        val old = inputFormat
        val changed = old == null || old.sampleRate != format.sampleRate ||
            old.channelCount != format.channelCount || old.pcmEncoding != format.pcmEncoding
        if (changed && stream != null) {
            val current = stream!!
            try {
                if (!handledEndOfStream) {
                    current.drain()
                    handledEndOfStream = true
                }
                if (!current.isDrained) {
                    return false
                }
            } catch (e: DacException) {
                Log.w(TAG, "Draining before format change failed", e)
            }
            dropStream()
            handledEndOfStream = false
        }
        inputFormat = format
        pendingFormat = null
        inputBytesPerSample = bytesPerSample(format.pcmEncoding)
        inputChannels = format.channelCount
        sampleRate = format.sampleRate
        if (changed) {
            sonicActive = false
            sonic.reset()
        }
        return true
    }

    // True when a stream is open and usable
    private fun ensureStream(): Boolean {
        val session = manager.session
        if (stream != null) {
            val bound = boundSession
            val state = bound?.state?.value
            if (session == null || session !== bound || state == DacState.LOST || state == DacState.CLOSED) {
                Log.w(TAG, "USB DAC went away, dropping the stream")
                dropStream()
            }
        }
        if (stream != null) {
            if (handledEndOfStream) {
                // A new stream of audio follows the previous one
                handledEndOfStream = false
                runStream {
                    it.flush()
                    if (playing) it.play() else it.pause()
                }
                resetPositionTracking()
            }
            return stream != null
        }
        if (session == null || sampleRate == 0) {
            manager.sinkStatus = if (session == null) "waiting for the DAC session" else "waiting for a format"
            return false
        }
        return openStream(session)
    }

    private fun openStream(session: DacSession): Boolean {
        wireRate = chooseWireRate(session)
        manager.sinkStatus = "opening $sampleRate Hz -> $wireRate Hz"
        val inputBits = inputBytesPerSample * 8
        val depths = session.capabilities.pcmBitDepths.ifEmpty { listOf(inputBits) }
        val candidates = depths.filter { it >= inputBits }.sorted() + depths.filter { it < inputBits }.sortedDescending()
        var format: StreamFormat? = null
        var failure: DacException? = null
        for (bits in candidates) {
            try {
                format = session.negotiate(StreamRequest.pcm(wireRate, 2, bits))
                break
            } catch (e: DacException) {
                failure = e
                Log.w(TAG, "Negotiating $wireRate Hz / $bits bit failed: ${e.code}", e)
                manager.sinkStatus = "negotiate $wireRate Hz / $bits bit failed: ${e.code}"
                if (e.code == DacErrorCode.DEVICE_LOST || e.code == DacErrorCode.INVALID_STATE) {
                    manager.reportStreamError("${e.code}: ${e.message}")
                    return false
                }
            }
        }
        if (format == null) {
            throw fail("No supported USB DAC format for $wireRate Hz", failure)
        }
        try {
            val opened = session.openStream(format)
            Log.i(TAG, "Opened USB DAC stream: $format")
            // A new stream starts by itself once enough audio is buffered
            if (playing) opened.play() else opened.pause()
            stream = opened
            manager.activeStream = opened
            manager.sinkStatus = "streaming $sampleRate Hz -> $wireRate Hz"
            appliedGain = 1f
            applyGain()
        } catch (e: DacException) {
            if (e.code == DacErrorCode.DEVICE_LOST || e.code == DacErrorCode.INVALID_STATE) {
                Log.w(TAG, "Opening the USB DAC stream failed: ${e.code}", e)
                manager.reportStreamError("${e.code}: ${e.message}")
                return false
            }
            throw fail("Could not open the USB DAC stream", e)
        }
        boundSession = session
        wireFormat = format
        wireSubslotBytes = format.subslotBytes
        wireFrameBytes = format.bytesPerFrame
        wireValidMask = if (format.validBits >= 32) -1 else -1 shl (32 - format.validBits)
        fastCopy = inputBits == 16 && inputChannels == 2 && wireSubslotBytes == 2 && format.validBits == 16
        val capacity = STAGE_BYTES / wireFrameBytes * wireFrameBytes
        if (stage.capacity() != capacity) {
            stage = ByteBuffer.allocateDirect(capacity)
        }
        stage.clear().limit(0)
        resetPositionTracking()
        failures = 0
        return true
    }

    private fun fail(message: String, cause: Throwable?): AudioSink.InitializationException {
        Log.e(TAG, message, cause)
        val detail = (cause as? DacException)?.let { "${it.code}: ${it.message}" } ?: cause?.message
        manager.reportStreamError(if (detail == null) message else "$message ($detail)")
        val format = inputFormat ?: Format.Builder().build()
        return AudioSink.InitializationException(0, sampleRate, inputChannels, 0, format, false, cause as? Exception)
    }

    private fun dropStream() {
        val old = stream
        stream = null
        if (manager.activeStream === old) {
            manager.activeStream = null
        }
        boundSession = null
        wireFormat = null
        pending = null
        accepted = false
        stage.limit(0)
        resetPositionTracking()
        try {
            old?.close()
        } catch (e: Exception) {
            Log.w(TAG, "Closing the USB DAC stream failed", e)
        }
    }

    // Runs a stream call; a device failure drops the stream so it is reopened (or stalls) later
    private fun runStream(action: (DacStream) -> Unit) {
        val current = stream ?: return
        try {
            action(current)
        } catch (e: DacException) {
            Log.w(TAG, "USB DAC stream call failed", e)
            dropStream()
        }
    }

    // Moves data from the input to the stream until the stream is full; false if the stream failed
    private fun pump(): Boolean {
        val current = stream ?: return false
        try {
            while (true) {
                if (stage.hasRemaining()) {
                    val taken = current.write(stage)
                    queuedFrames += taken / wireFrameBytes
                    failures = 0
                    if (stage.hasRemaining()) {
                        return true
                    }
                }
                stage.clear()
                val source = pending
                if (source == null || !source.hasRemaining()) {
                    stage.limit(0)
                    return true
                }
                convert(source, stage)
                stage.flip()
                if (!stage.hasRemaining()) {
                    // Only a partial frame is left
                    source.position(source.limit())
                    return true
                }
            }
        } catch (e: DacException) {
            Log.w(TAG, "Writing to the USB DAC failed", e)
            manager.reportStreamError("${e.code}: ${e.message}")
            val lost = e.code == DacErrorCode.DEVICE_LOST || e.code == DacErrorCode.INVALID_STATE
            dropStream()
            if (!lost && ++failures > MAX_FAILURES) {
                throw AudioSink.WriteException(-1, inputFormat ?: Format.Builder().build(), false)
            }
            return false
        }
    }

    private fun convert(source: ByteBuffer, target: ByteBuffer) {
        val inputFrameBytes = inputBytesPerSample * inputChannels
        val frames = min(source.remaining() / inputFrameBytes, target.remaining() / wireFrameBytes)
        if (fastCopy) {
            val limit = source.limit()
            source.limit(source.position() + frames * inputFrameBytes)
            target.put(source)
            source.limit(limit)
            return
        }
        val skipBytes = 4 - wireSubslotBytes
        repeat(frames) {
            val left = readSample(source)
            val right = if (inputChannels == 2) readSample(source) else left
            writeSample(target, left, skipBytes)
            writeSample(target, right, skipBytes)
        }
    }

    // Returns the sample left-justified in 32 bits
    private fun readSample(source: ByteBuffer): Int = when (inputBytesPerSample) {
        2 -> source.short.toInt() shl 16

        3 -> {
            val low = source.get().toInt() and 0xFF
            val mid = source.get().toInt() and 0xFF
            val high = source.get().toInt()
            (low shl 8) or (mid shl 16) or (high shl 24)
        }

        else -> source.int
    }

    // The DAC wants little-endian samples, left-justified in the subslot
    private fun writeSample(target: ByteBuffer, sample: Int, skipBytes: Int) {
        val value = sample and wireValidMask
        for (index in skipBytes until 4) {
            target.put((value ushr (8 * index)).toByte())
        }
    }

    private companion object {
        const val TAG = "UsbDacAudioSink"
        const val STAGE_BYTES = 64 * 1024
        const val MAX_FAILURES = 3
    }
}
