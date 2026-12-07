package dev.usbdac

import androidx.annotation.RestrictTo
import dev.usbdac.internal.Native
import java.util.concurrent.atomic.AtomicBoolean

/** Native-issued logical Player owner; close revokes future operations without waiting for USB I/O. */
@RestrictTo(RestrictTo.Scope.LIBRARY_GROUP)
public class PlayerOriginalOwner private constructor(internal val id: Long) : AutoCloseable {
    private val closed = AtomicBoolean(false)
    public val isRetired: Boolean get() = closed.get() && nativeCall { Native.playerOriginalOwnerRetired(id) }
    override fun close() { if (closed.compareAndSet(false, true)) nativeCall { Native.playerOriginalOwnerRelease(id) } }
    internal fun requireOpen() { check(!closed.get()) { "Player original owner is retired" } }
    public companion object { public fun create(): PlayerOriginalOwner = PlayerOriginalOwner(nativeCall { Native.playerOriginalOwnerCreate() }) }
}

/** Opaque original snapshot and last queue-fenced expected control state. */
@RestrictTo(RestrictTo.Scope.LIBRARY_GROUP)
public class PlayerOriginalControlFence internal constructor(
    internal val owner: PlayerOriginalOwner, internal val writeOwner: Any, public val snapshotId: Long, public val attachmentGeneration: Long,
    public val writeSequence: Long, internal val expectedJson: String,
)

@RestrictTo(RestrictTo.Scope.LIBRARY_GROUP)
public enum class PlayerControlRestoreStatus { RESTORED, UNCHANGED, NOT_PRESENT, EXTERNAL_CHANGE, READ_FAILED, WRITE_OR_READBACK_FAILED, UNAVAILABLE_OR_EXCLUDED }
@RestrictTo(RestrictTo.Scope.LIBRARY_GROUP)
public data class PlayerControlAddress(val protocol: String, val interfaceNumber: Int, val unit: Int, val selector: Int, val channel: Int?)
@RestrictTo(RestrictTo.Scope.LIBRARY_GROUP)
public data class PlayerControlRestoreEntry(val address: PlayerControlAddress, val status: PlayerControlRestoreStatus)
@RestrictTo(RestrictTo.Scope.LIBRARY_GROUP)
public enum class PlayerExternalChangeObservation { READBACK_ONLY }
@RestrictTo(RestrictTo.Scope.LIBRARY_GROUP)
public data class PlayerControlRestoration(val entries: List<PlayerControlRestoreEntry>, val captureCapacityExceeded: Boolean,
    val topologyCovered: Boolean, val externalChangeObservation: PlayerExternalChangeObservation = PlayerExternalChangeObservation.READBACK_ONLY) {
    public val allAcknowledged: Boolean get() = !captureCapacityExceeded && topologyCovered && entries.isNotEmpty() &&
        entries.all { it.status == PlayerControlRestoreStatus.RESTORED || it.status == PlayerControlRestoreStatus.UNCHANGED ||
            it.status == PlayerControlRestoreStatus.NOT_PRESENT }
}

/** Player-only per-open capture authority; ordinary selector opens never consult it. */
@RestrictTo(RestrictTo.Scope.LIBRARY_GROUP)
public class PlayerOriginalOpenScope(
    private val owner: () -> PlayerOriginalOwner,
    private val attachmentGeneration: (DacDeviceInfo) -> Long,
    private val claim: (DacDeviceInfo, Long) -> PlayerOriginalControlFence?,
) {
    internal data class Parameters(val ownerId: Long, val generation: Long, val claimSnapshot: Long)
    internal fun parameters(device: DacDeviceInfo): Parameters {
        val currentOwner = owner().also { it.requireOpen() }
        val generation = attachmentGeneration(device).also { require(it > 0) }
        val previous = claim(device, generation)
        if (previous != null) check(previous.owner === currentOwner && previous.attachmentGeneration == generation)
        return Parameters(currentOwner.id, generation, previous?.snapshotId ?: 0)
    }
}
