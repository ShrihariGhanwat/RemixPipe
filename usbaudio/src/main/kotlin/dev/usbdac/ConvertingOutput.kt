package dev.usbdac

import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.launch
import kotlinx.coroutines.flow.collect
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import java.nio.ByteBuffer

/**
 * A [PcmOutput] that converts what it is given before passing it on to [target], with a
 * [PcmConverter]: the way to play a source the DAC does not run as it is (a rate it refuses, a depth it
 * lacks).
 *
 * The host writes the **source** format ([ConversionPlan.sourceSampleRate], [ConversionPlan.sourceFrameBytes]) and
 * everything the output reports is in source units: [write] takes source bytes, [writableBytes] says how many
 * source bytes the target has room for, and [playedFrames] and [latencyFrames] are source frames
 * (target frames scaled by the rate ratio, plus, for the latency, the audio held in the converter),
 * so a player's position arithmetic is unchanged: `position = start + playedFrames / sourceRate`.
 *
 * ### Bit-perfect
 * [bitPerfect] is the target's when the plan is [ConversionKind.NONE] or [ConversionKind.BIT_EXACT]
 * (widening and repacking keep every value). Otherwise it is
 * [BitPerfectState.NotVerified] with [ConversionPlan.description]: **the stream is not bit-perfect**, and the
 * flag says what was done instead. For [ConversionKind.NONE] the output forwards to the target unless declared padding needs validation.
 *
 * ### Controls
 * [flush] also resets the converter (a seek moves the source: the filter's history belongs to the old position).
 * [drain] converts the resampler's tail and then drains the target; keep polling [isDrained] (or call [writableBytes]),
 * which also moves the tail along when the target had no room for it at the time.
 * [close] closes the target and the converter.
 *
 * ### Threading
 * As for [PcmOutput]: one writer thread, the other calls from any thread (they take the same lock, and
 * do not block for long). A write converts at most what the target has room for, in chunks, on the
 * calling thread.
 */
