package dev.usbdac

import dev.usbdac.internal.VolumeBackend
import dev.usbdac.internal.VolumeOp
import dev.usbdac.internal.VolumeWriteQueue
import dev.usbdac.internal.logWarning
import dev.usbdac.internal.VolumeWriteOrigin
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import java.util.concurrent.Executor

/**
 * The DAC's volume as read back from the device.
 *
 * @property db The level in dB. [Double.NEGATIVE_INFINITY] when the DAC reports the UAC silence code
 *   (a CUR of 0x8000, UAC1 §5.2.2.4.3.2 and UAC2 §5.2.5.7.2), and for the silent minimum of a
 *   min-mute or linear-amplitude quirk. [VolumeRange] bounds stay finite.
 * @property fraction Position on the 0..1 curve. 0 is the DAC's minimum; anything above 0 spans
 *   `max(minimum, -80 dB)` to the maximum, linearly in dB, so a DAC whose minimum is -127 dB does
 *   not spend most of a slider on inaudible levels. A level below -80 dB reads as 0.0 but keeps its exact [db].
 * @property muted `null` when the DAC has no writable mute, or its read-back failed.
 */
public data class VolumeState(val db: Double, val fraction: Double, val muted: Boolean?)

@androidx.annotation.RestrictTo(androidx.annotation.RestrictTo.Scope.LIBRARY_GROUP)
public data class PlayerVolumeBoundary(val ownerToken: Any, val sequence: Long, val writeSequenceAtEnqueue: Long,
    val writeSequenceAtReadback: Long, val state: VolumeState,
    val lastLevelWrite: PlayerVolumeObservation?, val lastMuteWrite: PlayerVolumeObservation?)

@androidx.annotation.RestrictTo(androidx.annotation.RestrictTo.Scope.LIBRARY_GROUP)
public data class PlayerVolumeObservation(val ownerToken: Any?, val intentSequence: Long, val enqueueSequence: Long,
    val state: VolumeState?, val failure: Throwable?)

/**
 * What [UsbDac.open] did with the DAC's level before any stream could start
 * (see [DacConfig.startupVolume]). The lists hold one entry per controlled channel, in channel
 * order (a single entry for a DAC with one master control).
 *
 * @property originalDb The level each channel had before the library first touched it, in dB:
 *   what [DacVolume.handBack] restores.
 * @property appliedDb The level each channel has now that the start-up step is done.
 * @property limitDb The quietest original channel. An app that restores a level it remembered for
 *   this DAC should not go above it without the user's action: it is how loud the DAC itself was
 *   when it connected.
 * @property attenuated [appliedDb] is below [originalDb] on some channel.
 * @property clampedToMinimum The ceiling was below the DAC's minimum, so the channels went to the minimum.
 * @property maxDb The ceiling that was asked for; `null` for [StartupVolume.Keep].
 */
public data class StartupVolumeReport(
    val originalDb: List<Double>,
    val appliedDb: List<Double>,
    val limitDb: Double,
    val attenuated: Boolean,
    val clampedToMinimum: Boolean,
    val maxDb: Double?,
)

/**
 * The volume control a [DacVolume] drives now.
 *
 * @property range The range of the control, in dB.
 * @property hasMute Every Feature Unit of the route has a writable mute.
 * @property startup What the start-up step did on this route, before anything could play through it.
 */
public data class VolumeControlInfo(
    val range: VolumeRange,
    val hasMute: Boolean,
    val startup: StartupVolumeReport,
)

/**
 * The DAC's hardware volume (the volume and mute of the Feature Units on the stream's playback
 * paths, driven together; see docs/sdk/controls.md).
 *
 * This is the volume to use with direct USB output: it changes the level in the DAC and leaves
 * the samples untouched, so the stream stays bit-perfect. Android's system volume does not
 * reach a direct USB stream.
 *
 * It works with or without a stream, for as long as the [DacSession] is open.
 *
 * ### The route follows the stream
 * The Feature Units the volume drives are the ones on the paths of the stream in use, so a stream
 * that plays to another terminal can change them. The handle follows: after each stream opens,
 * [control] (and [range], [hasMute], [startup] and [state]) describe the route that stream
 * installed. [control] is `null` while the stream's terminal has no usable volume; writes then fail
 * with [DacEvent.VolumeWriteFailed], and [range], [hasMute] and [startup] keep the last route's
 * values. [knownState] is `null` whenever the level of the route in use is not known: there is no
 * route, or the new route's level could not be read. A UI that shows a level should show
 * [knownState]; [state] is then never quieter than the route may play (see [state]).
 *
 * ### Threading
 * [setDb], [setFraction], [step] and [setMute] return at once from any thread, including the main
 * thread. Each is a USB control transfer (milliseconds, up to a 1 s timeout), so the writes are
 * queued and run one at a time on a library thread. A burst of absolute values collapses to its
 * last value, which is always applied, so a slider can call [setFraction] on every move. A failed
 * write is reported as [DacEvent.VolumeWriteFailed] on [DacSession.events]. After the session is
 * closed these calls do nothing. [refresh] and [handBack] block; call them off the main thread.
 */
