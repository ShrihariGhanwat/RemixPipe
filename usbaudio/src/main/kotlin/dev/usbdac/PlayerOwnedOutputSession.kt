package dev.usbdac

import androidx.annotation.RestrictTo
import kotlinx.coroutines.flow.StateFlow

@RestrictTo(RestrictTo.Scope.LIBRARY_GROUP)
public sealed interface PlayerOpenCleanup {
    public data object NoResources : PlayerOpenCleanup
    public data class Receipt(val state: StateFlow<UsbHostHandBack>) : PlayerOpenCleanup
    public data class Unresolved(val cause: Throwable) : PlayerOpenCleanup
}

/** Only exact receipts or an SDK-issued no-resource witness settle a failed physical open. */
@RestrictTo(RestrictTo.Scope.LIBRARY_GROUP)
public fun playerOpenCleanup(failure: Throwable, attachment: DacDeviceInfo): PlayerOpenCleanup {
    val all = sequenceOf(failure, *failure.suppressed).toList()
    val session = all.filterIsInstance<UsbHostSessionHandBack>().singleOrNull()
    if (session != null && session.session.info.device.deviceId == attachment.device.deviceId &&
        session.session.info.deviceName == attachment.deviceName) return PlayerOpenCleanup.Receipt(session.session.usbHandBack)
    val open = all.filterIsInstance<UsbHostOpenHandBack>().singleOrNull()
    if (open != null && open.attachment.device.deviceId == attachment.device.deviceId &&
        open.attachment.deviceName == attachment.deviceName) return PlayerOpenCleanup.Receipt(open.state)
    val none = all.filterIsInstance<UsbHostOpenNoResources>().singleOrNull()
    if (none != null && none.attachment.device.deviceId == attachment.device.deviceId &&
        none.attachment.deviceName == attachment.deviceName && all.none { it is OutputRetirementException }) return PlayerOpenCleanup.NoResources
    return PlayerOpenCleanup.Unresolved(failure)
}