public class ConvertingOutput @JvmOverloads constructor(
    private var target: PcmOutput,
    private val converter: PcmConverter,
    private val trackWireAcceptance: Boolean = false,
) : PcmOutput, PlayerPcmPump, PlayerPcmOriginProcessor {
    /** What is being done to the audio. */
    public val plan: ConversionPlan get() = converter.plan

    /** Saturated integer samples since the last reset or flush. */
    public val clippedSamples: Long get() = synchronized(lock) { converter.clippedSamples }

    private val lock = Any()
    private var acceptedWireFrames = 0L
    private var globalAcceptedWireFrames = 0L
    private var playerSourceFrames = 0L
    private var playerProcessSequence = 0L
    private var playerOperationSequence = 0L
    private val playerConverterGeneration = nextPlayerConverterGeneration.updateAndGet { Math.addExact(it, 1L) }
    private val playerConverterIdentity = Any()
    private var playerGeneratedFrames = 0L
    private var playerOutputEpoch = 0L
    private var playerContinuationTarget: PlayerPcmContinuationTarget? = null
    private var pendingBlockIdentity: Any = Any()
    private var pendingGlobalStart = 0L
    private var continuationOfferRemaining = 0
    private var wireCountCertain = true
    /** Target frames accepted since the most recent successful flush, when tracking is enabled. */
    public val wireAcceptedFrames: Long? get() = synchronized(lock) {
        if (trackWireAcceptance && wireCountCertain) acceptedWireFrames else null
    }
    private fun writeTarget(buffer: ByteBuffer): Int {
        val physical = target
        val continuation = playerContinuationTarget
        if (continuation != null) {
            check(buffer === pending && continuation.isCurrent())
            val blockIdentity = pendingBlockIdentity
            val position = buffer.position()
            val limit = buffer.limit()
            val block = PlayerPcmGeneratedBlock(buffer, blockIdentity,
                Math.addExact(pendingGlobalStart, (position / targetFrameBytes).toLong()), targetFrameBytes, plan.targetSampleRate,
                position, limit) { !closed && playerTransfer == null && playerContinuationTarget === continuation &&
                    pendingBlockIdentity === blockIdentity && buffer.position() == position && buffer.limit() == limit }
            continuation.prepareWrite(buffer, block)
        }
        if (!trackWireAcceptance) return physical.write(buffer)
        val before = buffer.position()
        val offered = buffer.remaining()
        var certainFailure = false
        val accepted = try {
            if (physical is DacStream && buffer.isDirect) {
                val receipt = physical.playerWriteReceipt(buffer)
                if (!receipt.acceptanceCertain) wireCountCertain = false
                certainFailure = receipt.failure != null && receipt.acceptanceCertain
                receipt.failure?.let { throw it }
                receipt.acceptedBytes
            } else physical.write(buffer)
        } catch (error: Throwable) {
            // The direct native receipt proves failure before enqueue. Other outputs
            // can throw after accepting bytes and have no such contract.
            if (!certainFailure && continuation != null) {
                val receipt = continuation.lastWriteReceipt()
                val delta = buffer.position() - before
                if (receipt != null && receipt.acceptanceCertain && receipt.acceptedBytes == delta &&
                    delta >= 0 && delta <= offered && delta % targetFrameBytes == 0) {
                    acceptedWireFrames = Math.addExact(acceptedWireFrames, (delta / targetFrameBytes).toLong())
                    globalAcceptedWireFrames = Math.addExact(globalAcceptedWireFrames, (delta / targetFrameBytes).toLong())
                    continuationOfferRemaining -= delta / targetFrameBytes
                    certainFailure = true
                }
            }
            if (!certainFailure) wireCountCertain = false
            throw error
        }
        if (accepted < 0 || accepted > offered || accepted % targetFrameBytes != 0 || buffer.position() - before != accepted) {
            wireCountCertain = false
            throw DacException(DacErrorCode.INVALID_STATE, "converter target returned inconsistent frame acceptance")
        }
        if (continuation != null) continuationOfferRemaining -= accepted / targetFrameBytes
        try {
            acceptedWireFrames = Math.addExact(acceptedWireFrames, (accepted / targetFrameBytes).toLong())
            globalAcceptedWireFrames = Math.addExact(globalAcceptedWireFrames, (accepted / targetFrameBytes).toLong())
        } catch (error: ArithmeticException) { wireCountCertain = false; throw error }
        return accepted
    }
    private var playerForceOwnedProcessing = false
    private val passthrough: Boolean get() = plan.kind == ConversionKind.NONE && !plan.requiresPaddingValidation && !playerForceOwnedProcessing
    private val sourceRate = plan.sourceSampleRate.toLong()
    private val targetRate = plan.targetSampleRate.toLong()
    private val sourceFrameBytes = plan.sourceFrameBytes
    private val targetFrameBytes = plan.targetFrameBytes

    // Converted audio the target did not take yet: [position, limit) is pending.
    private val pending: ByteBuffer = ByteBuffer.allocateDirect(maxOf(SCRATCH_BYTES, Math.multiplyExact(plan.minOutputBytes, 4))).also { it.limit(0) }
    private var stage: ByteBuffer? = null
    private var draining = false
    private var tailDone = false
    private var targetDrained = false
    private var closed = false
    private var targetFailure: DacException? = null
    private var playerTransfer: PlayerConverterTransfer? = null
    private var playerControlledPump = false
    private var playerTransformPoisoned = false
    private val playerBitPerfectScope = if (trackWireAcceptance && plan.preservesBitPerfect)
        CoroutineScope(SupervisorJob() + Dispatchers.Unconfined) else null
    private val playerBitPerfectState = if (playerBitPerfectScope != null) MutableStateFlow(target.bitPerfect.value) else null
    private var playerBitPerfectJob: Job? = null
    @Volatile private var playerBitPerfectGeneration = 0L

    private fun observePlayerTarget(output: PcmOutput) {
        val scope = playerBitPerfectScope ?: return
        val stateFlow = playerBitPerfectState ?: return
        val generation = Math.addExact(playerBitPerfectGeneration, 1L)
        playerBitPerfectGeneration = generation
        playerBitPerfectJob?.cancel()
        stateFlow.value = output.bitPerfect.value
        playerBitPerfectJob = scope.launch(start = CoroutineStart.UNDISPATCHED) {
            output.bitPerfect.collect { state ->
                if (playerBitPerfectGeneration == generation) stateFlow.value = state
            }
        }
    }

    internal fun requirePlayerTargetFormat(format: WriteFormat) {
        val sample = org.json.JSONObject(plan.requestJson).getJSONObject("target").getJSONObject("sample")
        val float = sample.getString("kind") == "float"
        val bits = if (float) 32 else sample.getInt("bits")
        val slot = if (float) 4 else sample.getInt("slot_bytes")
        require(format.sampleRate == plan.targetSampleRate && format.counterRateHz == plan.targetSampleRate &&
            format.channels == plan.targetChannels && format.subslotBytes == slot && format.validBits == bits &&
            format.encoding == (if (float) StreamEncoding.PCM_FLOAT32 else StreamEncoding.PCM)) {
            "replacement PCM contract does not match retained converter"
        }
    }

    internal fun startPlayerFramewise(continuation: PlayerPcmContinuationTarget, priorAcceptedFrames: Long) = synchronized(lock) {
        checkOpen()
        require(priorAcceptedFrames >= 0)
        check(trackWireAcceptance && playerSourceFrames == 0L && playerGeneratedFrames == 0L &&
            !pending.hasRemaining() && playerContinuationTarget == null && continuation.output === target && continuation.isCurrent())
        requirePlayerTargetFormat(continuation.format)
        playerForceOwnedProcessing = true
        setPlayerControlledPump(true)
        playerSourceFrames = priorAcceptedFrames
        playerGeneratedFrames = priorAcceptedFrames
        globalAcceptedWireFrames = priorAcceptedFrames
        playerOutputEpoch = 1L
        playerContinuationTarget = continuation
    }

    internal fun setPlayerControlledPump(enabled: Boolean) = synchronized(lock) {
        check(!closed && playerTransfer == null)
        if (enabled && (pending.capacity() > 1_048_576 || pending.capacity() < plan.minOutputBytes))
            throw DacException(DacErrorCode.UNSUPPORTED, "pcmContinuityCapacityUnavailable: converter pending capacity")
        playerControlledPump = enabled
    }

    /** Bind an already admitted Player PCM target before the first source frame is consumed. */
    @androidx.annotation.RestrictTo(androidx.annotation.RestrictTo.Scope.LIBRARY_GROUP)
    public fun bindPlayerGeneratedTarget(continuation: PlayerPcmContinuationTarget): Unit = synchronized(lock) {
        checkOpen()
        check(trackWireAcceptance && !passthrough && playerSourceFrames == 0L && playerGeneratedFrames == 0L &&
            !pending.hasRemaining() && playerContinuationTarget == null && continuation.output === target && continuation.isCurrent())
        requirePlayerTargetFormat(continuation.format)
        setPlayerControlledPump(true)
        playerContinuationTarget = continuation
    }

    override fun hasUnacceptedPlayerPcm(): Boolean = synchronized(lock) {
        pending.hasRemaining() || (!passthrough && plan.resamples && playerSourceFrames > 0 && !tailDone)
    }

    override fun pumpPlayerPcm(maxWireFrames: Int) {
        synchronized(lock) { if (playerControlledPump) playerPump(maxWireFrames) }
    }

    internal fun playerPump(maxWireFrames: Int): PlayerPcmPumpResult = synchronized(lock) {
        checkOpen()
        require(playerControlledPump && maxWireFrames > 0)
        check(!playerTransformPoisoned) { "Player PCM transform has failed" }
        if (continuationOfferRemaining > maxWireFrames)
            return PlayerPcmPumpResult.NeedsBudget(continuationOfferRemaining, playerTransformFrontier())
        playerOperationSequence = Math.addExact(playerOperationSequence, 1L)
        if (!passthrough) pump(maxWireFrames)
        PlayerPcmPumpResult.Advanced(playerTransformFrontier())
    }

    /** Freeze without pumping or finishing the converter. Only one transfer may own it. */
    @androidx.annotation.RestrictTo(androidx.annotation.RestrictTo.Scope.LIBRARY_GROUP)
    internal fun freezeForPlayer(): PlayerConverterTransfer = synchronized(lock) {
        check(!closed)
        check(trackWireAcceptance && wireCountCertain && !playerTransformPoisoned && playerTransfer == null)
        val played = runCatching { target.playedFrames }.getOrNull()
            ?.takeIf { it in 0..acceptedWireFrames }
        PlayerConverterTransfer(this, target, acceptedWireFrames, played).also { playerTransfer = it }
    }

    internal fun retireTransferredTarget(transfer: PlayerConverterTransfer) {
        synchronized(lock) {
            check(playerTransfer === transfer && transfer.state == 0 && !closed)
            transfer.state = 1
        }
        try {
            transfer.oldTarget.close()
        } catch (error: Throwable) {
            synchronized(lock) { transfer.state = 3 }
            throw error
        }
    }

    internal fun cancelTransferred(transfer: PlayerConverterTransfer) {
        synchronized(lock) {
            check(playerTransfer === transfer && transfer.state in 1..3 && !closed)
            closed = true
            transfer.state = 5
            playerTransfer = null
        }
        playerBitPerfectScope?.cancel()
        converter.close()
    }

    internal fun markTransferRetired(transfer: PlayerConverterTransfer) = synchronized(lock) {
        check(playerTransfer === transfer && transfer.state == 1 && !closed)
        transfer.state = 2
    }

    internal fun attachTransferredTarget(transfer: PlayerConverterTransfer, continuation: PlayerPcmContinuationTarget) = synchronized(lock) {
        check(playerTransfer === transfer && transfer.state == 2 && !closed)
        check(!passthrough) { "frame-preserving continuation requires ledger-owned input" }
        target = continuation.output
        targetFailure = null
        playerContinuationTarget = continuation
        continuationOfferRemaining = 0
        observePlayerTarget(continuation.output)
        // Converter tail state belongs to the retained transform; the physical
        // drain request belongs to the retired target.
        targetDrained = false
        transfer.state = 4
        playerTransfer = null
        acceptedWireFrames = 0L
        playerOutputEpoch = Math.addExact(playerOutputEpoch, 1L)
        wireCountCertain = true
    }

    @androidx.annotation.RestrictTo(androidx.annotation.RestrictTo.Scope.LIBRARY_GROUP)
    public fun playerTransformFrontier(): PlayerPcmTransformFrontier = synchronized(lock) {
        val history = if (plan.resamples) Math.addExact(Math.multiplyExact(plan.delayFrames.toLong(), 2L), 1024L) else 0L
        val lower = if (draining && tailDone) playerSourceFrames else (playerSourceFrames - minOf(playerSourceFrames, history))
        PlayerPcmTransformFrontier(playerConverterGeneration, playerOutputEpoch, playerOperationSequence, lower,
            playerGeneratedFrames, globalAcceptedWireFrames.takeIf { wireCountCertain }, draining, tailDone || (passthrough && draining), playerTransformPoisoned)
    }

    @androidx.annotation.RestrictTo(androidx.annotation.RestrictTo.Scope.LIBRARY_GROUP)
    public fun playerProgress(): PlayerPcmProgress = synchronized(lock) {
        PlayerPcmProgress(playerOutputEpoch, playerSourceFrames, playerGeneratedFrames,
            acceptedWireFrames.takeIf { wireCountCertain }, globalAcceptedWireFrames.takeIf { wireCountCertain },
            runCatching { target.playedFrames }.getOrNull()?.takeIf { it in 0..acceptedWireFrames }, pending.remaining() / targetFrameBytes,
            draining, tailDone || (passthrough && draining), targetDrained || (passthrough && draining), playerTransformPoisoned,
            if (plan.resamples) Math.addExact(Math.multiplyExact(plan.delayFrames, 2), 1024) else 0, plan.sourceSampleRate, plan.targetSampleRate,
            plan.sourceFrameBytes, plan.targetFrameBytes)
    }

    override val bitPerfect: StateFlow<BitPerfectState> =
        if (plan.preservesBitPerfect) {
            playerBitPerfectState ?: target.bitPerfect
        } else {
            MutableStateFlow(BitPerfectState.NotVerified(null, plan.description))
        }

    init { observePlayerTarget(target) }

    override fun write(buffer: ByteBuffer): Int = synchronized(lock) {
        checkOpen()
        if (playerControlledPump) playerOperationSequence = Math.addExact(playerOperationSequence, 1L)
        check(!playerControlledPump || !playerTransformPoisoned) { "Player PCM transform has failed" }
        if (passthrough) {
            if (playerControlledPump && draining) throw DacException(DacErrorCode.INVALID_STATE, "the output is drained; flush before writing")
            val accepted = writeTarget(buffer)
            playerSourceFrames = Math.addExact(playerSourceFrames, (accepted / sourceFrameBytes).toLong())
            playerGeneratedFrames = Math.addExact(playerGeneratedFrames, (accepted / targetFrameBytes).toLong())
            return accepted
        }
        if (draining) throw DacException(DacErrorCode.INVALID_STATE, "the output is drained; flush before writing")
        if (!playerControlledPump) pump()
        if (pending.hasRemaining()) return 0
        var total = 0
        val chunkBytes = maxOf(sourceFrameBytes, STAGE_BYTES / sourceFrameBytes * sourceFrameBytes)
        while (buffer.hasRemaining()) {
            pending.clear()
            val input = buffer.duplicate().apply { limit(position() + minOf(remaining(), chunkBytes)) }
            pendingBlockIdentity = Any()
            pendingGlobalStart = playerGeneratedFrames
            val consumed = try {
                val source = if (buffer.isDirect) input else stageFrom(input)
                converter.convert(source, pending).consumed
            } catch (error: Throwable) {
                if (playerControlledPump) playerTransformPoisoned = true
                pending.clear()
                pending.limit(0)
                if (total > 0 && error is DacException && error.code == DacErrorCode.INVALID_ARGUMENT) return total
                throw error
            }
            buffer.position(buffer.position() + consumed)
            pending.flip()
            playerSourceFrames = Math.addExact(playerSourceFrames, (consumed / sourceFrameBytes).toLong())
            playerGeneratedFrames = Math.addExact(playerGeneratedFrames, (pending.remaining() / targetFrameBytes).toLong())
            total += consumed
            if (consumed == 0 && !pending.hasRemaining()) break // a partial frame, or nothing fits
            try { if (playerControlledPump) writePendingOnce(Int.MAX_VALUE) else pump() } catch (error: DacException) {
                targetFailure = error
                if (total > 0) return total
                throw error
            }
            if (pending.hasRemaining()) break // the target is full: the rest waits in `pending`
        }
        total
    }

    override fun processOwnedPcm(input: ByteBuffer): PlayerPcmProcessResult = processPlayer(input)
    override fun originTransformProgress(): PlayerPcmProgress = playerProgress()
    override fun originTransformFrontier(): PlayerPcmTransformFrontier = playerTransformFrontier()

    internal fun processPlayer(input: ByteBuffer): PlayerPcmProcessResult = synchronized(lock) {
        checkOpen()
        check(playerControlledPump && !playerTransformPoisoned && input.isDirect)
        require(input.remaining() % sourceFrameBytes == 0)
        val start = input.position()
        val limit = input.limit()
        val before = playerProgress()
        val beforeFrontier = playerTransformFrontier()
        val sequence = Math.addExact(playerProcessSequence, 1L)
        playerProcessSequence = sequence
        var failure: Throwable? = null
        val returned = try { write(input) } catch (error: Throwable) { failure = error; null }
        val delta = input.position() - start
        val after = playerProgress()
        if (playerTransformPoisoned || delta < 0 || delta > limit - start || delta % sourceFrameBytes != 0 ||
            (returned != null && returned != delta) || after.sourceFrames - before.sourceFrames != (delta / sourceFrameBytes).toLong()) {
            return PlayerPcmProcessResult(null, failure ?: IllegalStateException("transform process receipt is inconsistent"))
        }
        val receipt = PlayerPcmProcessReceipt(playerConverterIdentity, sequence, input, start, limit, delta, before, after, beforeFrontier, playerTransformFrontier())
        PlayerPcmProcessResult(receipt, failure)
    }

    /** Copies the next chunk of a heap buffer into a direct staging buffer, ready to be read. */
    private fun stageFrom(buffer: ByteBuffer): ByteBuffer {
        val staged = stage ?: ByteBuffer.allocateDirect(maxOf(STAGE_BYTES, sourceFrameBytes)).also { stage = it }
        staged.clear()
        val count = minOf(buffer.remaining(), staged.capacity())
        staged.put(buffer.duplicate().apply { limit(position() + count) })
        staged.flip()
        return staged
    }

    override val writableBytes: Int
        get() = synchronized(lock) {
            if (closed || playerTransfer != null) return 0
            checkTarget()
            if (passthrough) return target.writableBytes
            if (draining) return 0
            if (!playerControlledPump) pump()
            val room = target.writableBytes - pending.remaining()
            if (room <= 0) return 0
            val sourceFrames = room / targetFrameBytes * sourceRate / targetRate
            (sourceFrames * sourceFrameBytes).coerceAtMost(Int.MAX_VALUE.toLong()).toInt()
        }

    override fun play() {
        synchronized(lock) {
            checkOpen()
            target.play()
        }
    }

    override fun pause() {
        synchronized(lock) {
            checkOpen()
            target.pause()
        }
    }

    override fun flush() {
        synchronized(lock) {
            checkOpen()
            check(!playerControlledPump || !playerTransformPoisoned) { "Player PCM transform must be recreated after failure" }
            if (!passthrough) {
                try { converter.reset() } catch (error: Throwable) { wireCountCertain = false; throw error }
                pending.clear()
                pending.limit(0)
                draining = false
                tailDone = false
                targetDrained = false
            }
            if (passthrough) draining = false
            try { target.flush() } catch (error: Throwable) { wireCountCertain = false; throw error }
            acceptedWireFrames = 0
            globalAcceptedWireFrames = 0
            playerSourceFrames = 0
            playerGeneratedFrames = 0
            playerOutputEpoch = Math.addExact(playerOutputEpoch, 1L)
            wireCountCertain = true
        }
    }

    override fun drain() {
        synchronized(lock) {
            checkOpen()
            if (playerControlledPump) playerOperationSequence = Math.addExact(playerOperationSequence, 1L)
            check(!playerControlledPump || !playerTransformPoisoned) { "Player PCM transform has failed" }
            if (passthrough) {
                target.drain()
                if (playerControlledPump) draining = true
            } else {
                draining = true
                if (!playerControlledPump) pump()
            }
        }
    }

    override val isDrained: Boolean
        get() = synchronized(lock) {
            if (closed || playerTransfer != null) return false
            checkTarget()
            if (passthrough) return target.isDrained
            if (!playerControlledPump) pump()
            draining && tailDone && targetDrained && !pending.hasRemaining() && target.isDrained
        }

    /** Source frames played since the start or the last [flush]: the target's count scaled by the rate ratio. */
    override val playedFrames: Long
        get() = synchronized(lock) { if (closed) 0 else target.playedFrames * sourceRate / targetRate }

    /**
     * Source frames between the host and the speaker: the target's latency scaled by the rate ratio,
     * the converted audio the target has not taken yet, and what the converter holds back
     * ([ConversionPlan.delayFrames]).
     */
    override val latencyFrames: Long
        get() = synchronized(lock) {
            if (closed) return 0
            if (passthrough) return target.latencyFrames
            val pendingFrames = pending.remaining() / targetFrameBytes
            (target.latencyFrames + pendingFrames) * sourceRate / targetRate + plan.delayFrames
        }

    /** Closes the target and the converter. Safe to call again. */
    override fun close() {
        synchronized(lock) {
            if (closed) return
            closed = true
        }
        playerBitPerfectScope?.cancel()
        try {
            target.close()
        } finally {
            converter.close()
        }
    }

    // ---- helpers (call with `lock` held) ----

    private fun checkOpen() {
        if (closed) throw DacException(DacErrorCode.INVALID_STATE, "the output is closed")
        checkTarget()
        if (playerTransfer != null) throw DacException(DacErrorCode.INVALID_STATE, "converter target is frozen for transfer")
    }

    private fun checkTarget() { targetFailure?.let { throw it } }

    /** Moves converted audio to the target, then the resampler's tail after a [drain], then drains the target. */
    private fun writePendingOnce(maxWireFrames: Int): Int {
        // Standalone outputs historically allow arbitrary byte-prefix writes. The
        // frame-aligned budget applies only to Player receipt accounting.
        if (!trackWireAcceptance && playerContinuationTarget == null) return writeTarget(pending)
        val oldLimit = pending.limit()
        var offeredFrames = minOf(pending.remaining() / targetFrameBytes, maxWireFrames)
        if (playerContinuationTarget != null) {
            val maxTargetFrames = minOf(1024, 65_536 / targetFrameBytes)
            check(maxTargetFrames > 0)
            if (continuationOfferRemaining == 0) continuationOfferRemaining = minOf(offeredFrames, maxTargetFrames)
            if (continuationOfferRemaining > maxWireFrames) return 0
            offeredFrames = minOf(offeredFrames, continuationOfferRemaining)
        }
        pending.limit(pending.position() + offeredFrames * targetFrameBytes)
        return try { writeTarget(pending) } finally { pending.limit(oldLimit) }
    }

    private fun pump(maxWireFrames: Int = Int.MAX_VALUE) {
        var budget = maxWireFrames
        while (true) {
            if (pending.hasRemaining()) {
                if (budget == 0) return
                val accepted = try { writePendingOnce(budget) } catch (error: DacException) { targetFailure = error; throw error }
                budget -= accepted / targetFrameBytes
                if (pending.hasRemaining() || budget == 0) return
            }
            if (!draining) return
            if (!tailDone) {
                if (budget == 0) return
                pending.clear()
                pendingBlockIdentity = Any()
                pendingGlobalStart = playerGeneratedFrames
                // The converter may require more than one pump budget to make
                // progress. Generate into its bounded pending storage, then
                // limit each physical submission above to the caller's budget.
                val produced = try { converter.finish(pending) } catch (failure: Throwable) {
                    if (playerControlledPump) playerTransformPoisoned = true
                    throw failure
                }
                playerGeneratedFrames = Math.addExact(playerGeneratedFrames, (produced / targetFrameBytes).toLong())
                if (produced == 0) {
                    tailDone = true
                    pending.limit(0)
                } else {
                    pending.flip()
                }
                continue
            }
            if (!targetDrained) {
                target.drain()
                targetDrained = true
            }
            return
        }
    }

    public companion object {
        /** Construct a tracked Player converter only after Player allocation preflight. */
        @androidx.annotation.RestrictTo(androidx.annotation.RestrictTo.Scope.LIBRARY_GROUP)
        public fun createForPlayer(target: PcmOutput, plan: ConversionPlan): ConvertingOutput {
            val converter = PcmConverter.createForPlayer(plan)
            return try { ConvertingOutput(target, converter, true) } catch (failure: Throwable) {
                try { converter.close() } catch (close: Throwable) { failure.addSuppressed(close) }
                throw failure
            }
        }

        /** Converted audio held between the converter and the target: about 90 ms of 24-bit stereo at 192 kHz. */
        private val nextPlayerConverterGeneration = java.util.concurrent.atomic.AtomicLong(0L)
        private const val SCRATCH_BYTES = 64 * 1024

        /** Staging buffer for heap buffers. */
        private const val STAGE_BYTES = 64 * 1024
    }
}

