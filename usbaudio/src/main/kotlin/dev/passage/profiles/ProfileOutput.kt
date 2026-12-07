package dev.passage.profiles

import dev.usbdac.BitPerfectState
import dev.usbdac.DacErrorCode
import dev.usbdac.DacException
import dev.usbdac.PcmOutput
import dev.usbdac.WriteFormat
import java.nio.ByteBuffer
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicReference
import kotlin.math.pow
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow

/**
 * A [PcmOutput] that applies a [PassageProfile] before the target. It keeps the
 * target's frame counters and buffer depth; only sample values change.
 *
 * A disabled profile is a pass-through and keeps the target's bit-perfect
 * verdict. An enabled profile reports [BitPerfectState.NotVerified] because the
 * samples were changed; [transportBitPerfect] still exposes what the USB
 * transport itself says, for [PassageProfiles.describeSignalPath].
 */
public class ProfileOutput internal constructor(
    private val target: PcmOutput,
    public val format: WriteFormat,
    initialProfile: PassageProfile,
    internal val processor: ProfileProcessor?,
    transport: StateFlow<BitPerfectState> = target.bitPerfect,
) : PcmOutput, PlayerPcmProfileStage {
    /** A processor built by [updateProfile], waiting for the next [write]. */
    private val update = AtomicReference<ProfileProcessor?>(null)

    @Volatile
    private var current: PassageProfile = initialProfile

    /** The profile being applied; [updateProfile] changes it at the next write. */
    public val profile: PassageProfile get() = current
    private val lock = Any()
    private val closed = AtomicBoolean(false)
    private val pending: ByteBuffer = ByteBuffer.allocateDirect(CHUNK_BYTES).also { it.limit(0) }
    private val frameBytes: Int = format.bytesPerFrame
    private var draining = false
    private var targetDrained = false
    private var playerControlled = false
    private var playerEpoch = 1L
    private var playerSequence = 0L
    private var processingGeneration = 1L
    private var playerIngested = 0L
    private var playerAccepted = 0L
    private var playerCertain = target is dev.usbdac.DacStream
    private var playerFailed = false

    internal fun enablePlayerControl() = synchronized(lock) { check(!closed.get() && playerIngested == 0L); playerControlled = true }
    override fun profileProgress(): PlayerPcmProfileProgress = synchronized(lock) {
        val accepted = playerAccepted.takeIf { playerCertain }
        PlayerPcmProfileProgress(playerEpoch, playerSequence, playerIngested, playerIngested,
            (pending.remaining() + frameBytes - 1) / frameBytes, accepted, processingGeneration, playerCertain && !playerFailed)
    }
    override fun processOwned(input: ByteBuffer): PlayerPcmProfileResult = synchronized(lock) {
        check(playerControlled && !playerFailed)
        playerSequence = Math.addExact(playerSequence, 1L)
        val before = input.position()
        val limit = input.limit()
        val bounded = CHUNK_BYTES / frameBytes * frameBytes
        input.limit(minOf(limit, before + minOf(input.remaining(), bounded)))
        val failure = try { write(input); null } catch (error: Throwable) { error } finally { input.limit(limit) }
        if (failure != null) playerFailed = true
        val consumed = input.position() - before
        PlayerPcmProfileResult(consumed, profileProgress(), failure)
    }
    override fun pumpOwned(maxFrames: Int): Unit = synchronized(lock) {
        check(playerControlled && !playerFailed && maxFrames > 0)
        playerSequence = Math.addExact(playerSequence, 1L)
        if (pending.hasRemaining()) {
            val oldLimit = pending.limit()
            val bytes = minOf((oldLimit - pending.position()).toLong(), maxFrames.toLong() * frameBytes.toLong()).toInt()
            pending.limit(pending.position() + bytes)
            try { writeChild(pending) } finally { pending.limit(oldLimit) }
        }
        if (draining && !pending.hasRemaining() && !targetDrained) { target.drain(); targetDrained = true }
    }
    override fun cancelOwned(epoch: Long): Unit = synchronized(lock) {
        check(playerControlled && epoch == playerEpoch)
        flush()
    }
    private fun writeChild(buffer: ByteBuffer): Int {
        if (!playerControlled) return target.write(buffer)
        playerSequence = Math.addExact(playerSequence, 1L)
        val stream = target as? dev.usbdac.DacStream
        if (stream == null) {
            val written = target.write(buffer)
            playerCertain = false
            return written
        }
        if (!buffer.isDirect) { playerCertain = false; return stream.write(buffer) }
        val receipt = stream.playerWriteReceipt(buffer)
        if (!receipt.acceptanceCertain || receipt.acceptedBytes % frameBytes != 0) {
            playerCertain = false
            throw DacException(DacErrorCode.INVALID_STATE, "profile target acceptance is uncertain")
        }
        playerAccepted = Math.addExact(playerAccepted, (receipt.acceptedBytes / frameBytes).toLong())
        receipt.failure?.let { throw it }
        return receipt.acceptedBytes
    }

    /** The transport's verdict, not the profile's and not a lower wrapper's conversion. */
    public val transportBitPerfect: StateFlow<BitPerfectState> = transport

    /** Always not verified while the profile is enabled: samples were changed. */
    private val personalized: MutableStateFlow<BitPerfectState>? =
        if (processor != null) MutableStateFlow(personalizedVerdict(initialProfile)) else null

    override val bitPerfect: StateFlow<BitPerfectState> = personalized ?: target.bitPerfect

    /** The stages actually applied, or empty when the profile is disabled. */
    public val stages: List<ProfileStageInfo> get() = processor?.stages ?: emptyList()

    /** Live counters; null when the profile is disabled or the output is closed. */
    public fun stats(): ProfileStats? = if (closed.get()) null else processor?.stats()

    /** A profile from [updateProfile] is waiting for the next write or fading in. */
    public val isCrossfading: Boolean
        get() = update.get() != null || (!closed.get() && processor?.isCrossfading == true)

    public val effectivePreampDb: Float get() = stats()?.effectivePreampDb ?: 0f
    public val peakGainDb: Float get() = stats()?.peakGainDb ?: 0f
    public val clippedSamples: Long get() = stats()?.clippedSamples ?: 0L
    public val invalidSamples: Long get() = stats()?.invalidSamples ?: 0L
    public val customized: Boolean get() = stats()?.customized ?: false
    public val bassBoostDb: Float get() = stats()?.bassBoostDb ?: 0f
    public val trebleBoostDb: Float get() = stats()?.trebleBoostDb ?: 0f
    public val requestedMaxGainDb: Float? get() = stats()?.requestedMaxGainDb
    public val clampedBands: Int get() = stats()?.clampedBands ?: 0

    /** The graph of the exact final cascade, including boosts and preamp. */
    public fun curve(points: Int = 128): ProfileCurve =
        if (closed.get()) flatCurve(points) else processor?.curve(points) ?: flatCurve(points)

    /**
     * Changes the profile while audio plays, without a click. The new processor
     * is built here, on the calling thread (call it off the audio thread); the
     * writer picks it up lock-free at its next [write] and crossfades to it over
     * 20 ms, after settling its filters on the most recent input. Changes that
     * arrive faster than the writer runs replace each other: only the latest is
     * applied.
     *
     * Only an output wrapped with an enabled profile has a processor to change.
     * A disabled [profile] turns the processing into a pass-through, but the
     * output keeps reporting [BitPerfectState.NotVerified]; wrap the target again
     * to get its bit-perfect verdict back.
     */
    public fun updateProfile(profile: PassageProfile): Unit {
        checkOpen()
        if (processor == null) {
            throw DacException(
                DacErrorCode.INVALID_STATE,
                "this output was wrapped with a disabled profile; wrap the target again to enable one",
            )
        }
        val next = PassageProfiles.processor(format, profile)
        update.getAndSet(next)?.close()
        if (closed.get()) update.getAndSet(null)?.close()
    }

    override fun write(buffer: ByteBuffer): Int = synchronized(lock) {
        checkOpen()
        if (draining) throw DacException(DacErrorCode.INVALID_STATE, "the output is drained; flush before writing")
        val processor = processor ?: return writeChild(buffer).also { playerIngested = Math.addExact(playerIngested, (it / frameBytes).toLong()) }
        adoptUpdate(processor)
        if (buffer.remaining() < frameBytes) return 0
        if (!playerControlled) pumpPending()
        if (pending.hasRemaining()) return 0
        var total = 0
        while (buffer.remaining() >= frameBytes) {
            val room = target.writableBytes
            if (room < frameBytes) break
            val wanted = minOf(buffer.remaining(), room, CHUNK_BYTES)
            val take = wanted - wanted % frameBytes
            if (take <= 0) break
            pending.clear()
            val slice = buffer.duplicate().apply { limit(position() + take) }
            pending.put(slice)
            buffer.position(buffer.position() + take)
            pending.flip()
            val processed = processor.process(pending, 0, pending.limit())
            if (processed != pending.limit()) {
                throw DacException(DacErrorCode.INVALID_STATE, "profile processor returned an inconsistent byte count")
            }
            playerIngested = Math.addExact(playerIngested, (take / frameBytes).toLong())
            writeChild(pending)
            total += take
            if (pending.hasRemaining()) break
        }
        total
    }

    override val writableBytes: Int
        get() = synchronized(lock) {
            if (closed.get() || draining) return 0
            if (processor == null) return target.writableBytes
            if (!playerControlled) pumpPending()
            if (pending.hasRemaining()) 0 else target.writableBytes
        }

    override fun play(): Unit = synchronized(lock) {
        checkOpen()
        target.play()
    }

    override fun pause(): Unit = synchronized(lock) {
        checkOpen()
        target.pause()
    }

    override fun flush(): Unit = synchronized(lock) {
        checkOpen()
        processor?.reset()
        pending.limit(0)
        draining = false
        targetDrained = false
        target.flush()
        playerEpoch = Math.addExact(playerEpoch, 1L); playerIngested = 0; playerAccepted = 0
        playerCertain = target is dev.usbdac.DacStream; playerFailed = false
    }

    override fun drain(): Unit = synchronized(lock) {
        checkOpen()
        if (processor == null) {
            target.drain()
            draining = true
            targetDrained = true
            return
        }
        draining = true
        pumpPending()
        if (!pending.hasRemaining() && !targetDrained) {
            target.drain()
            targetDrained = true
        }
    }

    override val isDrained: Boolean
        get() = synchronized(lock) {
            if (closed.get()) return false
            if (processor == null) return target.isDrained
            if (!draining) return false
            if (!playerControlled) pumpPending()
            if (!playerControlled && !pending.hasRemaining() && !targetDrained) {
                target.drain()
                targetDrained = true
            }
            targetDrained && !pending.hasRemaining() && target.isDrained
        }

    override val playedFrames: Long get() = target.playedFrames
    override val latencyFrames: Long
        get() = synchronized(lock) {
            target.latencyFrames + pending.remaining() / frameBytes
        }

    override fun close(): Unit {
        if (!closed.compareAndSet(false, true)) return
        try {
            update.getAndSet(null)?.close()
            processor?.close()
        } finally {
            target.close()
        }
    }

    private fun checkOpen() {
        if (closed.get()) throw DacException(DacErrorCode.INVALID_STATE, "the output is closed")
    }

    /** Hands a processor from [updateProfile] to the playing one. Holds [lock]. */
    private fun adoptUpdate(active: ProfileProcessor) {
        val next = update.getAndSet(null) ?: return
        try {
            active.crossfadeTo(next)
        } catch (error: ProfileException) {
            next.close()
            throw error
        }
        current = next.profile
        processingGeneration = Math.addExact(processingGeneration, 1L)
        personalized?.value = personalizedVerdict(next.profile)
    }

    /** Give the target another chance to take audio it did not accept earlier. */
    private fun pumpPending() {
        if (pending.hasRemaining()) writeChild(pending)
    }

    private fun flatCurve(points: Int): ProfileCurve {
        val count = points.coerceIn(2, 512)
        val frequencies = FloatArray(count) { index ->
            (20.0 * 1000.0.pow(index.toDouble() / (count - 1))).toFloat()
        }
        return ProfileCurve(
            frequenciesHz = frequencies,
            magnitudeDb = FloatArray(count),
            outputDb = FloatArray(count),
            effectivePreampDb = 0f,
            peakGainDb = 0f,
        )
    }

    private companion object {
        const val CHUNK_BYTES = 64 * 1024

        fun personalizedVerdict(profile: PassageProfile): BitPerfectState {
            val what = profile.headphoneCorrection?.profileId
                ?: profile.parametricEq?.let { it.name ?: "parametric EQ" }
                ?: "profile"
            return BitPerfectState.NotVerified(null, "Personalized profile: $what")
        }
    }
}