public class DacVolume internal constructor(
    private val backend: VolumeBackend,
    range: VolumeRange,
    hasMute: Boolean,
    initial: VolumeState,
    startup: StartupVolumeReport,
    executor: Executor,
    private val onWriteFailed: (DacException) -> Unit,
) {
    private val deviceLock = Any()
    private val mutableState = MutableStateFlow(initial)
    private val mutableKnownState = MutableStateFlow<VolumeState?>(initial)
    private val mutableControl = MutableStateFlow<VolumeControlInfo?>(VolumeControlInfo(range, hasMute, startup))

    @Volatile
    private var lastControl = VolumeControlInfo(range, hasMute, startup)

    /** The control the volume drives now, or `null` while the stream's terminal has none. */
    public val control: StateFlow<VolumeControlInfo?> get() = mutableControl

    /** Whether there is a usable control now ([control] is not `null`). */
    public val available: Boolean get() = mutableControl.value != null

    /** The range of the control, in dB (the last route's while [control] is `null`). */
    public val range: VolumeRange get() = lastControl.range

    /** The DAC has a writable mute on every unit of the route (the last route's while [control] is `null`). */
    public val hasMute: Boolean get() = lastControl.hasMute

    /**
     * What the library did with the DAC's level before anything could play through the route
     * (the last route's while [control] is `null`).
     */
    public val startup: StartupVolumeReport get() = lastControl.startup
    private val mutablePlayerObservation = MutableStateFlow<PlayerVolumeObservation?>(null)
    @Volatile private var lastPlayerLevelWrite: PlayerVolumeObservation? = null
    @Volatile private var lastPlayerMuteWrite: PlayerVolumeObservation? = null
    private val playerWriteSequence = java.util.concurrent.atomic.AtomicLong()
    private val playerEnqueueLock = Any()
    @Volatile private var trackedOriginalFence: PlayerOriginalControlFence? = null

    @Volatile
    private var closed = false

    private val queue = VolumeWriteQueue(executor) { op ->
        if (op is VolumeOp.Barrier) {
            if (closed) op.cancel() else op.run()
        } else if (!closed) {
            try {
                val result = synchronized(deviceLock) {
                    val checked = checkOriginalBeforeOwnedWrite(op.origin()?.ownerToken)
                    val applied = apply(op)
                    finishOriginalOwnedWrite(checked, op is VolumeOp.SetDb || op is VolumeOp.SetFraction || op is VolumeOp.Step, op is VolumeOp.SetMute)
                    applied
                }
                recordPlayerWrite(op, result, null)
                publish(result)
            } catch (error: DacException) {
                recordPlayerWrite(op, null, error)
                onWriteFailed(error)
            } catch (error: RuntimeException) {
                recordPlayerWrite(op, null, error)
                onWriteFailed(DacException(DacErrorCode.UNKNOWN, error.message ?: error.toString(), error))
            }
        }
    }

    /**
     * The last level read back from the DAC. It follows this library's writes, [refresh], and,
     * while a stream is open, a change the DAC reports on its status interrupt endpoint (a knob or
     * button, see [DacEvent.VolumeChanged]). A knob on a DAC that reports nothing is only noticed
     * by [refresh].
     *
     * After a stream installs another route whose level cannot be read, or the DAC reports a change
     * whose read-back fails, this is the route's loudest level ([VolumeRange.maxDb], fraction 1.0,
     * `muted` `null`), never the earlier level, which may be quieter than the DAC plays now;
     * [knownState] is then `null`. While there
     * is no route ([control] is `null`), this keeps the last level read and [knownState] is `null`.
     */
    public val state: StateFlow<VolumeState> get() = mutableState
    @get:androidx.annotation.RestrictTo(androidx.annotation.RestrictTo.Scope.LIBRARY_GROUP)
    public val playerObservations: StateFlow<PlayerVolumeObservation?> get() = mutablePlayerObservation

    /**
     * The level of the route in use as read back from the DAC, or `null` while it is not known:
     * no route is installed, the route a stream installed could not be read, or the DAC reported a
     * change that could not be read back. It becomes known
     * again with the next write, [refresh] or reported change. Equal to [state] whenever it is not
     * `null`.
     */
    public val knownState: StateFlow<VolumeState?> get() = mutableKnownState

    /** The level the DAC had before the library first changed it, if every channel agreed. */
    public val originalDb: Double? get() = backend.originalDb()

    /** Sets the level in dB. Clamped to [range] and snapped to the nearest step the DAC supports. */
    public fun setDb(db: Double) {
        synchronized(playerEnqueueLock) { queue.submit(VolumeOp.SetDb(db, origin(null, 0))) }
    }

    /** Sets the level on the 0..1 curve described at [VolumeState.fraction]. */
    public fun setFraction(fraction: Double) {
        synchronized(playerEnqueueLock) { queue.submit(VolumeOp.SetFraction(fraction.coerceIn(0.0, 1.0), origin(null, 0))) }
    }

    /**
     * Moves the level by 1/[steps] of the 0..1 curve (a [steps] of 0 or less means [DEFAULT_STEPS]),
     * and by at least one DAC step, up (`direction` > 0) or down (`direction` < 0). At either end the level stays. Repeated
     * identical steps are merged, and at most a bounded number wait behind a slow write.
     */
    public fun step(direction: Int, steps: Int = DEFAULT_STEPS) {
        if (direction == 0) return
        val size = if (steps <= 0) DEFAULT_STEPS else steps.coerceAtMost(MAX_STEPS)
        synchronized(playerEnqueueLock) { queue.submit(VolumeOp.Step(if (direction > 0) 1 else -1, size, 1, origin(null, 0))) }
    }

    /** Mutes or unmutes. Does nothing useful when [hasMute] is false: the write fails and is reported. */
    public fun setMute(muted: Boolean) {
        synchronized(playerEnqueueLock) { queue.submit(VolumeOp.SetMute(muted, origin(null, 0))) }
    }

    private fun origin(owner: Any?, sequence: Long) = VolumeWriteOrigin(owner, sequence, playerWriteSequence.incrementAndGet())
    private fun VolumeOp.origin(): VolumeWriteOrigin? = when (this) {
        is VolumeOp.SetDb -> origin
        is VolumeOp.SetFraction -> origin
        is VolumeOp.Step -> origin
        is VolumeOp.SetMute -> origin
        is VolumeOp.Barrier -> null
    }
    private fun recordPlayerWrite(op: VolumeOp, state: VolumeState?, failure: Throwable?) {
        val origin = op.origin() ?: return
        val observation = PlayerVolumeObservation(origin.ownerToken, origin.intentSequence, origin.enqueueSequence, state, failure)
        if (op is VolumeOp.SetMute) lastPlayerMuteWrite = observation else lastPlayerLevelWrite = observation
        mutablePlayerObservation.value = observation
    }

    @androidx.annotation.RestrictTo(androidx.annotation.RestrictTo.Scope.LIBRARY_GROUP)
    public fun setPlayerDb(owner: Any, sequence: Long, db: Double) {
        synchronized(playerEnqueueLock) { queue.submit(VolumeOp.SetDb(db, origin(owner, sequence))) }
    }
    @androidx.annotation.RestrictTo(androidx.annotation.RestrictTo.Scope.LIBRARY_GROUP)
    public fun setPlayerMute(owner: Any, sequence: Long, muted: Boolean) {
        synchronized(playerEnqueueLock) { queue.submit(VolumeOp.SetMute(muted, origin(owner, sequence))) }
    }

    /** Reads the level from the DAC (blocking) and updates [state]. Use it to notice a physical knob. */
    public fun refresh(): VolumeState = synchronized(deviceLock) {
        checkOpen()
        backend.get().also(::publish)
    }

    /** Queue-fenced hardware readback. The caller polls completion and enforces its deadline. */
    /** Capture the sealed native Player original and the initial queue-fenced current state. */
    @androidx.annotation.RestrictTo(androidx.annotation.RestrictTo.Scope.LIBRARY_GROUP)
    public fun capturePlayerOriginal(owner: PlayerOriginalOwner, generation: Long, writeOwner: Any): java.util.concurrent.CompletableFuture<PlayerOriginalControlFence> =
        originalControlOperation { sequence ->
            owner.requireOpen(); require(generation > 0)
            val id = backend.playerOriginalId(owner.id, generation)
            val current = org.json.JSONObject(backend.playerOriginalControls(owner.id, id, generation))
            PlayerOriginalControlFence(owner, writeOwner, id, generation, sequence, buildOriginalFence(current, null, false, false)).also { trackedOriginalFence = it }
        }

    /** Compare a fresh exclusive-session read against the retained owned fence. */
    @androidx.annotation.RestrictTo(androidx.annotation.RestrictTo.Scope.LIBRARY_GROUP)
    public fun refreshPlayerOriginal(previous: PlayerOriginalControlFence, explicitLevel: Boolean = false,
        explicitMute: Boolean = false): java.util.concurrent.CompletableFuture<PlayerOriginalControlFence> =
        originalControlOperation { sequence ->
            previous.owner.requireOpen()
            val current = org.json.JSONObject(backend.playerOriginalControls(previous.owner.id, previous.snapshotId, previous.attachmentGeneration))
            val effective = trackedOriginalFence?.takeIf { it.owner === previous.owner && it.snapshotId == previous.snapshotId } ?: previous
            PlayerOriginalControlFence(previous.owner, previous.writeOwner, previous.snapshotId, previous.attachmentGeneration, sequence,
                buildOriginalFence(current, org.json.JSONObject(effective.expectedJson), explicitLevel, explicitMute)).also { trackedOriginalFence = it }
        }

    @androidx.annotation.RestrictTo(androidx.annotation.RestrictTo.Scope.LIBRARY_GROUP)
    public fun currentPlayerOriginalFence(): PlayerOriginalControlFence? = trackedOriginalFence

    private fun checkOriginalBeforeOwnedWrite(writeOwner: Any?): PlayerOriginalControlFence? {
        val previous = trackedOriginalFence ?: return null
        if (writeOwner == null || previous.writeOwner !== writeOwner) return null
        return try {
            val current = org.json.JSONObject(backend.playerOriginalControls(previous.owner.id, previous.snapshotId, previous.attachmentGeneration))
            PlayerOriginalControlFence(previous.owner, previous.writeOwner, previous.snapshotId, previous.attachmentGeneration,
                previous.writeSequence, buildOriginalFence(current, org.json.JSONObject(previous.expectedJson), false, false)).also { trackedOriginalFence = it }
        } catch (_: Exception) { trackedOriginalFence = null; null }
    }
    private fun finishOriginalOwnedWrite(previous: PlayerOriginalControlFence?, level: Boolean, mute: Boolean) {
        if (previous == null) return
        try {
            val current = org.json.JSONObject(backend.playerOriginalControls(previous.owner.id, previous.snapshotId, previous.attachmentGeneration))
            trackedOriginalFence = PlayerOriginalControlFence(previous.owner, previous.writeOwner, previous.snapshotId, previous.attachmentGeneration,
                playerWriteSequence.get(), buildOriginalFence(current, org.json.JSONObject(previous.expectedJson), false, false, level, mute))
        } catch (_: Exception) { trackedOriginalFence = null }
    }

    /** Preserve a positively observed external change even if the value later returns. */
    @androidx.annotation.RestrictTo(androidx.annotation.RestrictTo.Scope.LIBRARY_GROUP)
    public fun excludePlayerOriginalControls(level: Boolean, mute: Boolean) {
        if (!level && !mute) return
        synchronized(playerEnqueueLock) {
            val sequence = playerWriteSequence.incrementAndGet()
            val op = VolumeOp.Barrier(run = {
                val prior = trackedOriginalFence ?: return@Barrier
                val json = org.json.JSONObject(prior.expectedJson)
                val routes = json.getJSONArray("controls")
                for (index in 0 until routes.length()) {
                    val route = routes.getJSONObject(index)
                    if (level) {
                        val channels = route.getJSONArray("channels")
                        for (channel in 0 until channels.length()) channels.getJSONObject(channel).put("restore", false)
                    }
                    if (mute) route.put("restoreMute", false)
                }
                trackedOriginalFence = PlayerOriginalControlFence(prior.owner, prior.writeOwner, prior.snapshotId,
                    prior.attachmentGeneration, sequence, json.toString())
            }, cancel = {})
            queue.submit(op)
        }
    }

    /** Compare again and restore raw controls on the same serialized control worker. */
    @androidx.annotation.RestrictTo(androidx.annotation.RestrictTo.Scope.LIBRARY_GROUP)
    public fun restorePlayerOriginal(fence: PlayerOriginalControlFence, expectedRevision: Long,
        revisionCurrent: () -> Boolean): java.util.concurrent.CompletableFuture<PlayerControlRestoration> =
        originalControlOperation { sequence ->
            fence.owner.requireOpen(); require(expectedRevision >= 0)
            check(sequence == fence.writeSequence && revisionCurrent()) { "Player original restoration fence changed" }
            val result = org.json.JSONObject(backend.playerRestoreOriginal(fence.owner.id, fence.snapshotId,
                fence.attachmentGeneration, fence.expectedJson))
            check(revisionCurrent() && playerWriteSequence.get() == sequence) { "Player original restoration revision changed" }
            val controls = ArrayList<PlayerControlRestoreEntry>()
            fun status(value: String): PlayerControlRestoreStatus = when (value) {
                "restored" -> PlayerControlRestoreStatus.RESTORED
                "unchanged" -> PlayerControlRestoreStatus.UNCHANGED
                "not_present" -> PlayerControlRestoreStatus.NOT_PRESENT
                "external_change" -> PlayerControlRestoreStatus.EXTERNAL_CHANGE
                "read_failed" -> PlayerControlRestoreStatus.READ_FAILED
                "write_or_readback_failed" -> PlayerControlRestoreStatus.WRITE_OR_READBACK_FAILED
                else -> PlayerControlRestoreStatus.UNAVAILABLE_OR_EXCLUDED
            }
            val routes = result.getJSONArray("controls")
            for (index in 0 until routes.length()) {
                val route = routes.getJSONObject(index); val entries = route.getJSONArray("channels")
                val protocol = route.getString("protocol"); val intf = route.getInt("interface"); val unit = route.getInt("unit")
                for (channel in 0 until entries.length()) {
                    val item = entries.getJSONObject(channel)
                    controls.add(PlayerControlRestoreEntry(PlayerControlAddress(protocol, intf, unit, route.getInt("volumeSelector"), item.getInt("channel")), status(item.getString("status"))))
                }
                controls.add(PlayerControlRestoreEntry(PlayerControlAddress(protocol, intf, unit, route.getInt("muteSelector"),
                    if (route.isNull("muteChannel")) null else route.getInt("muteChannel")), status(route.getString("muteStatus"))))
            }
            PlayerControlRestoration(controls, result.optBoolean("captureCapacityExceeded", true), result.optBoolean("topologyCovered", false))
        }

    private fun <T> originalControlOperation(block: (Long) -> T): java.util.concurrent.CompletableFuture<T> {
        val future = java.util.concurrent.CompletableFuture<T>()
        synchronized(playerEnqueueLock) {
            val sequence = playerWriteSequence.get()
            val op = VolumeOp.Barrier(run = {
                if (!future.isDone) try {
                    val value = synchronized(deviceLock) {
                        checkOpen(); check(playerWriteSequence.get() == sequence) { "Player control fence changed" }
                        block(sequence).also { check(playerWriteSequence.get() == sequence) { "Player control fence changed" } }
                    }
                    future.complete(value)
                } catch (failure: Throwable) { future.completeExceptionally(failure) }
            }, cancel = { future.completeExceptionally(DacException(DacErrorCode.INVALID_STATE, "Player original control operation cancelled")) })
            try { queue.submit(op) } catch (failure: Throwable) { future.completeExceptionally(failure) }
        }
        return future
    }

    @androidx.annotation.RestrictTo(androidx.annotation.RestrictTo.Scope.LIBRARY_GROUP)
    public fun readPlayerBoundary(ownerToken: Any, sequence: Long): java.util.concurrent.CompletableFuture<PlayerVolumeBoundary> {
        val future = java.util.concurrent.CompletableFuture<PlayerVolumeBoundary>()
        synchronized(playerEnqueueLock) {
        val begin = playerWriteSequence.get()
        val op = VolumeOp.Barrier(run = {
            if (!future.isDone) try {
                val observed = refresh()
                future.complete(PlayerVolumeBoundary(ownerToken, sequence, begin, playerWriteSequence.get(), observed,
                    lastPlayerLevelWrite, lastPlayerMuteWrite))
            } catch (failure: Throwable) { future.completeExceptionally(failure) }
        }, cancel = { future.completeExceptionally(DacException(DacErrorCode.INVALID_STATE, "volume boundary was cancelled")) })
        try { queue.submit(op) } catch (failure: Throwable) { future.completeExceptionally(failure) }
        }
        return future
    }

    @androidx.annotation.RestrictTo(androidx.annotation.RestrictTo.Scope.LIBRARY_GROUP)
    public fun playerWriteSequence(): Long = playerWriteSequence.get()

    /** Invalidate an in-flight Player fence when intent changes without a physical write. */
    @androidx.annotation.RestrictTo(androidx.annotation.RestrictTo.Scope.LIBRARY_GROUP)
    public fun invalidatePlayerFence() { synchronized(playerEnqueueLock) { playerWriteSequence.incrementAndGet() } }

    /** Apply a fenced Player intent on the serialized worker, without dropping queued writes. */
    @androidx.annotation.RestrictTo(androidx.annotation.RestrictTo.Scope.LIBRARY_GROUP)
    public fun applyPlayerBoundary(owner: Any, intentSequence: Long, expectedSequence: Long, expectedState: VolumeState, db: Double,
        muted: Boolean?): java.util.concurrent.CompletableFuture<PlayerVolumeBoundary> {
        require(db.isFinite() && db in range.minDb..range.maxDb)
        val future = java.util.concurrent.CompletableFuture<PlayerVolumeBoundary>()
        synchronized(playerEnqueueLock) {
            if (playerWriteSequence.get() != expectedSequence) {
                future.completeExceptionally(DacException(DacErrorCode.INVALID_STATE, "volume intent fence changed"))
                return future
            }
            val tagged = origin(owner, intentSequence)
            val op = VolumeOp.Barrier(run = {
                if (!future.isDone) try {
                    val state = synchronized(deviceLock) {
                        checkOpen()
                        val checkedOriginal = checkOriginalBeforeOwnedWrite(owner)
                        if (playerWriteSequence.get() != tagged.enqueueSequence) throw DacException(DacErrorCode.INVALID_STATE, "volume intent fence changed")
                        var value = backend.get()
                        if (kotlin.math.abs(value.db - expectedState.db) > range.resDb.coerceAtLeast(0.01) || value.muted != expectedState.muted)
                            throw DacException(DacErrorCode.VOLUME_UNAVAILABLE, "hardware level changed after boundary readback")
                        if (kotlin.math.abs(value.db - db) > range.resDb.coerceAtLeast(0.01)) value = backend.setDb(db)
                        if (muted != null && hasMute && value.muted != muted) backend.setMute(muted)
                        val confirmed = backend.get()
                        if (playerWriteSequence.get() != tagged.enqueueSequence || kotlin.math.abs(confirmed.db - db) > range.resDb.coerceAtLeast(0.01) ||
                            muted != null && hasMute && confirmed.muted != muted)
                            throw DacException(DacErrorCode.VOLUME_UNAVAILABLE, "volume intent could not be confirmed")
                        finishOriginalOwnedWrite(checkedOriginal, true, muted != null && hasMute)
                        confirmed
                    }
                    recordPlayerWrite(VolumeOp.SetDb(db, tagged), state, null)
                    if (muted != null && hasMute) recordPlayerWrite(VolumeOp.SetMute(muted, tagged), state, null)
                    mutableState.value = state
                    future.complete(PlayerVolumeBoundary(owner, intentSequence, tagged.enqueueSequence, tagged.enqueueSequence, state,
                        lastPlayerLevelWrite, lastPlayerMuteWrite))
                } catch (failure: Throwable) {
                    recordPlayerWrite(VolumeOp.SetDb(db, tagged), null, failure)
                    future.completeExceptionally(failure)
                }
            }, cancel = { future.completeExceptionally(DacException(DacErrorCode.INVALID_STATE, "volume intent cancelled")) })
            try { queue.submit(op) } catch (failure: Throwable) { future.completeExceptionally(failure) }
        }
        return future
    }

    /** Apply a retained logical level before a newly opened session is exposed to playback. */
    @JvmSynthetic
    public fun applyInitialHandoff(db: Double, muted: Boolean?): VolumeState = synchronized(deviceLock) {
        require(db.isFinite() && db in range.minDb..range.maxDb)
        checkOpen()
        queue.clear()
        var state = backend.get()
        if (kotlin.math.abs(state.db - db) > range.resDb.coerceAtLeast(0.01)) state = backend.setDb(db)
        if (muted != null && hasMute && state.muted != muted) state = backend.setMute(muted)
        state = backend.get()
        mutableState.value = state
        state
    }

    /**
     * Writes the original level back (blocking) and forgets it. Pending writes are dropped first.
     * Returns whether a level was written. [DacSession.close] does this by default.
     */
    public fun handBack(): Boolean {
        queue.clear()
        return synchronized(deviceLock) {
            checkOpen()
            backend.handBack()
        }
    }

    internal fun close() {
        closed = true
        queue.clear()
    }

    /** The level [state] shows was not read from the DAC (a route whose first read failed). */
    internal fun markLevelUnknown() {
        mutableKnownState.value = null
    }

    /** VOL-10: a [DacEvent.VolumeChanged] the native side sent (a write, or a change the DAC reported). */
    internal fun observe(state: VolumeState) {
        if (!closed) publish(state)
    }

    /**
     * VOL-10 (whole-Low-wave review): the DAC reported a change and the native re-read failed, so
     * the native side forgot its level (`volume_hw.rs` `refresh_notified_volume`). [state] becomes
     * the route's upper bound and [knownState] `null`, as for a route whose first read fails
     * (VOL2-4 residual): the older level may be quieter than the DAC now plays.
     */
    internal fun observeLevelUnknown() {
        if (closed) return
        mutableState.value = unknownLevel(lastControl.range)
        mutableKnownState.value = null
    }

    /** A level read back from the DAC: shown, and known. */
    private fun publish(state: VolumeState) {
        mutableState.value = state
        mutableKnownState.value = state
    }

    /**
     * VOL2-4 (second grounding pass): reads the control the native side has installed now (a
     * stream picks its own route, `stream_open.rs` then `refresh_stream_volume_control`) and, when
     * there is one, its level, so [range], [hasMute], [startup] and [state] describe the route in
     * use. Blocking; the session calls it after a stream opens.
     *
     * VOL2-4 residual: when the level read fails, the previous route's level is not kept on show
     * (it may be quieter than the new route plays). [state] becomes the new route's upper bound
     * ([unknownLevel]) and [knownState] `null`, as the native side counts a level it could not read
     * at the louder bound (docs/sdk/decisions-volume.md). Without a route, [knownState] is `null`.
     */
    internal fun followRoute() {
        synchronized(deviceLock) {
            if (closed) return
            val now = backend.control()
            if (now != null) {
                lastControl = now
                try {
                    publish(backend.get())
                } catch (error: DacException) {
                    logWarning("reading the volume of the new route failed", error)
                    mutableState.value = unknownLevel(now.range)
                    mutableKnownState.value = null
                }
            } else {
                mutableKnownState.value = null
            }
            mutableControl.value = now
        }
    }

    private fun checkOpen() {
        if (closed) throw DacException(DacErrorCode.INVALID_STATE, "the session is closed")
    }

    private fun apply(op: VolumeOp): VolumeState = when (op) {
        is VolumeOp.SetDb -> backend.setDb(op.db)
        is VolumeOp.SetFraction -> backend.setFraction(op.fraction)
        is VolumeOp.SetMute -> backend.setMute(op.muted)
        is VolumeOp.Step -> {
            var result = backend.step(op.direction, op.steps)
            repeat(op.count - 1) { result = backend.step(op.direction, op.steps) }
            result
        }
        is VolumeOp.Barrier -> error("barrier cannot be applied as a volume write")
    }

    public companion object {
        /** Default size of a [step]: 1/16 of the curve. */
        public const val DEFAULT_STEPS: Int = 16

        private const val MAX_STEPS = 255
    }
}