/** One-shot ownership token. The issuing SelectedOutput must retire before attachment. */
@androidx.annotation.RestrictTo(androidx.annotation.RestrictTo.Scope.LIBRARY_GROUP)
public class PlayerConverterTransfer internal constructor(
    internal val owner: ConvertingOutput,
    internal val oldTarget: PcmOutput,
    /** Accepted physical frames on the predecessor, independent of successor position. */
    public val predecessorAcceptedWireFrames: Long,
    /** Last predecessor played evidence; null when it was unavailable or inconsistent. */
    public val predecessorPlayedWireFrames: Long?,
) {
    internal var state: Int = 0
    /** Cancel only after physical target close authority has been consumed. */
    public fun cancelAfterRetirement() { owner.cancelTransferred(this) }
    public val targetFormat: WriteFormat get() {
        val plan = owner.plan
        val sample = org.json.JSONObject(plan.requestJson).getJSONObject("target").getJSONObject("sample")
        val float = sample.getString("kind") == "float"
        val bits = if (float) 32 else sample.getInt("bits")
        val slot = if (float) 4 else sample.getInt("slot_bytes")
        return WriteFormat(plan.targetSampleRate, plan.targetChannels, slot, bits, plan.targetSampleRate,
            if (float) StreamEncoding.PCM_FLOAT32 else StreamEncoding.PCM)
    }
    @androidx.annotation.RestrictTo(androidx.annotation.RestrictTo.Scope.LIBRARY_GROUP)
    public fun attach(target: PlayerPcmContinuationTarget): PlayerPcmContinuation {
        check(target.isCurrent()) { "PCM continuation target authority expired" }
        owner.requirePlayerTargetFormat(target.format)
        check(target.isCurrent()) { "PCM continuation target authority changed" }
        owner.attachTransferredTarget(this, target)
        return PlayerPcmContinuation(owner, predecessorAcceptedWireFrames, predecessorPlayedWireFrames)
    }
}

