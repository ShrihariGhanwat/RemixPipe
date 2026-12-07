package dev.usbdac.internal

import java.util.concurrent.Executor

/** One pending change of the DAC's volume controls. */
internal sealed interface VolumeOp {
    data class SetDb(val db: Double, val origin: VolumeWriteOrigin? = null) : VolumeOp
    data class SetFraction(val fraction: Double, val origin: VolumeWriteOrigin? = null) : VolumeOp

    /** [count] presses of [direction] by 1/[steps] of the curve, merged. */
    data class Step(val direction: Int, val steps: Int, val count: Int, val origin: VolumeWriteOrigin? = null) : VolumeOp
    data class SetMute(val muted: Boolean, val origin: VolumeWriteOrigin? = null) : VolumeOp
    data class Barrier(val run: () -> Unit, val cancel: () -> Unit) : VolumeOp
}

internal data class VolumeWriteOrigin(val ownerToken: Any?, val intentSequence: Long, val enqueueSequence: Long)

/**
 * Serialises writes to the DAC without ever making the caller wait.
 *
 * At most one write is in flight, on [executor]. What arrives meanwhile is merged so the
 * queue stays short and the final value is always applied:
 *
 * - an absolute level (dB or fraction) replaces everything pending that would set the level,
 *   because only its result is observable;
 * - a step merges into a pending identical step (up to [maxPendingSteps] presses), and
 *   otherwise waits behind what is pending, so a held key is not dropped;
 * - a mute request replaces a pending one; mute and level are independent controls.
 */
internal class VolumeWriteQueue(
    private val executor: Executor,
    private val maxPendingSteps: Int = 32,
    private val write: (VolumeOp) -> Unit,
) {
    private val lock = Any()
    private val pending = ArrayDeque<VolumeOp>()
    private var draining = false

    /** Queues [op]; returns at once. */
    fun submit(op: VolumeOp) {
        val start = synchronized(lock) {
            merge(op)
            if (draining) false else { draining = true; true }
        }
        if (start) try { executor.execute(::drain) } catch (failure: Throwable) {
            val cancelled = synchronized(lock) {
                draining = false
                pending.filterIsInstance<VolumeOp.Barrier>().also { pending.clear() }
            }
            cancelled.forEach { it.cancel() }
            throw failure
        }
    }

    /** Drops what has not started yet. A write already in flight completes. */
    fun clear() {
        val cancelled = synchronized(lock) { pending.filterIsInstance<VolumeOp.Barrier>().also { pending.clear() } }
        cancelled.forEach { it.cancel() }
    }

    private fun merge(op: VolumeOp) {
        // A barrier divides the queue into epochs: later slider coalescing cannot erase
        // a write that the boundary readback is required to observe.
        val barrier = pending.indexOfLast { it is VolumeOp.Barrier }
        val prefix = if (barrier >= 0) pending.take(barrier + 1) else emptyList()
        val suffix = if (barrier >= 0) pending.drop(barrier + 1).toMutableList() else pending.toMutableList()
        when (op) {
            is VolumeOp.SetDb, is VolumeOp.SetFraction ->
                suffix.removeAll { it !is VolumeOp.SetMute }
            is VolumeOp.SetMute ->
                suffix.removeAll { it is VolumeOp.SetMute }
            is VolumeOp.Step -> {
                val last = suffix.lastOrNull { it !is VolumeOp.SetMute }
                if (last is VolumeOp.Step && last.direction == op.direction && last.steps == op.steps &&
                    last.origin?.ownerToken === op.origin?.ownerToken && last.origin?.intentSequence == op.origin?.intentSequence) {
                    val index = suffix.lastIndexOf(last)
                    suffix[index] = last.copy(count = minOf(last.count + op.count, maxPendingSteps), origin = op.origin)
                    pending.clear(); pending.addAll(prefix); pending.addAll(suffix)
                    return
                }
            }
            is VolumeOp.Barrier -> Unit
        }
        suffix.add(op)
        pending.clear(); pending.addAll(prefix); pending.addAll(suffix)
    }

    private fun drain() {
        while (true) {
            val next = synchronized(lock) {
                val head = pending.removeFirstOrNull()
                if (head == null) draining = false
                head
            } ?: return
            write(next)
        }
    }
}