/**
 * The session's volume handle after a stream opened (VOL2-4): [current] follows the route
 * installed now, or, when the session had none, a handle is made if a stream's own discovery found
 * one. Once made, the same handle is kept, so a collector of its flows keeps working.
 */
internal fun followVolumeRoute(
    current: DacVolume?,
    backend: VolumeBackend,
    executor: Executor,
    onWriteFailed: (DacException) -> Unit,
): DacVolume? {
    if (current != null) {
        current.followRoute()
        return current
    }
    val control = backend.control() ?: return null
    // VOL2-4 residual: a route whose first read fails still gets its handle, at its upper bound.
    val initial = try {
        backend.get()
    } catch (error: DacException) {
        logWarning("reading the volume of the route failed", error)
        null
    }
    return DacVolume(
        backend = backend,
        range = control.range,
        hasMute = control.hasMute,
        initial = initial ?: unknownLevel(control.range),
        startup = control.startup,
        executor = executor,
        onWriteFailed = onWriteFailed,
    ).also { if (initial == null) it.markLevelUnknown() }
}

/**
 * The event a session publishes for one native device event, after its volume handle has seen it
 * (VOL-10): a [DacEvent.VolumeChanged] updates [volume]; a VOLUME_LEVEL_UNKNOWN (type 10, the DAC
 * reported a change whose read-back failed) marks [volume]'s level unknown and is not published,
 * since no level was read.
 */