@androidx.annotation.RestrictTo(androidx.annotation.RestrictTo.Scope.LIBRARY_GROUP)
public sealed interface PlayerPcmPumpResult {
    public data class Advanced(val frontier: PlayerPcmTransformFrontier) : PlayerPcmPumpResult
    public data class NeedsBudget(val wireFrames: Int, val frontier: PlayerPcmTransformFrontier) : PlayerPcmPumpResult
}

/** Explicit playback-worker pump; ordinary PcmOutput has no additional requirements. */
@androidx.annotation.RestrictTo(androidx.annotation.RestrictTo.Scope.LIBRARY_GROUP)
public interface PlayerPcmPump {
    public fun pumpPlayerPcm(maxWireFrames: Int)
    public fun hasUnacceptedPlayerPcm(): Boolean = true
}

/** Player-only source-ingestion receipts for a converter owned by an endpoint. */
@androidx.annotation.RestrictTo(androidx.annotation.RestrictTo.Scope.LIBRARY_GROUP)
public interface PlayerPcmOriginProcessor {
    public fun processOwnedPcm(input: ByteBuffer): PlayerPcmProcessResult
    public fun originTransformProgress(): PlayerPcmProgress
    public fun originTransformFrontier(): PlayerPcmTransformFrontier
}

/** Restricted endpoint proof; implementations bind an admitted target and live route transaction. */
@androidx.annotation.RestrictTo(androidx.annotation.RestrictTo.Scope.LIBRARY_GROUP)
public interface PlayerPcmContinuationTarget {
    public val output: PcmOutput
    public val format: WriteFormat
    public fun isCurrent(): Boolean
    public fun prepareWrite(buffer: ByteBuffer, block: PlayerPcmGeneratedBlock)
    public fun lastWriteReceipt(): PlayerPcmWriteReceipt?
}