/** Private Player bridge. Ordinary selector clients retain the normal SelectedOutput lifecycle. */
@RestrictTo(RestrictTo.Scope.LIBRARY_GROUP)
public class PlayerOwnedOutputSession internal constructor(
    private val selector: OutputSelector,
    selected: SelectedOutput,
    private val ownerToken: Any,
) {
    private val lock = Any()
    private var current = selected
    private var leg: RetainedPlayerLeg? = null
    private var busy = false
    private var retiring = false
    private var converterTransfer: PlayerConverterTransfer? = null

    /** Revoke an adopted, unwrapped frame-preserving leg after exact failure-prefix settlement. */
    public fun freezeFailedFramewise(selected: SelectedOutput, mutationEpoch: Long): Boolean = synchronized(lock) {
        if (busy || retiring || leg != null || selected !== current) return false
        if (!selected.revokeFailedFramewiseForPlayer(ownerToken, mutationEpoch)) return false
        retiring = true
        true
    }
    public fun retireFailedFramewise(beforeSessionClose: (() -> Unit)? = null): StateFlow<UsbHostHandBack> {
        val selected = synchronized(lock) { check(retiring && !busy && converterTransfer == null); busy = true; current }
        try {
            selector.playerRelease(this, selected, ownerToken, keep = true, beforeSessionClose = beforeSessionClose)
            return checkNotNull(selected.session).usbHandBack
        } finally { synchronized(lock) { busy = false } }
    }

    public fun freezeConverter(selected: SelectedOutput, mutationEpoch: Long): PlayerConverterTransfer? = synchronized(lock) {
        if (busy || retiring || leg != null || selected !== current) return null
        selected.freezePlayerConverter(ownerToken, mutationEpoch)?.also {
            converterTransfer = it
            retiring = true
        }
    }

    public fun retireConverter(transfer: PlayerConverterTransfer, beforeSessionClose: (() -> Unit)? = null): StateFlow<UsbHostHandBack> {
        val selected = synchronized(lock) {
            check(retiring && !busy && converterTransfer === transfer)
            busy = true
            current
        }
        try {
            selector.playerRetireConverter(this, selected, ownerToken, transfer, beforeSessionClose)
            return checkNotNull(selected.session).usbHandBack
        } finally { synchronized(lock) { busy = false } }
    }

    public fun completeConverterRetirement(transfer: PlayerConverterTransfer): Boolean {
        val selected = synchronized(lock) {
            check(retiring && !busy && converterTransfer === transfer)
            val state = current.session?.usbHandBack?.value
            if (!(state == UsbHostHandBack.Released || state is UsbHostHandBack.Detached && state.detail == null)) return false
            busy = true
            current
        }
        try {
            selector.playerReleaseComplete(this, selected)
            check(selected.completePlayerConverterRetirement(ownerToken, transfer))
            synchronized(lock) { converterTransfer = null }
            return true
        } finally { synchronized(lock) { busy = false } }
    }

    /** Final Player close: stop the writer, run the fenced restoration, then close the session with KEEP. */
    public fun retireFinalWithOriginal(beforeSessionClose: () -> Unit): StateFlow<UsbHostHandBack> {
        val selected = synchronized(lock) {
            check(!busy && !retiring && leg == null && current.revokeFinalForPlayer(ownerToken))
            busy = true; retiring = true; current
        }
        try {
            selector.playerRelease(this, selected, ownerToken, keep = true, beforeSessionClose = beforeSessionClose)
            return checkNotNull(selected.session).usbHandBack
        } finally { synchronized(lock) { busy = false } }
    }

    /** A sink-issued witness must additionally prove its input and adapter tails are complete. */
    public fun beginTransition(selected: SelectedOutput, boundary: PlayerTerminalBoundary): RetainedPlayerLeg {
        synchronized(lock) {
            check(!busy && !retiring && leg == null && selected === current && boundary.output === selected)
            busy = true
        }
        try {
            selector.playerBegin(this, selected, ownerToken, boundary)
            return synchronized(lock) { RetainedPlayerLeg(this, selected, boundary).also { leg = it } }
        } finally { synchronized(lock) { busy = false } }
    }

    /** Reuse is deliberately limited to a plain stream with the identical producer format. */
    public fun commitExactReuse(retained: RetainedPlayerLeg, nextFormat: WriteFormat): SelectedOutput {
        synchronized(lock) {
            check(!busy && !retiring && leg === retained && retained.owner === this)
            check(retained.output.format == nextFormat)
            busy = true
        }
        try {
            val replacement = selector.playerCommitExact(this, retained.output, ownerToken)
            synchronized(lock) { current = replacement; leg = null }
            return replacement
        } finally { synchronized(lock) { busy = false } }
    }

    /** Reconfigure only an unwrapped, unnamed PCM stream; all other chains require reopen. */
    public fun reconfigurePlainPcm(retained: RetainedPlayerLeg, next: StreamRequest, candidates: List<StreamRequest>): PlayerPcmReconfiguration {
        synchronized(lock) {
            check(!busy && !retiring && leg === retained && retained.owner === this)
            busy = true
        }
        try {
            val result = selector.playerReconfigurePlain(this, retained.output, ownerToken, next, candidates)
            if (result is PlayerPcmReconfiguration.Replaced) synchronized(lock) {
                current = result.output
                leg = null
            }
            return result
        } finally { synchronized(lock) { busy = false } }
    }

    /** Keep selector ownership until the exact session reports terminal USB host release. */
    public fun releaseKeepingLevel(retained: RetainedPlayerLeg): StateFlow<UsbHostHandBack> {
        synchronized(lock) {
            check(!busy && !retiring && leg === retained && retained.owner === this)
            busy = true
            retiring = true
        }
        try {
            selector.playerRelease(this, retained.output, ownerToken, keep = true)
            return checkNotNull(retained.output.session).usbHandBack
        } finally { synchronized(lock) { busy = false } }
    }

    /** Cancel an adoption before any leg was revoked. */
    public fun cancelAdoption(): Boolean {
        val selected = synchronized(lock) {
            if (busy || retiring || leg != null) return false
            busy = true
            current
        }
        return try { selector.playerCancelAdoption(this, selected, ownerToken) }
        finally { synchronized(lock) { busy = false } }
    }

    /** Final retirement of an abandoned retained leg under the session's hand-back policy. */
    public fun finish(retained: RetainedPlayerLeg): StateFlow<UsbHostHandBack> {
        synchronized(lock) {
            check(!busy && !retiring && leg === retained && retained.owner === this)
            busy = true; retiring = true
        }
        try {
            selector.playerRelease(this, retained.output, ownerToken, keep = false)
            return checkNotNull(retained.output.session).usbHandBack
        } finally { synchronized(lock) { busy = false } }
    }

    public fun completeRelease() {
        val old = synchronized(lock) { check(retiring && !busy); current }
        selector.playerReleaseComplete(this, old)
        synchronized(lock) { leg = null }
    }

    internal fun outputClosed(selected: SelectedOutput, success: Boolean): Boolean = synchronized(lock) {
        if (selected !== current) false else {
            retiring = true
            if (!success) leg = null
            true
        }
    }
}

@RestrictTo(RestrictTo.Scope.LIBRARY_GROUP)
public class RetainedPlayerLeg internal constructor(
    internal val owner: PlayerOwnedOutputSession,
    internal val output: SelectedOutput,
    public val boundary: PlayerTerminalBoundary,
)

@RestrictTo(RestrictTo.Scope.LIBRARY_GROUP)
public sealed interface PlayerPcmReconfiguration {
    public data object NeedsPhysicalReopen : PlayerPcmReconfiguration
    /** A rollback or unmatched format remains paused and must not receive successor bytes. */
    public data class Replaced(val output: SelectedOutput, val rollbackCause: DacException?,
        val successorFormatAccepted: Boolean) : PlayerPcmReconfiguration
}

/** Identity and accepted counters captured after the sink's terminal drain checks. */
@RestrictTo(RestrictTo.Scope.LIBRARY_GROUP)
public data class PlayerTerminalBoundary(
    val output: SelectedOutput,
    val outputToken: Any,
    val revision: Long,
    val mutationEpoch: Long,
    val acceptedFrames: Long,
    val wireAcceptedFrames: Long?,
)