internal fun sessionDeviceEvent(type: Int, a: Long, b: Double, message: String?, volume: DacVolume?): DacEvent? {
    if (type == EventType.VOLUME_LEVEL_UNKNOWN) {
        volume?.observeLevelUnknown()
        return null
    }
    val event = decodeEvent(type, a, b, message)
    if (event is DacEvent.VolumeChanged) volume?.observe(event.state)
    return event
}

/**
 * What [DacVolume.state] shows for a route whose level could not be read: its loudest level, so a
 * display is never quieter than the DAC may play, with the mute state unknown.
 */
internal fun unknownLevel(range: VolumeRange): VolumeState =
    VolumeState(db = range.maxDb, fraction = 1.0, muted = null)
private fun buildOriginalFence(current: org.json.JSONObject, previous: org.json.JSONObject?, explicitLevel: Boolean, explicitMute: Boolean,
    ownedLevelWrite: Boolean = false, ownedMuteWrite: Boolean = false): String {
    val routes = current.getJSONArray("controls")
    require(routes.length() <= 32)
    val oldRoutes = previous?.optJSONArray("controls")
    fun routeKey(route: org.json.JSONObject): String = "${route.getInt("interface")}:${route.getInt("unit")}:${route.getString("protocol")}:${route.optInt("volumeSelector", -1)}:${route.optInt("muteSelector", -1)}:${route.opt("muteChannel")}:${route.opt("ranges") }"
    val prior = HashMap<String, org.json.JSONObject>()
    if (oldRoutes != null) for (index in 0 until oldRoutes.length()) oldRoutes.getJSONObject(index).let { prior[routeKey(it)] = it }
    for (index in 0 until routes.length()) {
        val route = routes.getJSONObject(index)
        val old = prior[routeKey(route)]
        val topology = route.optBoolean("topologyMatches", false)
        val oldChannels = old?.optJSONArray("channels")
        val channels = route.getJSONArray("channels")
        require(channels.length() <= 32)
        for (channelIndex in 0 until channels.length()) {
            val channel = channels.getJSONObject(channelIndex)
            val number = channel.getInt("channel")
            val oldChannel = if (oldChannels == null) null else (0 until oldChannels.length()).asSequence()
                .map(oldChannels::getJSONObject).firstOrNull { it.getInt("channel") == number }
            val known = topology && channel.optBoolean("originalKnown", false) && !channel.isNull("currentRaw")
            val unchanged = oldChannel != null && oldChannel.optBoolean("restore", false) && !oldChannel.isNull("currentRaw") &&
                oldChannel.getInt("currentRaw") == channel.optInt("currentRaw", Int.MIN_VALUE)
            channel.put("restore", known && (previous == null || explicitLevel || unchanged || ownedLevelWrite && oldChannel?.optBoolean("restore", false) == true))
        }
        val muteKnown = topology && route.optBoolean("originalMuteKnown", false) && !route.isNull("currentMute")
        val muteUnchanged = old != null && old.optBoolean("restoreMute", false) && !old.isNull("currentMute") &&
            old.getBoolean("currentMute") == route.optBoolean("currentMute")
        route.put("restoreMute", muteKnown && (previous == null || explicitMute || muteUnchanged || ownedMuteWrite && old?.optBoolean("restoreMute", false) == true))
    }
    return current.toString().also { require(it.length <= 65_536) }
}