/** Converter-minted scoped authority over one immutable generated output range. */
@androidx.annotation.RestrictTo(androidx.annotation.RestrictTo.Scope.LIBRARY_GROUP)
public class PlayerPcmGeneratedBlock internal constructor(
    private val buffer: ByteBuffer, private val identity: Any,
    public val globalFrameStart: Long, public val frameBytes: Int, public val sampleRate: Int,
    public val position: Int, public val limit: Int, private val current: () -> Boolean,
) {
    public fun isCurrentFor(offered: ByteBuffer): Boolean = buffer === offered && current()
    public fun storageIdentity(): Any = identity
}

@androidx.annotation.RestrictTo(androidx.annotation.RestrictTo.Scope.LIBRARY_GROUP)
public data class PlayerPcmWriteReceipt(val acceptedBytes: Int, val acceptanceCertain: Boolean)

/** The sole Player writer after a successful transfer; it does not expose the old selected leg. */
@androidx.annotation.RestrictTo(androidx.annotation.RestrictTo.Scope.LIBRARY_GROUP)
public class PlayerPcmContinuation internal constructor(
    private val owner: ConvertingOutput,
    public val predecessorAcceptedWireFrames: Long,
    public val predecessorPlayedWireFrames: Long?,
) {
    public companion object {
        /** Start a frame-preserving Player owner after the predecessor's actual retirement. */
        public fun startFramewise(target: PlayerPcmContinuationTarget, predecessorAccepted: Long,
            predecessorPlayed: Long?): PlayerPcmContinuation {
            require(predecessorAccepted >= 0 && (predecessorPlayed == null || predecessorPlayed in 0..predecessorAccepted))
            val format = target.format
            val layout = if (format.encoding == StreamEncoding.PCM_FLOAT32) PcmLayout.FLOAT_32 else when (format.validBits to format.subslotBytes) {
                16 to 2 -> PcmLayout.PCM_16; 16 to 3 -> PcmLayout.PCM_16_IN_24; 16 to 4 -> PcmLayout.PCM_16_IN_32
                24 to 3 -> PcmLayout.PCM_24_PACKED; 24 to 4 -> PcmLayout.PCM_24_IN_32; 32 to 4 -> PcmLayout.PCM_32
                else -> throw DacException(DacErrorCode.UNSUPPORTED, "pcmContinuityUnavailable: unsupported framewise PCM")
            }
            val source = if (format.encoding == StreamEncoding.PCM_FLOAT32) StreamRequest.pcmFloat32(format.sampleRate, format.channels)
                else StreamRequest.pcm(format.sampleRate, format.channels, format.validBits)
            val plan = ConversionPlan.forPlayer(source, format, ConversionOptions(sourceLayout = layout))
            val owner = ConvertingOutput.createForPlayer(target.output, plan)
            try { owner.startPlayerFramewise(target, predecessorAccepted) } catch (failure: Throwable) {
                try { owner.close() } catch (cleanup: Throwable) { failure.addSuppressed(cleanup) }
                throw failure
            }
            return PlayerPcmContinuation(owner, predecessorAccepted, predecessorPlayed)
        }
    }

    public fun write(input: ByteBuffer): Int = owner.write(input)
    public fun process(input: ByteBuffer): PlayerPcmProcessResult = owner.processPlayer(input)
    public fun pump(maxWireFrames: Int): PlayerPcmPumpResult = owner.playerPump(maxWireFrames)
    public fun progress(): PlayerPcmProgress = owner.playerProgress()
    public fun frontier(): PlayerPcmTransformFrontier = owner.playerTransformFrontier()
    public fun isDrained(): Boolean = owner.isDrained
    public fun play() { owner.play() }
    public fun pause() { owner.pause() }
    public fun drain() { owner.drain() }
    public fun close() { owner.close() }
}

/** Exact source-ingestion receipt; it does not imply physical acceptance. */
@androidx.annotation.RestrictTo(androidx.annotation.RestrictTo.Scope.LIBRARY_GROUP)
public class PlayerPcmProcessReceipt internal constructor(
    private val converterIdentity: Any,
    public val sequence: Long,
    private val offeredBuffer: ByteBuffer,
    public val offeredPosition: Int,
    public val offeredLimit: Int,
    public val consumedBytes: Int,
    public val before: PlayerPcmProgress,
    public val after: PlayerPcmProgress,
    public val beforeFrontier: PlayerPcmTransformFrontier,
    public val afterFrontier: PlayerPcmTransformFrontier,
) {
    public fun isForOfferedBuffer(buffer: ByteBuffer): Boolean = offeredBuffer === buffer
    public fun sameConverter(other: PlayerPcmProcessReceipt): Boolean = converterIdentity === other.converterIdentity
}

@androidx.annotation.RestrictTo(androidx.annotation.RestrictTo.Scope.LIBRARY_GROUP)
public data class PlayerPcmProcessResult(val receipt: PlayerPcmProcessReceipt?, val failure: Throwable?)

/** Numeric dependency frontier sampled under the converter's operation lock. */
@androidx.annotation.RestrictTo(androidx.annotation.RestrictTo.Scope.LIBRARY_GROUP)
public data class PlayerPcmTransformFrontier(
    val converterInstanceGeneration: Long, val outputEpoch: Long, val operationSequence: Long,
    val sourceFutureDependencyLowerBound: Long, val generatedThrough: Long,
    val globallyPhysicallyAcceptedThrough: Long?, val sourceSealed: Boolean,
    val tailComplete: Boolean, val poisoned: Boolean,
)

/** Immutable counters; wire acceptance is null if the physical prefix is uncertain. */
@androidx.annotation.RestrictTo(androidx.annotation.RestrictTo.Scope.LIBRARY_GROUP)
public data class PlayerPcmProgress(
    val outputEpoch: Long,
    val sourceFrames: Long,
    val generatedFrames: Long,
    val acceptedWireFrames: Long?,
    val globalAcceptedWireFrames: Long?,
    val playedWireFrames: Long?,
    val pendingWireFrames: Int,
    val sourceFinishing: Boolean,
    val tailComplete: Boolean,
    val targetDrainRequested: Boolean,
    val transformPoisoned: Boolean,
    val historyFrames: Int,
    val sourceRate: Int,
    val wireRate: Int,
    val sourceFrameBytes: Int,
    val wireFrameBytes: Int,
)
