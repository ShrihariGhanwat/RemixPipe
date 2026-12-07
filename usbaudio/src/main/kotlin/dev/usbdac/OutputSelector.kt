package dev.usbdac

import android.content.Context
import dev.usbdac.internal.AAudioOffer
import dev.usbdac.internal.AndroidOutputPlatform
import dev.usbdac.internal.DirectLink
import dev.usbdac.internal.OutputPlatform
import kotlinx.coroutines.flow.Flow
import kotlinx.coroutines.flow.map
import kotlinx.coroutines.flow.merge
import androidx.annotation.RestrictTo
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicReference
import java.nio.ByteBuffer

/**
 * The output [OutputSelector.open] chose and opened: a [PcmOutput] ready to take audio, with the
 * [decision] that explains it. Write to it and control it as any [PcmOutput]; [close] closes
 * everything the selector opened for it, the DAC session included.
 *
 * What to write is [format]. For the direct output the [session], [stream] and [volume] are there so
 * the hardware volume, the volume keys and the statistics keep working; they are `null` for every other
 * kind (the system volume applies then).
 */
public class SelectedOutput internal constructor(
    @Volatile private var output: PcmOutput,
    /** What was chosen and why. */
    public val decision: OutputDecision,
    /** The layout to write and the unit of the position counters. */
    public val format: WriteFormat,
    /** The open DAC session, for [OutputKind.DIRECT_USB]; `null` otherwise. Closed by [close]. */
    public val session: DacSession?,
    /** The direct stream, for [OutputKind.DIRECT_USB]; `null` otherwise. Behind a converter it is the converter's target. */
    public val stream: DacStream?,
    /** The DAC's hardware volume, for [OutputKind.DIRECT_USB] when the DAC has one; `null` otherwise. */
    public val volume: DacVolume?,
    private val releaseSession: () -> Unit,
    private val onClosed: (SelectedOutput, Boolean) -> Unit,
    private val strictLayout: Boolean,
) : PcmOutput by output {

    internal constructor(
        output: PcmOutput,
        decision: OutputDecision,
        format: WriteFormat,
        session: DacSession?,
        stream: DacStream?,
        volume: DacVolume?,
        releaseSession: () -> Unit,
        onClosed: (SelectedOutput) -> Unit,
    ) : this(output, decision, format, session, stream, volume, releaseSession,
        { selected, _ -> onClosed(selected) }, false)

    @Volatile internal var trackedConverter: ConvertingOutput? = null
    /** Physical target frames accepted by the owned converter, when its count is certain. */
    public val wireAcceptedFrames: Long? get() = trackedConverter?.wireAcceptedFrames
    @RestrictTo(RestrictTo.Scope.LIBRARY_GROUP)
    public fun playerPcmTransformProgress(): PlayerPcmProgress? = trackedConverter?.playerProgress()
    private val closed = AtomicBoolean(false)
    private val playerGate = Any()
    private var playerRevoked = false
    private var playerOwner: Any? = null
    private var reservedPlayerToken: Any? = null
    private var playerProfile: dev.passage.profiles.ProfileOutput? = null
    private var playerProfileBinding: dev.passage.profiles.PlayerPcmProfileBinding? = null
    @RestrictTo(RestrictTo.Scope.LIBRARY_GROUP)
    public fun installPlayerPcmProfile(token: Any, binding: dev.passage.profiles.PlayerPcmProfileBinding): Unit = synchronized(playerGate) {
        check(!closed.get() && !playerRevoked && playerOwner == null && reservedPlayerToken === token && playerMutationEpoch == 0L && playerProfileBinding == null)
        require(format.encoding in setOf(StreamEncoding.PCM, StreamEncoding.PCM_U8, StreamEncoding.PCM_FLOAT32)) { "Profile processing requires PCM" }
        val wrapped = binding.open(output, format, stream?.bitPerfect ?: output.bitPerfect)
        if (wrapped == null) { playerProfileBinding = binding; return@synchronized }
        try { wrapped.enablePlayerControl() } catch (failure: Throwable) {
            try { wrapped.close(); binding.retired(wrapped) } catch (cleanup: Throwable) { failure.addSuppressed(cleanup) }
            throw failure
        }
        output = wrapped
        playerProfile = wrapped
        playerProfileBinding = binding
    }
    @RestrictTo(RestrictTo.Scope.LIBRARY_GROUP)
    public fun hasPlayerPcmProfile(): Boolean = synchronized(playerGate) { playerProfile != null }
    @RestrictTo(RestrictTo.Scope.LIBRARY_GROUP)
    public fun playerProfileProgress(): dev.passage.profiles.PlayerPcmProfileProgress? = synchronized(playerGate) {
        playerProfile?.profileProgress()
    }
    @RestrictTo(RestrictTo.Scope.LIBRARY_GROUP)
    public fun playerProcessProfilePcm(buffer: ByteBuffer): dev.passage.profiles.PlayerPcmProfileResult = synchronized(playerGate) {
        check(playerOwner != null && !playerRevoked && !closed.get())
        playerMutationEpoch = Math.addExact(playerMutationEpoch, 1L)
        checkNotNull(playerProfile).processOwned(buffer)
    }
    internal fun reserveForPlayer(token: Any) = synchronized(playerGate) {
        check(!closed.get() && playerOwner == null && reservedPlayerToken == null)
        reservedPlayerToken = token
    }
    private var playerMutationEpoch = 0L
    @RestrictTo(RestrictTo.Scope.LIBRARY_GROUP)
    public fun isReservedForPlayer(token: Any): Boolean = synchronized(playerGate) {
        !closed.get() && reservedPlayerToken === token
    }

    private inline fun <T> withPlayerAuthority(block: () -> T): T = synchronized(playerGate) {
        if (playerRevoked) throw DacException(DacErrorCode.INVALID_STATE, "output leg has been retired")
        block()
    }

    override fun write(buffer: ByteBuffer): Int = withPlayerAuthority {
        playerMutationEpoch++
        val profile = playerProfile
        if (profile == null) output.write(buffer) else profile.processOwned(buffer).let { result ->
            result.failure?.let { throw it }
            result.consumedBytes
        }
    }
    override fun play(): Unit = withPlayerAuthority { playerMutationEpoch++; output.play() }
    override fun pause(): Unit = withPlayerAuthority { playerMutationEpoch++; output.pause() }
    override fun flush(): Unit = withPlayerAuthority { playerMutationEpoch++; output.flush() }
    override fun drain(): Unit = withPlayerAuthority { playerMutationEpoch++; output.drain() }
    override val writableBytes: Int get() = withPlayerAuthority { output.writableBytes }
    override val isDrained: Boolean get() = withPlayerAuthority { output.isDrained }
    override val playedFrames: Long get() = withPlayerAuthority { output.playedFrames }
    override val latencyFrames: Long get() = withPlayerAuthority { output.latencyFrames }
    override val bitPerfect: kotlinx.coroutines.flow.StateFlow<BitPerfectState> get() = synchronized(playerGate) { output.bitPerfect }

    internal fun adoptForPlayer(token: Any, onAdopt: () -> Unit = {}): Boolean = synchronized(playerGate) {
        if (closed.get() || playerRevoked || playerOwner != null ||
            (reservedPlayerToken != null && reservedPlayerToken !== token)) false
        else { trackedConverter?.setPlayerControlledPump(true); playerOwner = token; onAdopt(); true }
    }

    internal fun revokeFinalForPlayer(token: Any): Boolean = synchronized(playerGate) {
        if (closed.get() || playerRevoked || playerOwner !== token) false else { playerRevoked = true; true }
    }

    internal fun revokeFailedFramewiseForPlayer(token: Any, epoch: Long): Boolean = synchronized(playerGate) {
        if (closed.get() || playerRevoked || playerOwner !== token || playerMutationEpoch != epoch ||
            stream == null || output !== stream || decision.conversion != null || decision.processing != null) false
        else { playerRevoked = true; true }
    }

    internal fun revokeForPlayer(token: Any, epoch: Long): Boolean = synchronized(playerGate) {
        if (closed.get() || playerRevoked || playerOwner !== token || playerMutationEpoch != epoch || !output.isDrained) false
        else { playerRevoked = true; true }
    }

    @RestrictTo(RestrictTo.Scope.LIBRARY_GROUP)
    public fun playerDrainedMutationEpoch(): Long? = synchronized(playerGate) {
        if (closed.get() || playerRevoked || !output.isDrained) null else playerMutationEpoch
    }

    @RestrictTo(RestrictTo.Scope.LIBRARY_GROUP)
    public fun isPlayerLegRevoked(): Boolean = synchronized(playerGate) { playerOwner != null && playerRevoked }

    @RestrictTo(RestrictTo.Scope.LIBRARY_GROUP)
    public fun canPlayerReusePlain(): Boolean = !strictLayout && stream != null && output === stream &&
        decision.conversion == null && decision.processing == null

    /** Advance at most the supplied physical frames on the Player playback worker. */
    @RestrictTo(RestrictTo.Scope.LIBRARY_GROUP)
    public fun pumpPlayerPcm(maxWireFrames: Int): Unit = synchronized(playerGate) {
        require(maxWireFrames > 0)
        if ((playerOwner != null || reservedPlayerToken != null) && !playerRevoked && !closed.get()) {
            playerProfile?.pumpOwned(maxWireFrames)
            trackedConverter?.playerPump(maxWireFrames)
        }
    }

    @RestrictTo(RestrictTo.Scope.LIBRARY_GROUP)
    public fun playerOriginReceiptAvailable(): Boolean = synchronized(playerGate) {
        if (closed.get() || playerRevoked || playerOwner == null) false
        else {
            val converter = trackedConverter
            val actual = output
            if (converter != null) actual === converter || actual is SourceFidelityOutput && actual.target === converter
            else actual === stream && stream != null && decision.conversion == null && decision.processing == null
        }
    }

    @RestrictTo(RestrictTo.Scope.LIBRARY_GROUP)
    public fun playerMutationRevision(): Long? = synchronized(playerGate) {
        if (closed.get() || playerRevoked || playerOwner == null) null else playerMutationEpoch
    }

    @RestrictTo(RestrictTo.Scope.LIBRARY_GROUP)
    public fun playerProcessPcm(buffer: ByteBuffer): PlayerPcmProcessResult = synchronized(playerGate) {
        check(playerOwner != null && !playerRevoked && !closed.get())
        val converter = checkNotNull(trackedConverter)
        val actual = output
        check(actual === converter || actual is SourceFidelityOutput && actual.target === converter)
        playerMutationEpoch = Math.addExact(playerMutationEpoch, 1L)
        converter.processPlayer(buffer)
    }
    @RestrictTo(RestrictTo.Scope.LIBRARY_GROUP)
    public fun playerPhysicalWrite(buffer: ByteBuffer): PlayerStreamWriteReceipt = synchronized(playerGate) {
        check(playerOwner != null && !playerRevoked && !closed.get() && output === stream && decision.conversion == null && decision.processing == null)
        playerMutationEpoch = Math.addExact(playerMutationEpoch, 1L)
        checkNotNull(stream).playerWriteReceipt(buffer)
    }
    @RestrictTo(RestrictTo.Scope.LIBRARY_GROUP)
    public fun playerPcmTransformFrontier(): PlayerPcmTransformFrontier? = trackedConverter?.playerTransformFrontier()

    internal fun playerPhysicalOutput(): PcmOutput = output
    internal fun playerStrictLayout(): Boolean = strictLayout
    internal fun playerReleaseSession(): () -> Unit = releaseSession
    internal fun playerRetireKeepingLevel(token: Any, beforeSessionClose: (() -> Unit)? = null) = synchronized(playerGate) {
        check(playerOwner === token && playerRevoked)
        synchronized(this) { closeOwned(HandBack.KEEP, beforeSessionClose = beforeSessionClose) }
    }
    internal fun playerRetireFinal(token: Any) = synchronized(playerGate) {
        check(playerOwner === token && playerRevoked)
        synchronized(this) { closeOwned(null) }
    }
    internal fun cancelPlayerAdoption(token: Any, onCancel: () -> Unit): Boolean = synchronized(playerGate) {
        if (closed.get() || playerRevoked || playerOwner !== token) false else {
            trackedConverter?.setPlayerControlledPump(false); playerOwner = null; onCancel(); true
        }
    }
    @Volatile private var closeFailure: Throwable? = null
    internal fun playerCloseFailure(): Throwable? = closeFailure
    @Volatile private var closeComplete = false
    private var issuedLayout: SelectedPcmLayout? = null
    private var issuedDsdLayout: SelectedDsdLayout? = null
    @JvmSynthetic internal fun bindDsdLayout(layout: SelectedDsdLayout) {
        check(strictLayout && issuedLayout == null && issuedDsdLayout == null && !closed.get())
        issuedDsdLayout = layout
    }
    @JvmSynthetic internal fun ownsDsdLayout(layout: SelectedDsdLayout): Boolean =
        strictLayout && issuedDsdLayout === layout && !closed.get()

    @JvmSynthetic internal fun bindLayout(layout: SelectedPcmLayout) {
        check(strictLayout && issuedLayout == null && issuedDsdLayout == null && !closed.get())
        issuedLayout = layout
    }
    @JvmSynthetic internal fun ownsLayout(layout: SelectedPcmLayout): Boolean =
        strictLayout && issuedLayout === layout && !closed.get()


    /** Whether a named output failed to release its resources. */
    public val hasUnresolvedRetirement: Boolean get() = strictLayout && closed.get() && (!closeComplete || closeFailure != null)

    /** What was chosen: shorthand for `decision.kind`. */
    public val kind: OutputKind get() = decision.kind

    /** Samples clipped by the selector's PCM converter, or null without one. */
    public val clippedSamples: Long? get() = when (val actual = output) {
        is ConvertingOutput -> actual.clippedSamples
        is DsdPcmOutput -> actual.clippedSamples
        is DopInputOutput -> actual.clippedSamples
        is SourceFidelityOutput -> when (val underlying = actual.target) {
            is ConvertingOutput -> underlying.clippedSamples
            is DsdPcmOutput -> underlying.clippedSamples
            is DopInputOutput -> underlying.clippedSamples
            is UnsignedPcmOutput -> underlying.clippedSamples
            else -> null
        }
        else -> null
    }

    /**
     * Forget the incoming DoP marker phase at an intentional track boundary. Already accepted audio
     * remains queued. Returns false when this output is not unpacking DoP for PCM conversion; direct
     * DoP producers must maintain continuous markers themselves.
     */
    public fun resetDopInputMarkerPhase(): Boolean = withPlayerAuthority { playerMutationEpoch++; when (val actual = output) {
        is DopInputOutput -> { actual.resetInputMarkerPhase(); true }
        is SourceFidelityOutput -> (actual.target as? DopInputOutput)?.let { it.resetInputMarkerPhase(); true } ?: false
        is RouteGuardedOutput -> actual.resetDopInputMarkerPhase()
        is BoundDirectOutput -> actual.resetDopInputMarkerPhase()
        else -> false
    } }

    /**
     * Stops the output and releases everything the selector opened for it: the stream, the converter,
     * and for the direct output the DAC session, which hands the DAC back to Android. Safe to call again.
     * It may take a few hundred milliseconds: call it off the main thread.
     */
    override fun close() {
        synchronized(playerGate) { if (!playerRevoked) synchronized(this) { closeOwned(null) } }
    }

    /** Release the direct leg while retaining this attachment's current hardware level. */
    @JvmSynthetic
    public fun closeForTemporaryAndroidHandBack(attachment: DacDeviceInfo) {
        val owned = session ?: throw DacException(DacErrorCode.INVALID_STATE, "direct DAC session required")
        val current = owned.info
        require((current.device === attachment.device || current.device == attachment.device) &&
            current.deviceName == attachment.deviceName && current.vendorId == attachment.vendorId &&
            current.productId == attachment.productId) { "DAC attachment changed" }
        synchronized(playerGate) {
            check(!playerRevoked && !closed.get()) { "output was already retired" }
            synchronized(this) { closeOwned(HandBack.KEEP) }
        }
    }

    /** Freeze a directly owned converter before retiring its physical leg. */
    internal fun freezePlayerConverter(ownerToken: Any, expectedMutationEpoch: Long): PlayerConverterTransfer? = synchronized(playerGate) {
        if (closed.get() || playerRevoked || playerOwner !== ownerToken || playerMutationEpoch != expectedMutationEpoch ||
            output !== trackedConverter || session == null) return null
        val converter = trackedConverter ?: return null
        converter.freezeForPlayer().also { playerRevoked = true }
    }

    /** Retire the selected physical target without closing the transferred converter. */
    @RestrictTo(RestrictTo.Scope.LIBRARY_GROUP)
    internal fun retirePlayerConverter(ownerToken: Any, transfer: PlayerConverterTransfer, beforeSessionClose: (() -> Unit)? = null) = synchronized(playerGate) {
        check(playerOwner === ownerToken && playerRevoked && output === trackedConverter && transfer.owner === trackedConverter)
        synchronized(this) { closeOwned(HandBack.KEEP, transfer, beforeSessionClose) }
    }

    /** Call after observing terminal host release; close returning alone is insufficient. */
    @RestrictTo(RestrictTo.Scope.LIBRARY_GROUP)
    internal fun completePlayerConverterRetirement(ownerToken: Any, transfer: PlayerConverterTransfer): Boolean = synchronized(playerGate) {
        check(playerOwner === ownerToken && output === trackedConverter && transfer.owner === trackedConverter && playerRevoked)
        val handBack = session?.usbHandBack?.value
        if (!closeComplete || closeFailure != null || !(handBack == UsbHostHandBack.Released ||
                handBack is UsbHostHandBack.Detached && handBack.detail == null)) return false
        transfer.owner.markTransferRetired(transfer)
        true
    }

    private fun closeOwned(handBack: HandBack?, transfer: PlayerConverterTransfer? = null, beforeSessionClose: (() -> Unit)? = null) {
        if (!closed.compareAndSet(false, true)) {
            if (strictLayout) closeFailure?.let { throw OutputRetirementException("named output retirement remains unresolved", it) }
            return
        }
        var failure: Throwable? = null
        try {
            if (transfer == null) output.close() else transfer.owner.retireTransferredTarget(transfer)
            playerProfile?.let { playerProfileBinding?.retired(it) }
            if (playerProfile == null) playerProfileBinding?.retiredBypass()
        } catch (error: Throwable) {
            failure = error
        }
        if (failure == null && beforeSessionClose != null) {
            try { beforeSessionClose() } catch (error: Throwable) { failure = error }
        }
        if (handBack != null) {
            try {
                checkNotNull(session).close(handBack)
            } catch (error: Throwable) {
                if (failure == null) failure = error else if (failure !== error) failure.addSuppressed(error)
            }
        }
        try {
            releaseSession()
        } catch (error: Throwable) {
            if (failure == null) failure = error else if (failure !== error) failure.addSuppressed(error)
        } finally {
            closeFailure = failure
            closeComplete = true
            onClosed(this, failure == null)
        }
        failure?.let { throw it }
    }
}

/** The selector could not retire an acquired output after a failed open. */
public class OutputRetirementException(message: String, cause: Throwable) : Exception(message, cause)

/** A named DSD request was refused before physical open and its prepared link retired cleanly. */
public class DsdPreOpenUnsupportedException(public val refusal: DacException) : Exception(refusal.message, refusal)

/** Immutable selector-issued mapping, bound to exactly one committed output. */
public class SelectedPcmLayout private constructor(
    private val selected: SelectedOutput,
    public val request: StreamRequest,
    public val constraint: PcmChannelConstraint,
    public val wireFormat: StreamFormat,
    wireToSource: List<Int>,
    public val sourceRequest: StreamRequest,
    public val sourceLayout: PcmLayout?,
    public val decodedValidBits: Int?,
    public val descriptorRevision: Long?,
    public val selectorPolicyGeneration: Long,
    candidates: List<StreamRequest>,
    public val selectedCandidateIndex: Int,
) {
    /** Version 1: exact source rate and width, widening, then ranked explicitly processed candidates. */
    public val candidateOrderingVersion: Int = 1
    public val candidates: List<StreamRequest> = java.util.Collections.unmodifiableList(candidates.toList())
    public val wireToSource: List<Int> = java.util.Collections.unmodifiableList(wireToSource.toList())
    /** Immutable wire order copied at the point the output was committed. */
    public val wireChannels: List<CaptureChannel> = java.util.Collections.unmodifiableList(wireFormat.channelMap.toList())
    /** Check the identity of the selected output to which this result belongs. */
    public fun belongsTo(output: PcmOutput): Boolean = selected === output && selected.ownsLayout(this) && wireFormat.channelMap == wireChannels

    internal companion object {
        @JvmSynthetic internal fun mint(selected: SelectedOutput, request: StreamRequest, constraint: PcmChannelConstraint,
            wireFormat: StreamFormat, wireToSource: List<Int>, sourceRequest: StreamRequest, sourceLayout: PcmLayout?,
            decodedValidBits: Int?, descriptorRevision: Long?, policyGeneration: Long, candidates: List<StreamRequest>, selectedCandidateIndex: Int): SelectedPcmLayout =
            SelectedPcmLayout(selected, request, constraint, wireFormat, wireToSource, sourceRequest, sourceLayout,
                decodedValidBits, descriptorRevision, policyGeneration, candidates, selectedCandidateIndex).also { selected.bindLayout(it) }
    }
}

/** A pre-track USB session. Close it to release the DAC unless ownership has moved to an output.
 * [volume] is the session's hardware volume, or null when unavailable. Once transferred, use
 * [SelectedOutput.volume]; closing this handle no longer closes the output.
 */
public class PreparedUsbOutput internal constructor(
    public val device: DacDeviceInfo,
    public val volume: DacVolume?,
    private val release: () -> Unit,
) : java.io.Closeable {
    override fun close(): Unit = release()
}

/**
 * Looks at the device and gives the app one ready [PcmOutput], with the reason for it and the
 * guarantee that applies, so the app does not have to choose between [DacStream],
 * [AndroidManagedOutput] and [AAudioExclusiveOutput] itself.
 *
 * ### The order
 * The first output in this list that works for the request is chosen. Each one that is passed over
 * is recorded in [OutputDecision.alternativesRejected] with the reason.
 *
 * 1. **[OutputKind.DIRECT_USB]**, if [OutputPolicy.allowDirectUsb] is on, a USB DAC is attached
 *    ([UsbDac.attachedDacs]), the app holds USB permission for it, the audio is not routed to Bluetooth
 *    or a cast device, and the DAC can carry the request: a session opens, the DAC has a usable hardware
 *    volume (unless [DacConfig.requireHardwareVolume] is off), and [DacSession.negotiate] settles the
 *    format. With [OutputPolicy.allowConversion] a request the DAC does not run as it is is carried
 *    through a [ConversionPlan] to a ranked supported format; the decision says so and the
 *    guarantee drops unless every sample value is kept. If the permission is missing the DAC is not
 *    used and the decision carries [OutputDecision.needsUsbPermission]; the selector never asks.
 *    An implicit-feedback-only DAC, a DAC without hardware volume, a busy or unclaimable DAC and any
 *    other failure to open or negotiate are rejected with their typed reason.
 * 2. **[OutputKind.ANDROID_BIT_PERFECT]**, if audio is routed to a USB device, the Android release is 14
 *    (API 34) or later, and the platform offers its bit-perfect mixer behavior for exactly the request's
 *    format on that device.
 * 3. **[OutputKind.AAUDIO_EXCLUSIVE]**, if audio is not routed to Bluetooth or a cast device and an
 *    exclusive AAudio stream at exactly the request's rate, channel count and sample format is granted
 *    (24-bit and 32-bit integer samples need Android 12). This is how a player with an internal DAC
 *    is recognised: by what the platform grants, not by a list of devices. The stream is opened to read
 *    the grant, not started, and kept for [open]. On a USB route it is tried only when
 *    [OutputPolicy.allowDirectUsb] is on, because an exclusive stream keeps the DAC from other apps.
 * 4. **[OutputKind.ANDROID_STANDARD]**, an ordinary `AudioTrack`, for PCM that Android can carry. A
 *    Bluetooth or cast route goes straight here.
 *
 * Nothing carries DSD except the direct output. If no output can carry the request, [select] and
 * [open] throw [DacErrorCode.UNSUPPORTED] with every rejection in the message.
 * [OutputPolicy.force] skips all this and uses one output or fails with its typed error.
 *
 * ### What `select` and `open` cost
 * Both **block**: call them off the main thread. They have to look before they decide, so with a DAC
 * attached they open a session and negotiate (100 ms or more, and the DAC's clock is programmed), and on
 * a route that may be exclusive they open an AAudio stream (up to about half a second to close). [select]
 * closes whatever it opened again and makes no sound; [open] keeps the winner. Call [select] when
 * nothing is playing (a settings screen, before the first track); call [open] to play.
 *
 * ### Re-selecting
 * A selector holds at most one output: the DAC and an exclusive stream can only be held once, so
 * while the output [open] returned is not closed, [select] and [open] fail with
 * [DacErrorCode.INVALID_STATE]. The selector **never switches a stream that is playing**. Watch
 * [changes]; at the next track boundary, if one has arrived or the next track's format differs, drain or
 * close the output and call [open] again. Otherwise keep writing to the one you have.
 *
 * Not verified on hardware: nothing here has run on a device, in particular how real players answer the
 * AAudio probe.
 */
public class OutputSelector internal constructor(
    private val platform: OutputPlatform,
    /** What the selector may do. */
    public val policy: OutputPolicy,
) {
    private val policyGeneration = NEXT_POLICY_GENERATION.incrementAndGet()
    /** A selector for the device [context] runs on. */
    @JvmOverloads
    public constructor(context: Context, policy: OutputPolicy = OutputPolicy()) :
        this(AndroidOutputPlatform(context), policy)

    @RestrictTo(RestrictTo.Scope.LIBRARY_GROUP)
    public fun playerKeepReopenSelector(): OutputSelector = OutputSelector(platform,
        policy.copy(dacConfig = policy.dacConfig.copy(startupVolume = StartupVolume.Keep)))

    /** Capture a read-only managed PCM fallback rule without opening or probing an output. */
    public fun managedPcmFallbackSnapshot(): ManagedPcmFallbackSnapshot =
        ManagedPcmFallbackSnapshot(platform.apiLevel, policy.force, policy.downstreamLimits != null)

    /** Create an owned strict association using current USB and Android device identities. */
    @JvmOverloads
    public fun bindDownstream(dac: DacDeviceInfo, protectedRoute: OutputRoute?, independentRoute: OutputRoute,
        independentDacs: List<DacDeviceInfo> = emptyList()): DownstreamBinding =
        platform.bindDownstream(dac, protectedRoute, independentRoute, independentDacs)

    /** Read-only attachment admission, not a PCM tuple or stream-open verdict. */
    public enum class DirectUsbAdmission { PERMITTED_CANDIDATE, PERMISSION_REQUIRED, NO_ELIGIBLE_ATTACHMENT, POLICY_OR_ROUTE_BLOCKED }

    /** Inspect this selector's current policy, route, binding and Android USB permission without opening a DAC. */
    public fun directUsbAdmission(): DirectUsbAdmission = synchronized(lock) {
        if (!policy.allowDirectUsb || (policy.force != null && policy.force != OutputKind.DIRECT_USB) ||
            platform.activeRoute().any { it.kind == RouteKind.WIRELESS }) return@synchronized DirectUsbAdmission.POLICY_OR_ROUTE_BLOCKED
        val prepared = preparation
        val attached = platform.attachedDacs().filter { dac ->
            (prepared == null || sameAttachment(dac, prepared.handle.device)) &&
                policy.downstreamBinding?.classify(dac) != UsbBindingClassification.PROTECTED_ABSENT
        }
        if (attached.any { platform.hasPermission(it) }) DirectUsbAdmission.PERMITTED_CANDIDATE
        else if (attached.isNotEmpty()) DirectUsbAdmission.PERMISSION_REQUIRED
        else DirectUsbAdmission.NO_ELIGIBLE_ATTACHMENT
    }

    /** Read-only admission for one previously selected attachment. */
    @JvmSynthetic
    @RestrictTo(RestrictTo.Scope.LIBRARY_GROUP)
    public fun directUsbAttachmentAdmission(attachment: DacDeviceInfo): DirectUsbAdmission = synchronized(lock) {
        if (!policy.allowDirectUsb || (policy.force != null && policy.force != OutputKind.DIRECT_USB) ||
            platform.activeRoute().any { it.kind == RouteKind.WIRELESS }) return@synchronized DirectUsbAdmission.POLICY_OR_ROUTE_BLOCKED
        val attached = platform.attachedDacs().filter { sameAttachment(it, attachment) && it.device.deviceId == attachment.device.deviceId }
        if (attached.size != 1) return@synchronized DirectUsbAdmission.NO_ELIGIBLE_ATTACHMENT
        val dac = attached.single()
        if (policy.downstreamBinding?.classify(dac) == UsbBindingClassification.PROTECTED_ABSENT)
            return@synchronized DirectUsbAdmission.POLICY_OR_ROUTE_BLOCKED
        if (platform.hasPermission(dac)) DirectUsbAdmission.PERMITTED_CANDIDATE else DirectUsbAdmission.PERMISSION_REQUIRED
    }

    /** A cached support verdict. UNKNOWN permits a later open without promising direct output. */
    public enum class PcmSupport { DIRECT, WITH_PROCESSING, UNKNOWN, UNSUPPORTED }

    internal data class PcmTarget(val alts: List<AltSetting>, val limit: DownstreamLimits?)

    /** Immutable capability snapshot; creating it never opens or probes a device. */
    public class PcmSupportSnapshot internal constructor(
        private val direct: List<PcmTarget>?,
        private val allowWidening: Boolean,
        private val allowConversion: Boolean,
        private val managed: ManagedPcmFallbackSnapshot,
    ) {
        /** Descriptor-only named PCM support; speaker maps require later constrained negotiation. */
        public fun namedSupport(request: StreamRequest): PcmSupport {
            if (request.channels !in 1..8 || request.sampleRate !in 8_000..1_536_000 || request.encoding !in listOf(StreamEncoding.PCM, StreamEncoding.PCM_FLOAT32) ||
                (request.encoding == StreamEncoding.PCM_FLOAT32 && request.bitDepth != 32) || request.bitDepth !in listOf(16, 24, 32) || request.ratePolicy != RatePolicy.EXACT || request.dsdBitRate != null) return PcmSupport.UNSUPPORTED
            val targets = direct ?: return PcmSupport.UNSUPPORTED
            var unknown = false
            for (target in targets) {
                val limit = target.limit
                if (limit != null && (request.sampleRate > limit.maxSampleRateHz || request.bitDepth !in limit.allowedValidBits)) continue
                if (target.alts.isEmpty()) unknown = true
                else if (target.alts.any { pcmAlternateSupports(it, request) }) return PcmSupport.DIRECT
            }
            return if (unknown) PcmSupport.UNKNOWN else PcmSupport.UNSUPPORTED
        }

        public fun namedSupportWithWidening(request: StreamRequest): PcmSupport {
            val direct = namedSupport(request)
            if (direct == PcmSupport.DIRECT) return direct
            if (request.encoding == StreamEncoding.PCM_FLOAT32)
                return if (allowConversion && this.direct?.any { it.alts.isNotEmpty() } == true) PcmSupport.UNKNOWN else direct
            if (request.encoding != StreamEncoding.PCM) return direct
            var unknown = direct == PcmSupport.UNKNOWN
            for (bits in if (allowWidening) listOf(16, 24, 32).filter { it > request.bitDepth } else emptyList()) {
                when (namedSupport(request.copy(bitDepth = bits))) {
                    PcmSupport.DIRECT -> return PcmSupport.DIRECT
                    PcmSupport.UNKNOWN -> unknown = true
                    else -> Unit
                }
            }
            return if (unknown || (allowConversion && this.direct?.any { it.alts.isNotEmpty() } == true)) PcmSupport.UNKNOWN else PcmSupport.UNSUPPORTED
        }

        public fun support(request: StreamRequest): PcmSupport {
            if (request.channels !in 1..2 || request.sampleRate !in 4_000..1_536_000 ||
                request.encoding !in listOf(StreamEncoding.PCM, StreamEncoding.PCM_U8, StreamEncoding.PCM_FLOAT32) ||
                (request.encoding == StreamEncoding.PCM && request.bitDepth !in listOf(16, 24, 32)) ||
                (request.encoding == StreamEncoding.PCM_U8 && request.bitDepth != 8) ||
                (request.encoding == StreamEncoding.PCM_FLOAT32 && request.bitDepth != 32)) return PcmSupport.UNSUPPORTED
            if (direct == null) return if (managed.supports(request)) PcmSupport.WITH_PROCESSING else PcmSupport.UNSUPPORTED
            if (request.sampleRate < 8_000) return if (managed.supports(request)) PcmSupport.WITH_PROCESSING else PcmSupport.UNSUPPORTED
            for (target in direct) {
                val limit = target.limit
                if (limit != null && (request.sampleRate > limit.maxSampleRateHz || request.bitDepth !in limit.allowedValidBits)) {
                    if (allowConversion) return PcmSupport.UNKNOWN
                    continue
                }
                if (target.alts.isEmpty()) return PcmSupport.UNKNOWN
                // DIRECT needs the request's own resolution: a 3/20 alternate carries a 24-bit
                // request but drops its low bits (DESC2-1).
                if (target.alts.any { it.validBits == request.bitDepth && pcmAlternateSupports(it, request) }) return PcmSupport.DIRECT
                // Widening targets the standard depth the alternate's container carries
                // (pcmRequestDepth), never a non-standard request depth such as 20.
                if (allowWidening && request.encoding == StreamEncoding.PCM && target.alts.any { alt ->
                    val carried = pcmRequestDepth(alt.subslotBytes, alt.validBits)
                    carried != null && alt.validBits > request.bitDepth && (limit == null || alt.validBits in limit.allowedValidBits) &&
                        pcmAlternateSupports(alt, request.copy(bitDepth = carried))
                }) return PcmSupport.WITH_PROCESSING
                if (allowConversion) return PcmSupport.UNKNOWN
            }
            return if (managed.supports(request)) PcmSupport.WITH_PROCESSING else PcmSupport.UNSUPPORTED
        }
    }

    private data class CachedPcm(val device: DacDeviceInfo, val alts: List<AltSetting>)
    private val pcmCapabilities = mutableListOf<CachedPcm>()

    /** Discard capability evidence after attachment, permission or route changes. */
    public fun invalidatePcmSupport(): Unit = synchronized(lock) { pcmCapabilities.clear() }

    private fun cachePcm(link: DirectLink) {
        val dac = link.dac
        val alts = link.capabilities.altSettings.map { it.copy(sampleRates = it.sampleRates.toList(), rateRanges = it.rateRanges.toList()) }
        pcmCapabilities.removeAll { it.device.deviceName == dac.deviceName }
        pcmCapabilities.add(CachedPcm(dac, alts))
    }

    /** Capture attachment, policy and already observed descriptors outside the renderer callback. */
    public fun pcmSupportSnapshot(): PcmSupportSnapshot = synchronized(lock) {
        val directAllowed = policy.allowDirectUsb && (policy.force == null || policy.force == OutputKind.DIRECT_USB) &&
            platform.activeRoute().none { it.kind == RouteKind.WIRELESS }
        val attached = if (directAllowed) platform.attachedDacs().filter { platform.hasPermission(it) &&
            policy.downstreamBinding?.classify(it) != UsbBindingClassification.PROTECTED_ABSENT } else emptyList()
        val direct = attached.takeIf { it.isNotEmpty() }?.map { dac ->
            val alts = pcmCapabilities.firstOrNull { cached -> (cached.device.device === dac.device || cached.device.device == dac.device) &&
                cached.device.deviceName == dac.deviceName && cached.device.vendorId == dac.vendorId && cached.device.productId == dac.productId }?.alts ?: emptyList()
            val limit = if (policy.downstreamBinding?.classify(dac) == UsbBindingClassification.DISTINCT) null else policy.downstreamLimits
            PcmTarget(alts, limit)
        }
        PcmSupportSnapshot(direct, policy.allowWidening, policy.allowConversion, managedPcmFallbackSnapshot())
    }

    private val lock = Any()
    private val active = AtomicReference<SelectedOutput?>(null)
    @Volatile private var playerOwner: PlayerOwnedOutputSession? = null
    @Volatile private var unresolvedNamedRetirement: Throwable? = null
    private class Preparation(val link: DirectLink, val handle: PreparedUsbOutput, val original: PlayerOriginalOpenScope.Parameters?)
    private var preparation: Preparation? = null

    /**
     * Open an explicitly chosen, already permitted DAC before the first track, to control its
     * hardware volume. Blocks and claims the device; no permission prompt is shown. The next [open]
     * uses this exact session for direct playback. A failed negotiation or open closes the session
     * and reports the error; it never falls back to another output. Close the returned handle to
     * cancel, or close the resulting [SelectedOutput] after ownership transfers.
     */
    public fun prepareUsb(dac: DacDeviceInfo): PreparedUsbOutput = prepareUsbInternal(dac, null)

    @RestrictTo(RestrictTo.Scope.LIBRARY_GROUP)
    public fun preparePlayerUsb(dac: DacDeviceInfo, originalScope: PlayerOriginalOpenScope): PreparedUsbOutput =
        prepareUsbInternal(dac, originalScope)

    private fun prepareUsbInternal(dac: DacDeviceInfo, originalScope: PlayerOriginalOpenScope?): PreparedUsbOutput = synchronized(lock) {
        requireIdle()
        if (!policy.allowDirectUsb || (policy.force != null && policy.force != OutputKind.DIRECT_USB)) {
            throw DacException(DacErrorCode.INVALID_STATE, "direct USB conflicts with output policy")
        }
        if (platform.activeRoute().any { it.kind == RouteKind.WIRELESS }) {
            throw DacException(DacErrorCode.INVALID_STATE, "direct USB conflicts with the wireless route")
        }
        if (platform.attachedDacs().none { (it.device === dac.device || it.device == dac.device) && it.deviceName == dac.deviceName &&
                it.vendorId == dac.vendorId && it.productId == dac.productId }) {
            throw DacException(DacErrorCode.DEVICE_LOST, "the selected DAC is no longer attached")
        }
        if (!platform.hasPermission(dac)) {
            throw DacException(DacErrorCode.PERMISSION_DENIED, "no USB permission for ${dac.productName}")
        }
        val original = if (platform.supportsPlayerOriginalControls()) originalScope?.parameters(dac) else null
        val link = if (original != null) platform.openPlayerDac(dac, if (original.claimSnapshot > 0) policy.dacConfig.copy(startupVolume = StartupVolume.Keep) else policy.dacConfig,
                original.generation, original.ownerId, original.claimSnapshot)
            else platform.openDac(dac, policy.dacConfig)
        try {
            if (policy.dacConfig.requireHardwareVolume && !link.hasUsableVolume) {
                throw DacException(DacErrorCode.VOLUME_UNAVAILABLE, "the selected DAC has no usable hardware volume")
            }
            lateinit var handle: PreparedUsbOutput
            handle = PreparedUsbOutput(dac, link.volume) {
                synchronized(lock) {
                    if (preparation?.handle === handle) {
                        preparation = null
                        try { link.close() } catch (error: Throwable) {
                            unresolvedNamedRetirement = error
                            throw OutputRetirementException("prepared output cleanup failed", error)
                        }
                    }
                }
            }
            cachePcm(link)
            preparation = Preparation(link, handle, original)
            handle
        } catch (error: Throwable) {
            try { link.close() } catch (close: Throwable) {
                error.addSuppressed(close)
                unresolvedNamedRetirement = error
                throw OutputRetirementException("prepared output cleanup failed", error)
            }
            throw error
        }
    }

    /**
     * Changes that may make another output the best one: a DAC attached, detached or given its USB
     * permission, or an audio output device that appeared or went away. A cold flow: collecting
     * registers the receivers, cancelling removes them. Events from the USB receiver arrive on the
     * main thread. One physical event can raise several (plugging in a DAC raises an attach and a route
     * change): treat each as "look again", and debounce.
     *
     * The selector never acts on these itself. A playing stream stays as it is; re-select at the next
     * track boundary (see the class documentation).
     */
    public val changes: Flow<OutputChange> = merge<OutputChange>(
        platform.hotplug().map<DacHotplugEvent, OutputChange> { event ->
            when (event) {
                is DacHotplugEvent.Attached -> OutputChange.DacAttached(event.device)
                is DacHotplugEvent.Detached -> OutputChange.DacDetached(event.device)
                is DacHotplugEvent.PermissionGranted -> OutputChange.PermissionGranted(event.device)
            }
        },
        platform.routeChanges(),
    )

    /**
     * Decides which output [open] would use for [request], and opens nothing that stays open: a DAC
     * session or an AAudio stream opened for the look is closed before this returns, and no sound is made.
     * Blocks (see the class documentation).
     *
     * [StreamRequest.ratePolicy] is ignored: whether a rate the DAC does not run is converted is
     * [OutputPolicy.allowConversion]'s decision.
     *
     * @throws DacException [DacErrorCode.UNSUPPORTED] when no output can carry the request;
     *   with [OutputPolicy.force], the typed error of that output; [DacErrorCode.INVALID_STATE]
     *   while an output of this selector is open.
     */
    public fun select(request: StreamRequest): OutputDecision = synchronized(lock) {
        requireIdle()
        resolve(request, keep = false).decision
    }

    /**
     * Decides as [select] does and opens the winner. The output that comes back is ready to take audio
     * in [SelectedOutput.format]; closing it closes everything that was opened. If the winner fails at
     * the last step (the stream will not open), it is recorded as rejected and the next output is tried, unless
     * [OutputPolicy.force] is set. Blocks (see the class documentation).
     *
     * @throws DacException as [select].
     */
    public fun open(request: StreamRequest): SelectedOutput = openInternal(request, false, null)

    @RestrictTo(RestrictTo.Scope.LIBRARY_GROUP)
    public fun openPlayer(request: StreamRequest, ownerToken: Any, originalScope: PlayerOriginalOpenScope? = null): SelectedOutput {
        return openInternal(request, true, originalScope).also { it.reserveForPlayer(ownerToken) }
    }

    private fun openInternal(request: StreamRequest, playerPreflight: Boolean, originalScope: PlayerOriginalOpenScope?): SelectedOutput = synchronized(lock) {
        val prepared = preparation
        if (prepared == null) {
            requireIdle()
            openResolved(resolve(request, keep = true, playerPreflight = playerPreflight, originalScope = originalScope))
        } else {
            // The selector owns the link until commit succeeds; then SelectedOutput owns it.
            try {
                val dac = prepared.handle.device
                if (originalScope != null && platform.supportsPlayerOriginalControls() && prepared.original != originalScope.parameters(dac))
                    throw DacException(DacErrorCode.INVALID_STATE, "prepared Player original authority changed")
                if (platform.activeRoute().any { it.kind == RouteKind.WIRELESS } ||
                    platform.attachedDacs().none { (it.device === dac.device || it.device == dac.device) && it.deviceName == dac.deviceName &&
                        it.vendorId == dac.vendorId && it.productId == dac.productId } ||
                    !platform.hasPermission(dac) || prepared.link.session?.state?.value?.let { it != DacState.READY } == true) {
                    throw DacException(DacErrorCode.DEVICE_LOST, "the prepared DAC is no longer available for direct playback")
                }
                val pass = Pass(request, RouteView(platform.activeRoute()), null)
                val binding = policy.downstreamBinding
                val classification = binding?.classify(dac)
                if (classification == UsbBindingClassification.PROTECTED_ABSENT) {
                    throw DacException(DacErrorCode.DEVICE_LOST, "protected USB attachment disappeared")
                }
                val bypassLimits = classification == UsbBindingClassification.DISTINCT
                val negotiated = negotiate(prepared.link, request, bypassLimits)
                if (bypassLimits && binding?.classify(dac) != UsbBindingClassification.DISTINCT) {
                    throw DacException(DacErrorCode.DEVICE_LOST, "independent USB attachment changed during negotiation")
                }
                val candidate = directCandidate(request, dac, prepared.link, negotiated, bypassLimits, playerPreflight)
                val resolved = Resolution(decisionOf(candidate, pass, emptyList()), candidate.commit())
                preparation = null
                openResolved(resolved)
            } catch (error: Throwable) {
                preparation = null
                try { prepared.link.close() } catch (close: Throwable) { error.addSuppressed(close) }
                prepared.link.session?.let { error.addSuppressed(UsbHostSessionHandBack.forSession(it)) }
                throw error
            }
        }
    }

    /** Open one exact, named native DSD target on the prepared attachment.
     * The producer supplies chronological byte-frames in [SelectedDsdLayout.producerOrder].
     * For DoP, [confirmedDopFor] identifies the prepared attachment whose final decoder
     * the caller confirms under [OutputPolicy.dopSupport].
     */
    @JvmOverloads public fun openDsd(request: StreamRequest, allowedTargets: Set<DsdTargetEncoding>,
        orderedChannels: List<CaptureChannelPosition>, confirmedDopFor: PreparedUsbOutput? = null,
        remainingValidBitsPerChannel: Long? = null): Pair<SelectedOutput, SelectedDsdLayout> = synchronized(lock) {
        if (active.get() != null || playerOwner != null || unresolvedNamedRetirement != null)
            throw DacException(DacErrorCode.INVALID_STATE, "close the active output first or resolve retirement")
        val prepared = preparation ?: throw DacException(DacErrorCode.INVALID_STATE, "prepare the exact USB attachment first")
        var committed: SelectedOutput? = null
        var stream: PcmOutput? = null
        var physicalOpenAttempted = false
        try {
            val target = when (request.encoding) {
                StreamEncoding.DSD_NATIVE -> DsdTargetEncoding.NATIVE
                StreamEncoding.DOP -> DsdTargetEncoding.DOP
                else -> throw DacException(DacErrorCode.UNSUPPORTED, "explicit DSD transport required")
            }
            if (remainingValidBitsPerChannel != null && (remainingValidBitsPerChannel <= 0 || remainingValidBitsPerChannel % 8L != 0L ||
                    (target == DsdTargetEncoding.DOP && remainingValidBitsPerChannel % 16L != 0L)))
                throw DacException(DacErrorCode.UNSUPPORTED, "DSD occurrence does not contain complete transport units")
            if (target !in allowedTargets || request.ratePolicy != RatePolicy.EXACT || request.dsdBitRate == null ||
                request.dsdBitRate <= 0 || request.dsdBitRate % 16 != 0 || request.channels != orderedChannels.size)
                throw DacException(DacErrorCode.UNSUPPORTED, "exact DSD request required")
            if (target == DsdTargetEncoding.DOP && (request.sampleRate != request.dsdBitRate / 16 || request.bitDepth != 24 ||
                    confirmedDopFor !== prepared.handle || policy.dopSupport != DopSupport.CONFIRMED || policy.downstreamLimits != null))
                throw DacException(DacErrorCode.UNSUPPORTED, "DoP decoder confirmation must bind this exact final DAC")
            val constraint = DsdChannelConstraint(orderedChannels)
            val dac = prepared.handle.device
            fun checkAttachment() {
                if (!policy.allowDirectUsb || (policy.force != null && policy.force != OutputKind.DIRECT_USB) ||
                    platform.activeRoute().any { it.kind == RouteKind.WIRELESS } ||
                    platform.attachedDacs().none { sameAttachment(it, dac) } || !platform.hasPermission(dac) ||
                    prepared.link.session?.state?.value?.let { it != DacState.READY } == true)
                    throw DacException(DacErrorCode.DEVICE_LOST, "prepared DSD attachment changed")
            }
            checkAttachment()
            val binding = policy.downstreamBinding
            val classification = binding?.classify(dac)
            if (classification == UsbBindingClassification.PROTECTED_ABSENT)
                throw DacException(DacErrorCode.DEVICE_LOST, "protected attachment disappeared")
            val bypass = classification == UsbBindingClassification.DISTINCT
            if (!bypass && policy.downstreamLimits != null)
                throw DacException(DacErrorCode.UNSUPPORTED, "downstream DSD limits cannot be proven")
            val wire: StreamFormat
            val permutation: List<Int>
            val openPhysical: () -> PcmOutput
            if (target == DsdTargetEncoding.NATIVE) {
                val receipt = prepared.link.negotiateDsdLayout(request, constraint)
                wire = receipt.format; permutation = receipt.wireToSource
                if (receipt.constraint.positions != constraint.positions || wire.encoding != StreamEncoding.DSD_NATIVE ||
                    wire.dsdBitRate != request.dsdBitRate || wire.validBits != 1 || wire.subslotBytes !in setOf(1, 2, 4, 8) ||
                    wire.counterRateHz != request.dsdBitRate / 8 || wire.sampleRate.toLong() * wire.subslotBytes * 8 != request.dsdBitRate.toLong())
                    throw DacException(DacErrorCode.INVALID_STATE, "invalid native DSD receipt")
                if (remainingValidBitsPerChannel != null && remainingValidBitsPerChannel % (wire.subslotBytes.toLong() * 8L) != 0L)
                    throw DacException(DacErrorCode.UNSUPPORTED, "DSD occurrence does not contain complete native slots")
                openPhysical = { prepared.link.openDsdLayout(receipt) }
            } else {
                val carrier = StreamRequest.pcm(request.dsdBitRate / 16, request.channels, 24)
                val receipt = prepared.link.negotiateLayout(carrier, PcmChannelConstraint(constraint.positions))
                wire = receipt.format; permutation = receipt.wireToSource
                if (receipt.constraint.positions != constraint.positions || wire.encoding != StreamEncoding.PCM ||
                    wire.sampleRate != carrier.sampleRate || wire.counterRateHz != carrier.sampleRate || wire.validBits != 24 ||
                    wire.subslotBytes !in 3..4 || wire.rateDiffersFromRequest || wire.dsdBitRate != null)
                    throw DacException(DacErrorCode.INVALID_STATE, "invalid DoP carrier receipt")
                openPhysical = { prepared.link.openLayout(receipt) }
            }
            check(wire.channels == request.channels && wire.bytesPerFrame == wire.channels * wire.subslotBytes &&
                permutation.size == request.channels && permutation.toSet() == constraint.positions.indices.toSet() &&
                wire.channelMap.size == request.channels && wire.channelMap.indices.all {
                    wire.channelMap[it].index == it && wire.channelMap[it].topology == null &&
                        wire.channelMap[it].position == constraint.positions[permutation[it]]
                }) { "invalid DSD lane receipt" }
            checkAttachment()
            if (bypass && binding?.classify(dac) != UsbBindingClassification.DISTINCT)
                throw DacException(DacErrorCode.DEVICE_LOST, "independent attachment changed")
            physicalOpenAttempted = true
            stream = openPhysical()
            if (prepared.link.session != null && (prepared.link.stream == null || prepared.link.stream?.format !== wire))
                throw DacException(DacErrorCode.INVALID_STATE, "opened native DSD stream differs from receipt")
            // STREAMING is expected after open; attachment and permission still must match.
            if (platform.activeRoute().any { it.kind == RouteKind.WIRELESS } ||
                platform.attachedDacs().none { sameAttachment(it, dac) } || !platform.hasPermission(dac) ||
                (bypass && binding?.classify(dac) != UsbBindingClassification.DISTINCT))
                throw DacException(DacErrorCode.DEVICE_LOST, "attachment changed during DSD open")
            val framed: PcmOutput = if (target == DsdTargetEncoding.NATIVE)
                NativeDsdInputOutput(checkNotNull(stream), wire.channels, wire.subslotBytes)
            else DsdDopOutput(checkNotNull(stream), wire.channels, wire.subslotBytes, true)
            val guarded = if (bypass) BoundDirectOutput(framed, checkNotNull(binding), dac).also { it.checkLive() } else framed
            val byteRate = request.dsdBitRate / 8
            val write = WriteFormat(byteRate, wire.channels, 1, 8, byteRate, StreamEncoding.DSD_NATIVE)
            val candidate = Candidate(OutputKind.DIRECT_USB, Guarantee.NONE, "Exact named DSD transport selected over USB",
                dac = dac, wireFormat = wire, commit = { Opened(guarded, write, prepared.link.session,
                    prepared.link.stream, prepared.link.volume, { prepared.link.close() }) })
            committed = openResolved(Resolution(decisionOf(candidate, Pass(request, RouteView(platform.activeRoute()), null), emptyList()), candidate.commit()), strictLayout = true)
            preparation = null
            val selected = checkNotNull(committed)
            val producerOrder = wire.channelMap.map { it.position }
            selected to SelectedDsdLayout.mint(selected, request, target,
                constraint.positions, producerOrder, wire, permutation)
        } catch (error: Throwable) {
            preparation = null
            try {
                if (committed != null) committed.close() else {
                    var closeFailure: Throwable? = null
                    try { stream?.close() } catch (close: Throwable) { closeFailure = close }
                    try { prepared.link.close() } catch (close: Throwable) {
                        if (closeFailure == null) closeFailure = close else closeFailure.addSuppressed(close)
                    }
                    closeFailure?.let { throw it }
                }
            } catch (close: Throwable) {
                error.addSuppressed(close); unresolvedNamedRetirement = error
                throw OutputRetirementException("native DSD output cleanup failed", error)
            }
            prepared.link.session?.let { error.addSuppressed(UsbHostSessionHandBack.forSession(it)) }
            if (!physicalOpenAttempted && error is DacException && error.code == DacErrorCode.UNSUPPORTED)
                throw DsdPreOpenUnsupportedException(error).also { wrapped -> prepared.link.session?.let { wrapped.addSuppressed(UsbHostSessionHandBack.forSession(it)) } }
            throw error
        }
    }

    /** Open exact named PCM on one permitted direct USB attachment. No layout conversion is implied. */
    public fun openPcmLayout(request: StreamRequest, constraint: PcmChannelConstraint): Pair<SelectedOutput, SelectedPcmLayout> =
        openPcmLayoutInternal(request, constraint, false, null, null, null, false, null)

    /** Named decoder input with explicit permission to use a wider exact integer wire tuple. */
    public fun openPcmLayoutWithWidening(request: StreamRequest, constraint: PcmChannelConstraint, sourceLayout: PcmLayout? = null,
        decodedValidBits: Int? = null, descriptorRevision: Long? = null): Pair<SelectedOutput, SelectedPcmLayout> =
        openPcmLayoutInternal(request, constraint, true, sourceLayout, decodedValidBits, descriptorRevision, false, null)

    @RestrictTo(RestrictTo.Scope.LIBRARY_GROUP)
    public fun openPlayerPcmLayout(request: StreamRequest, constraint: PcmChannelConstraint, ownerToken: Any,
        sourceLayout: PcmLayout? = null, decodedValidBits: Int? = null, descriptorRevision: Long? = null,
        widen: Boolean = false, originalScope: PlayerOriginalOpenScope? = null): Pair<SelectedOutput, SelectedPcmLayout> {
        return openPcmLayoutInternal(request, constraint, widen, sourceLayout, decodedValidBits, descriptorRevision, true, originalScope)
            .also { it.first.reserveForPlayer(ownerToken) }
    }

    private fun openPcmLayoutInternal(request: StreamRequest, constraint: PcmChannelConstraint, widen: Boolean, sourceLayout: PcmLayout?,
        decodedValidBits: Int?, descriptorRevision: Long?, playerPreflight: Boolean, originalScope: PlayerOriginalOpenScope?): Pair<SelectedOutput, SelectedPcmLayout> = synchronized(lock) {
        if (active.get() != null || playerOwner != null || unresolvedNamedRetirement != null) throw DacException(DacErrorCode.INVALID_STATE, "close the active output first or resolve named output retirement")
        val prepared = preparation
        fun refuse(error: DacException): Nothing {
            if (prepared != null) {
                preparation = null
                try { prepared.link.close() } catch (close: Throwable) {
                    error.addSuppressed(close); unresolvedNamedRetirement = error
                    throw OutputRetirementException("prepared output cleanup failed", error)
                }
            }
            throw error
        }
        if ((decodedValidBits != null && decodedValidBits !in 1..request.bitDepth) || (descriptorRevision != null && descriptorRevision < 0) ||
            (request.encoding == StreamEncoding.PCM_FLOAT32 && decodedValidBits != null) ||
            (sourceLayout != null && sourceLayout != when (request.encoding) {
                StreamEncoding.PCM_FLOAT32 -> PcmLayout.FLOAT_32
                StreamEncoding.PCM -> when (request.bitDepth) { 16 -> PcmLayout.PCM_16_IN_32; 24 -> PcmLayout.PCM_24_IN_32; 32 -> PcmLayout.PCM_32; else -> null }
                else -> null
            }))
            refuse(DacException(DacErrorCode.INVALID_ARGUMENT, "invalid decoded numeric evidence"))
        if (request.encoding !in listOf(StreamEncoding.PCM, StreamEncoding.PCM_FLOAT32) ||
            (request.encoding == StreamEncoding.PCM_FLOAT32 && (!widen || request.bitDepth != 32)) || request.channels != constraint.positions.size ||
            request.channels !in 1..8 || request.bitDepth !in listOf(16, 24, 32) || request.sampleRate !in 8000..1536000 ||
            request.ratePolicy != RatePolicy.EXACT || request.dsdBitRate != null) {
            refuse(DacException(DacErrorCode.UNSUPPORTED, "named layout requires an exact supported PCM format"))
        }
        if (!policy.allowDirectUsb || (policy.force != null && policy.force != OutputKind.DIRECT_USB) ||
            platform.activeRoute().any { it.kind == RouteKind.WIRELESS }) {
            refuse(DacException(DacErrorCode.UNSUPPORTED, "direct USB conflicts with output policy or route"))
        }
        val attached = platform.attachedDacs()
        val candidates = if (prepared != null) attached.filter { sameAttachment(it, prepared.handle.device) } else attached
        if (candidates.isEmpty()) {
            if (prepared != null) {
                preparation = null
                try { prepared.link.close() } catch (error: Throwable) {
                    unresolvedNamedRetirement = error
                    throw OutputRetirementException("prepared output cleanup failed", error)
                }
            }
            throw DacException(if (prepared != null) DacErrorCode.DEVICE_LOST else DacErrorCode.UNSUPPORTED,
                if (prepared != null) "selected DAC is no longer attached" else "no USB DAC is attached")
        }
        var last: Throwable? = null
        var permissionMissing = false
        for (dac in candidates) {
            if (!platform.hasPermission(dac)) {
                permissionMissing = true
                if (widen && prepared == null) throw DacException(DacErrorCode.PERMISSION_DENIED, "selected DAC permission is required")
                if (prepared != null) {
                    preparation = null
                    try { prepared.link.close() } catch (error: Throwable) { unresolvedNamedRetirement = error; throw OutputRetirementException("prepared output cleanup failed", error) }
                    throw DacException(DacErrorCode.PERMISSION_DENIED, "prepared DAC permission was revoked")
                }
                continue
            }
            val binding = policy.downstreamBinding
            val classification = binding?.classify(dac)
            if (classification == UsbBindingClassification.PROTECTED_ABSENT) {
                if (widen && prepared == null) throw DacException(DacErrorCode.DEVICE_LOST, "protected USB attachment disappeared")
                if (prepared != null) {
                    preparation = null
                    try { prepared.link.close() } catch (error: Throwable) { unresolvedNamedRetirement = error; throw OutputRetirementException("prepared output cleanup failed", error) }
                    throw DacException(DacErrorCode.DEVICE_LOST, "protected USB attachment disappeared")
                }
                continue
            }
            val bypass = classification == UsbBindingClassification.DISTINCT
            val limit = if (bypass) null else policy.downstreamLimits
            if (!widen && limit != null && (request.sampleRate > limit.maxSampleRateHz || request.bitDepth !in limit.allowedValidBits)) {
                if (prepared != null) {
                    preparation = null
                    try { prepared.link.close() } catch (error: Throwable) { unresolvedNamedRetirement = error; throw OutputRetirementException("prepared output cleanup failed", error) }
                    throw DacException(DacErrorCode.UNSUPPORTED, "named PCM exceeds downstream limits")
                }
                continue
            }
            val link = try {
                val original = if (platform.supportsPlayerOriginalControls()) originalScope?.parameters(dac) else null
                if (prepared != null && originalScope != null && platform.supportsPlayerOriginalControls() && prepared.original != original)
                    throw DacException(DacErrorCode.INVALID_STATE, "prepared Player original authority changed")
                prepared?.link ?: if (original != null) platform.openPlayerDac(dac, if (original.claimSnapshot > 0) policy.dacConfig.copy(startupVolume = StartupVolume.Keep) else policy.dacConfig,
                original.generation, original.ownerId, original.claimSnapshot)
                    else platform.openDac(dac, policy.dacConfig)
            } catch (error: DacException) {
                if (widen || prepared != null) throw error
                last = error; continue
            }
            var outputOpenAttempted = false
            try {
                if (policy.dacConfig.requireHardwareVolume && !link.hasUsableVolume) throw DacException(DacErrorCode.VOLUME_UNAVAILABLE, "no usable hardware volume")
                cachePcm(link)
                val widths = if (widen && policy.allowWidening && request.encoding == StreamEncoding.PCM)
                    listOf(request.bitDepth) + listOf(16, 24, 32).filter { it > request.bitDepth }
                else listOf(request.bitDepth)
                fun allowed(candidate: StreamRequest): Boolean =
                    (limit == null || (candidate.sampleRate <= limit.maxSampleRateHz && candidate.bitDepth in limit.allowedValidBits)) &&
                        link.capabilities.altSettings.any { pcmAlternateSupports(it, candidate) }
                val exactCandidates = widths.map { request.copy(bitDepth = it) }.filter(::allowed)
                val processed = mutableListOf<StreamRequest>()
                if (widen && sourceLayout != null && request.encoding in listOf(StreamEncoding.PCM, StreamEncoding.PCM_FLOAT32) && policy.allowConversion) {
                    val alts = link.capabilities.altSettings.filter { it.format == AltFormat.PCM && it.channels == request.channels && it.validBits in listOf(16, 24, 32) }
                    val rates = mutableSetOf<Int>()
                    for (alt in alts) {
                        rates.addAll(alt.sampleRates.filter { it > 0 })
                        for (range in alt.rateRanges) {
                            if (range.minHz <= 0 || range.maxHz < range.minHz || range.stepHz < 0) continue
                            if (range.stepHz == 0) { if (range.minHz == range.maxHz) rates.add(range.minHz); continue }
                            val step = range.stepHz.toLong()
                            val n = ((request.sampleRate.toLong() - range.minHz) / step).coerceAtLeast(0)
                            val ceiling = minOf(range.maxHz, limit?.maxSampleRateHz ?: range.maxHz)
                            val last = ((ceiling.toLong() - range.minHz) / step).coerceAtLeast(0)
                            for (index in listOf(0L, n, n + 1, last)) {
                                val rate = range.minHz.toLong() + index * step
                                if (rate in range.minHz.toLong()..range.maxHz.toLong() && rate <= Int.MAX_VALUE) rates.add(rate.toInt())
                            }
                        }
                    }
                    val order = platform.rankRates(request.sampleRate, rates.toList()).withIndex().associate { it.value to it.index }
                    val candidates = rates.flatMap { rate -> listOf(32, 24, 16).map { bits -> request.copy(sampleRate = rate, bitDepth = bits, encoding = StreamEncoding.PCM) } }
                        .filter { it !in exactCandidates && allowed(it) }.sortedWith(compareBy<StreamRequest>({ if (it.sampleRate == request.sampleRate) 0 else 1 },
                            { order[it.sampleRate] ?: Int.MAX_VALUE }, { -it.bitDepth }))
                    for (candidate in candidates) {
                        val alt = alts.first { pcmAlternateSupports(it, candidate) }
                        val preview = StreamFormat(0, candidate.encoding, null, candidate.sampleRate, candidate.channels, candidate.bitDepth,
                            alt.subslotBytes, alt.subslotBytes * candidate.channels, candidate.sampleRate, alt.interfaceNumber,
                            alt.altSetting, alt.endpointAddress, alt.syncType, alt.feedbackEndpoint != null, link.capabilities.linkSpeed,
                            alt.serviceIntervalUs, false, alt.pacing ?: Pacing.Unknown)
                        val options = policy.conversionOptions.copy(sourceLayout = sourceLayout)
                        val plan = try { platform.plan(request, preview, options) } catch (error: DacException) {
                            if (error.code == DacErrorCode.UNSUPPORTED) continue
                            throw error
                        }
                        if (!plan.preservesBitPerfect) processed += candidate
                        if (processed.size == 8) break
                    }
                }
                val wireCandidates = (exactCandidates + processed).distinct().take(8)
                if (wireCandidates.isEmpty()) throw DacException(DacErrorCode.UNSUPPORTED, "no matching PCM alternate")
                val receipt = if (widen) link.negotiateLayoutCandidates(wireCandidates, constraint) else link.negotiateLayout(request, constraint)
                val wire = receipt.format
                val wireRequest = wireCandidates.singleOrNull { it.sampleRate == wire.sampleRate && it.bitDepth == wire.validBits && it.encoding == wire.encoding }
                    ?: throw DacException(DacErrorCode.INVALID_STATE, "named receipt did not match an exact candidate")
                val permutation = receipt.wireToSource
                check(receipt.constraint.positions == constraint.positions && receipt.constraint.policy == constraint.policy && wire.encoding == wireRequest.encoding && (wire.encoding != StreamEncoding.PCM_FLOAT32 || wire.subslotBytes == 4) && wire.sampleRate == wireRequest.sampleRate &&
                    wire.counterRateHz == wireRequest.sampleRate && wire.channels == wireRequest.channels && wire.validBits == wireRequest.bitDepth &&
                    wire.subslotBytes in 2..4 && wire.subslotBytes * 8 >= wireRequest.bitDepth &&
                    wire.bytesPerFrame == wire.channels * wire.subslotBytes && !wire.rateDiffersFromRequest && wire.dsdBitRate == null && permutation.size == request.channels && permutation.toSet() == constraint.positions.indices.toSet() &&
                    wire.channelMap.size == request.channels && wire.channelMap.indices.all { wire.channelMap[it].index == it && wire.channelMap[it].topology == null && wire.channelMap[it].position == constraint.positions[permutation[it]] } &&
                    (constraint.policy != PcmLayoutPolicy.EXACT_ORDER || permutation == constraint.positions.indices.toList())) { "invalid named-layout receipt" }
                if (platform.activeRoute().any { it.kind == RouteKind.WIRELESS } || platform.attachedDacs().none { sameAttachment(it, dac) } || !platform.hasPermission(dac) ||
                    prepared?.link?.session?.state?.value?.let { it != DacState.READY } == true ||
                    (bypass && binding?.classify(dac) != UsbBindingClassification.DISTINCT)) throw DacException(DacErrorCode.DEVICE_LOST, "attachment changed during negotiation")
                val conversion = if (wireRequest in processed) {
                    val options = policy.conversionOptions.copy(sourceLayout = checkNotNull(sourceLayout))
                    platform.plan(request, wire, options).also {
                        if (it.preservesBitPerfect || !policy.allowConversion || it.sourceSampleRate != request.sampleRate ||
                            it.sourceChannels != request.channels || it.sourceFrameBytes != request.channels * 4 ||
                            it.targetSampleRate != wire.sampleRate || it.targetChannels != wire.channels || it.targetFrameBytes != wire.bytesPerFrame)
                            throw DacException(DacErrorCode.UNSUPPORTED, "named PCM conversion plan disagrees with source or wire geometry")
                    }
                } else null
                outputOpenAttempted = true
                val stream = link.openLayout(receipt)
                if (link.session != null && (link.stream == null || link.stream?.format !== wire)) {
                    try { stream.close() } catch (close: Throwable) { throw OutputRetirementException("stream mismatch cleanup failed", close) }
                    throw DacException(DacErrorCode.INVALID_STATE, "opened stream differs from negotiated receipt")
                }
                if (platform.activeRoute().any { it.kind == RouteKind.WIRELESS } || platform.attachedDacs().none { sameAttachment(it, dac) } || !platform.hasPermission(dac) ||
                    (bypass && binding?.classify(dac) != UsbBindingClassification.DISTINCT)) {
                    try { stream.close() } catch (close: Throwable) { throw OutputRetirementException("attachment loss cleanup failed", close) }
                    throw DacException(DacErrorCode.DEVICE_LOST, "attachment changed during open")
                }
                var owned: PcmOutput = stream
                var trackedConverter: ConvertingOutput? = null
                val guarded = try {
                    if (conversion != null) {
                        trackedConverter = if (playerPreflight) ConvertingOutput.createForPlayer(owned, conversion)
                            else platform.convertingTracked(owned, conversion)
                        owned = checkNotNull(trackedConverter)
                    }
                    if (bypass) {
                        val guard = BoundDirectOutput(owned, checkNotNull(binding), dac)
                        owned = guard
                        guard.checkLive()
                    }
                    owned
                } catch (error: Throwable) {
                    try { owned.close() } catch (close: Throwable) { error.addSuppressed(close); throw OutputRetirementException("route guard cleanup failed", error) }
                    throw error
                }
                val writeFormat = if (conversion == null) WriteFormat(wire.sampleRate, wire.channels, wire.subslotBytes, wire.validBits, wire.counterRateHz, wire.encoding)
                    else WriteFormat(request.sampleRate, request.channels, 4, request.bitDepth, request.sampleRate, request.encoding)
                val candidate = Candidate(OutputKind.DIRECT_USB, Guarantee.NONE, if (conversion == null) "Exact named PCM selected over USB" else "Named PCM converted for selected USB output",
                    dac = dac, wireFormat = wire, conversion = conversion,
                    processing = conversion?.let { OutputConversion(it.description, it.preservesBitPerfect) },
                    commit = { Opened(guarded, writeFormat, link.session, link.stream, link.volume, { link.close() }) })
                val selected = openResolved(Resolution(decisionOf(candidate, Pass(request, RouteView(platform.activeRoute()), null), emptyList()), candidate.commit()), strictLayout = true)
                selected.trackedConverter = trackedConverter
                preparation = null
                return@synchronized selected to SelectedPcmLayout.mint(selected, wireRequest, constraint, wire, permutation, request, sourceLayout,
                    decodedValidBits, descriptorRevision, policyGeneration, wireCandidates, wireCandidates.indexOf(wireRequest))
            } catch (error: Throwable) {
                preparation = null
                try { link.close() } catch (close: Throwable) {
                    error.addSuppressed(close)
                    link.session?.let { error.addSuppressed(UsbHostSessionHandBack(it)) }
                    unresolvedNamedRetirement = error
                    throw OutputRetirementException("named output cleanup failed", error)
                }
                link.session?.let { error.addSuppressed(UsbHostSessionHandBack(it)) }
                if (error is OutputRetirementException) unresolvedNamedRetirement = error
                if (widen || prepared != null || outputOpenAttempted || error !is DacException || error.code != DacErrorCode.UNSUPPORTED) throw error
                last = error
            }
        }
        throw last ?: if (permissionMissing) DacException(DacErrorCode.PERMISSION_DENIED, "USB permission is required for a named PCM output")
            else DacException(DacErrorCode.UNSUPPORTED, "no eligible named PCM output")
    }

    private fun sameAttachment(a: DacDeviceInfo, b: DacDeviceInfo): Boolean =
        (a.device === b.device || a.device == b.device) && a.deviceName == b.deviceName && a.vendorId == b.vendorId && a.productId == b.productId

    internal fun openMatchingUsb(request: StreamRequest, matches: (DacDeviceInfo) -> Boolean): SelectedOutput =
        synchronized(lock) {
            requireIdle()
            openResolved(resolve(request, keep = true, matchesUsb = matches))
        }

    /** Open one previously selected attachment for the playback router. */
    @JvmSynthetic
    public fun openMatchingAttachment(request: StreamRequest, attachment: DacDeviceInfo): SelectedOutput =
        openMatchingUsb(request) { candidate ->
            sameAttachment(candidate, attachment) && candidate.device.deviceId == attachment.device.deviceId
        }

    /** One exact, unconverted direct attempt for the optional playback layer. */
    @JvmSynthetic
    @RestrictTo(RestrictTo.Scope.LIBRARY_GROUP)
    public fun openProtectedPcmOnce(request: StreamRequest, constraint: PcmChannelConstraint, pinnedAttachment: DacDeviceInfo? = null): ProtectedUsbOpenResult =
        openProtectedPcmOnceInternal(request, constraint, pinnedAttachment, configured = false, allowWidening = false, originalScope = null)

    /** Player-owned legacy protected path, retaining its exact stereo negotiation. */
    @RestrictTo(RestrictTo.Scope.LIBRARY_GROUP)
    public fun openPlayerProtectedPcmOnce(request: StreamRequest, constraint: PcmChannelConstraint,
        pinnedAttachment: DacDeviceInfo?, originalScope: PlayerOriginalOpenScope, playerToken: Any): ProtectedUsbOpenResult {
        val result = openProtectedPcmOnceInternal(request, constraint, pinnedAttachment, configured = false,
            allowWidening = false, originalScope = originalScope)
        if (result is ProtectedUsbOpenResult.Opened) result.output.reserveForPlayer(playerToken)
        return result
    }

    /** Configured Player path; legacy protected negotiation remains exact and stereo-limited. */
    @RestrictTo(RestrictTo.Scope.LIBRARY_GROUP)
    public fun openConfiguredProtectedPcmOnce(request: StreamRequest, constraint: PcmChannelConstraint,
        pinnedAttachment: DacDeviceInfo? = null, allowWidening: Boolean = false,
        originalScope: PlayerOriginalOpenScope? = null, playerToken: Any? = null): ProtectedUsbOpenResult {
        val result = openProtectedPcmOnceInternal(request, constraint, pinnedAttachment, configured = true,
            allowWidening = allowWidening, originalScope = originalScope)
        if (result is ProtectedUsbOpenResult.Opened && playerToken != null) result.output.reserveForPlayer(playerToken)
        return result
    }

    private fun openProtectedPcmOnceInternal(request: StreamRequest, constraint: PcmChannelConstraint,
        pinnedAttachment: DacDeviceInfo?, configured: Boolean, allowWidening: Boolean, originalScope: PlayerOriginalOpenScope?): ProtectedUsbOpenResult = synchronized(lock) {
        if (active.get() != null || playerOwner != null || preparation != null || unresolvedNamedRetirement != null)
            return ProtectedUsbOpenResult.Unresolved(DacException(DacErrorCode.INVALID_STATE, "Selector already owns output resources"))
        val dac: DacDeviceInfo
        val routes: List<OutputRoute>
        val bypass: Boolean
        try {
            if (request.encoding != StreamEncoding.PCM || request.channels !in 1..(if (configured) 8 else 2) ||
                request.bitDepth !in listOf(16, 24, 32) || request.sampleRate <= 0 ||
                request.ratePolicy != RatePolicy.EXACT || request.dsdBitRate != null ||
                !policy.allowDirectUsb || (policy.force != null && policy.force != OutputKind.DIRECT_USB))
                return ProtectedUsbOpenResult.CleanRefusal(DacException(DacErrorCode.UNSUPPORTED, "Exact direct PCM request unavailable"))
            routes = platform.activeRoute()
            if (routes.any { it.kind == RouteKind.WIRELESS })
                return ProtectedUsbOpenResult.CleanRefusal(DacException(DacErrorCode.UNSUPPORTED, "Direct USB conflicts with the active route"))
            val attached = platform.attachedDacs()
            fun matches(candidate: DacDeviceInfo): Boolean = pinnedAttachment == null ||
                (sameAttachment(candidate, pinnedAttachment) && candidate.device.deviceId == pinnedAttachment.device.deviceId)
            val matching = attached.filter(::matches)
            if (matching.isEmpty()) return ProtectedUsbOpenResult.CleanRefusal(DacException(DacErrorCode.DEVICE_LOST, "Selected USB attachment unavailable"))
            if (pinnedAttachment != null && matching.size != 1)
                return ProtectedUsbOpenResult.CleanRefusal(DacException(DacErrorCode.INVALID_STATE, "Selected USB attachment is ambiguous"))
            val candidate = matching.firstOrNull { platform.hasPermission(it) &&
                policy.downstreamBinding?.classify(it) != UsbBindingClassification.PROTECTED_ABSENT }
            if (candidate == null) return ProtectedUsbOpenResult.CleanRefusal(DacException(DacErrorCode.PERMISSION_DENIED, "No eligible permitted USB attachment"))
            dac = candidate
            val classification = policy.downstreamBinding?.classify(dac)
            if (classification == UsbBindingClassification.PROTECTED_ABSENT)
                return ProtectedUsbOpenResult.CleanRefusal(DacException(DacErrorCode.DEVICE_LOST, "USB binding changed"))
            bypass = classification == UsbBindingClassification.DISTINCT
            if (!bypass && policy.downstreamLimits?.let { request.sampleRate > it.maxSampleRateHz || request.bitDepth !in it.allowedValidBits } == true)
                return ProtectedUsbOpenResult.CleanRefusal(DacException(DacErrorCode.UNSUPPORTED, "PCM request exceeds downstream limits"))
        } catch (failure: Exception) {
            return ProtectedUsbOpenResult.CleanRefusal(failure)
        }

        val link: DirectLink = try {
            val original = if (platform.supportsPlayerOriginalControls()) originalScope?.parameters(dac) else null
            if (original != null) platform.openPlayerDac(dac, if (original.claimSnapshot > 0) policy.dacConfig.copy(startupVolume = StartupVolume.Keep) else policy.dacConfig,
                original.generation, original.ownerId, original.claimSnapshot)
            else platform.openDac(dac, policy.dacConfig)
        } catch (failure: Exception) {
            val noResources = failure.suppressed.filterIsInstance<UsbHostOpenNoResources>().singleOrNull()
            val handBack = failure.suppressed.filterIsInstance<UsbHostOpenHandBack>().singleOrNull()
            return when {
                noResources != null && handBack == null && sameAttachment(noResources.attachment, dac) && noResources.attachment.device.deviceId == dac.device.deviceId ->
                    ProtectedUsbOpenResult.CleanRefusal(failure)
                handBack != null && sameAttachment(handBack.attachment, dac) && handBack.attachment.device.deviceId == dac.device.deviceId ->
                    ProtectedUsbOpenResult.Retiring(failure, handBack.state)
                else -> ProtectedUsbOpenResult.Unresolved(failure)
            }
        }
        val session = link.session
        var stream: PcmOutput? = null
        var ownedOutput: PcmOutput? = null
        try {
            if (session == null) throw DacException(DacErrorCode.INVALID_STATE, "Direct USB session receipt unavailable")
            if (policy.dacConfig.requireHardwareVolume && !link.hasUsableVolume)
                throw DacException(DacErrorCode.VOLUME_UNAVAILABLE, "USB hardware volume unavailable")
            fun checkAttachment() {
                if (platform.attachedDacs().none { sameAttachment(it, dac) && it.device.deviceId == dac.device.deviceId } ||
                    !platform.hasPermission(dac) || (bypass && policy.downstreamBinding?.classify(dac) != UsbBindingClassification.DISTINCT))
                    throw DacException(DacErrorCode.DEVICE_LOST, "USB attachment changed during direct opening")
            }
            checkAttachment()
            require(constraint.positions.size == request.channels)
            val candidates = if (configured && allowWidening && policy.allowWidening)
                listOf(request) + listOf(24, 32).filter { it > request.bitDepth }.map { request.copy(bitDepth = it) }
                else listOf(request)
            val receipt = if (candidates.size == 1) link.negotiateLayout(request, constraint)
                else link.negotiateLayoutCandidates(candidates, constraint)
            val wire = receipt.format
            if (wire.encoding != StreamEncoding.PCM || wire.sampleRate != request.sampleRate || wire.counterRateHz != request.sampleRate ||
                wire.channels != request.channels || candidates.none { it.bitDepth == wire.validBits } || wire.subslotBytes !in 2..4 ||
                wire.validBits > wire.subslotBytes * 8 || wire.rateDiffersFromRequest ||
                (configured && (receipt.constraint.positions != constraint.positions || receipt.wireToSource.size != request.channels ||
                receipt.wireToSource.toSet() != constraint.positions.indices.toSet() || wire.channelMap.size != request.channels ||
                wire.channelMap.indices.any { wire.channelMap[it].index != it || wire.channelMap[it].topology != null ||
                    wire.channelMap[it].position != constraint.positions[receipt.wireToSource[it]] })))
                throw DacException(DacErrorCode.UNSUPPORTED, "Negotiated USB PCM does not prove the requested named tuple")
            checkAttachment()
            val candidate = directCandidate(request, dac, link, Negotiated(wire, null), bypass)
            val physicalStream = link.openLayout(receipt)
            stream = physicalStream
            if (link.stream == null || link.stream !== physicalStream)
                throw DacException(DacErrorCode.INVALID_STATE, "Physical USB stream receipt unavailable")
            checkAttachment()
            if (bypass) {
                val guarded = BoundDirectOutput(physicalStream, checkNotNull(policy.downstreamBinding), dac)
                ownedOutput = guarded
                guarded.checkLive()
            } else ownedOutput = physicalStream
            val write = WriteFormat(wire.sampleRate, wire.channels, wire.subslotBytes, wire.validBits, wire.counterRateHz, wire.encoding)
            val opened = Opened(checkNotNull(ownedOutput), write, session, link.stream, link.volume) { link.close() }
            val selected = openResolved(Resolution(decisionOf(candidate, Pass(request, RouteView(routes), null), emptyList()), opened), strictLayout = true)
            return ProtectedUsbOpenResult.Opened(selected, receipt.wireToSource)
        } catch (failure: Throwable) {
            var cleanupFailed = false
            try { (ownedOutput ?: stream)?.close() } catch (close: Throwable) { cleanupFailed = true; failure.addSuppressed(close) }
            try { link.close() } catch (close: Throwable) { cleanupFailed = true; failure.addSuppressed(close) }
            session?.let { failure.addSuppressed(UsbHostSessionHandBack.forSession(it)) }
            if (failure is Error) throw failure
            return if (session != null && !cleanupFailed) ProtectedUsbOpenResult.Retiring(failure, session.usbHandBack)
                else ProtectedUsbOpenResult.Unresolved(failure)
        }
    }

    internal fun openForHandoff(request: StreamRequest, kind: OutputKind): SelectedOutput = synchronized(lock) {
        requireIdle()
        if (policy.force != null && policy.force != kind) {
            throw DacException(DacErrorCode.INVALID_STATE, "the handoff target conflicts with the forced output policy")
        }
        openResolved(resolve(request, keep = true, forcedKind = kind))
    }

    internal fun hasAttachedUsb(matches: (DacDeviceInfo) -> Boolean): Boolean =
        platform.attachedDacs().any(matches)

    internal fun usbSerial(dac: DacDeviceInfo): String? =
        if (platform.hasPermission(dac)) platform.usbSerial(dac) else null

    @RestrictTo(RestrictTo.Scope.LIBRARY_GROUP)
    public fun reservePlayerOutput(selected: SelectedOutput, ownerToken: Any): Unit = synchronized(lock) {
        check(active.get() === selected && playerOwner == null)
        selected.reserveForPlayer(ownerToken)
    }

    /** Transfer authority only for the selector's exact live direct output. */
    @RestrictTo(RestrictTo.Scope.LIBRARY_GROUP)
    public fun adoptPlayerOutput(selected: SelectedOutput, ownerToken: Any): PlayerOwnedOutputSession = synchronized(lock) {
        val session = selected.session
        val stream = selected.stream
        if (active.get() !== selected || preparation != null || unresolvedNamedRetirement != null || playerOwner != null ||
            session == null || stream == null || !session.ownsPlayerStream(stream)) {
            throw DacException(DacErrorCode.INVALID_STATE, "output cannot be adopted by Player")
        }
        val owner = PlayerOwnedOutputSession(this, selected, ownerToken)
        if (!selected.adoptForPlayer(ownerToken) { playerOwner = owner })
            throw DacException(DacErrorCode.INVALID_STATE, "output cannot be adopted by Player")
        owner
    }

    internal fun playerBegin(owner: PlayerOwnedOutputSession, selected: SelectedOutput, token: Any, boundary: PlayerTerminalBoundary) = synchronized(lock) {
        val stream = selected.stream
        if (playerOwner !== owner || active.get() !== selected || selected.stream?.let { selected.session?.ownsPlayerStream(it) } != true ||
            stream == null || boundary.wireAcceptedFrames == null || stream.stats().framesWritten != boundary.wireAcceptedFrames ||
            !selected.revokeForPlayer(token, boundary.mutationEpoch)) {
            throw DacException(DacErrorCode.INVALID_STATE, "player output is not a live drained leg")
        }
    }

    internal fun playerCommitExact(owner: PlayerOwnedOutputSession, old: SelectedOutput, token: Any): SelectedOutput {
        val stream = old.stream
        synchronized(lock) {
            if (playerOwner !== owner || active.get() !== old || stream == null || old.session?.ownsPlayerStream(stream) != true ||
                old.playerStrictLayout() || old.playerPhysicalOutput() !== stream) {
                throw DacException(DacErrorCode.INVALID_STATE, "exact reuse needs a live plain PCM stream")
            }
        }
        // A drained stream is sealed; flush establishes the successor counter epoch.
        checkNotNull(stream).flush()
        return synchronized(lock) {
            check(playerOwner === owner && active.get() === old && old.session?.ownsPlayerStream(stream) == true)
            val replacement = SelectedOutput(stream, old.decision, old.format, old.session, stream, old.volume,
                old.playerReleaseSession(), { done, success -> playerClosed(done, success, false) }, false)
            check(replacement.adoptForPlayer(token))
            check(active.compareAndSet(old, replacement))
            replacement
        }
    }

    internal fun playerReconfigurePlain(owner: PlayerOwnedOutputSession, old: SelectedOutput, token: Any,
        next: StreamRequest, candidates: List<StreamRequest>): PlayerPcmReconfiguration {
        val session = old.session ?: return PlayerPcmReconfiguration.NeedsPhysicalReopen
        val stream = old.stream ?: return PlayerPcmReconfiguration.NeedsPhysicalReopen
        synchronized(lock) {
            if (playerOwner !== owner || active.get() !== old || !session.ownsPlayerStream(stream) ||
                !old.canPlayerReusePlain() || old.decision.wireFormat == null)
                return PlayerPcmReconfiguration.NeedsPhysicalReopen
        }
        require(candidates.isNotEmpty() && candidates.size <= 4 && candidates.all {
            it.sampleRate == next.sampleRate && it.channels == next.channels && it.encoding == next.encoding &&
                it.bitDepth >= next.bitDepth && it.encoding in setOf(StreamEncoding.PCM, StreamEncoding.PCM_U8, StreamEncoding.PCM_FLOAT32)
        })
        val changed = session.reconfigureCandidates(stream, candidates)
        try {
            val wire = changed.stream.format
            val match = candidates.firstOrNull { it.sampleRate == wire.sampleRate && it.channels == wire.channels &&
                it.encoding == wire.encoding && it.bitDepth == wire.validBits && wire.counterRateHz == it.sampleRate &&
                wire.subslotBytes * 8 >= it.bitDepth }
            val successorAccepted = !changed.rolledBack && match != null && wire.channelMap == stream.format.channelMap
            val format = WriteFormat(wire.sampleRate, wire.channels, wire.subslotBytes, wire.validBits, wire.counterRateHz, wire.encoding)
            val decision = old.decision.copy(source = if (changed.rolledBack) old.decision.source else next,
                wireFormat = wire, reason = if (changed.rolledBack) "Original PCM format restored after reconfiguration failure"
                    else "Direct USB PCM reconfigured for the successor")
            val replacement = synchronized(lock) {
                check(playerOwner === owner && active.get() === old && session.ownsPlayerStream(changed.stream))
                val result = SelectedOutput(changed.stream, decision, format, session, changed.stream, old.volume,
                    old.playerReleaseSession(), { done, success -> playerClosed(done, success, false) }, false)
                check(result.adoptForPlayer(token)); check(active.compareAndSet(old, result))
                result
            }
            return PlayerPcmReconfiguration.Replaced(replacement, changed.rollbackCause, successorAccepted)
        } catch (failure: Throwable) {
            try { old.playerRetireKeepingLevel(token) } catch (cleanup: Throwable) { failure.addSuppressed(cleanup) }
            synchronized(lock) { unresolvedNamedRetirement = failure }
            throw failure
        }
    }

    internal fun playerRelease(owner: PlayerOwnedOutputSession, old: SelectedOutput, token: Any, keep: Boolean,
        beforeSessionClose: (() -> Unit)? = null) {
        synchronized(lock) { check(playerOwner === owner && active.get() === old) }
        try {
            if (keep) old.playerRetireKeepingLevel(token, beforeSessionClose) else old.playerRetireFinal(token)
        } catch (failure: Throwable) {
            synchronized(lock) { unresolvedNamedRetirement = failure }
            throw failure
        }
    }

    internal fun playerRetireConverter(owner: PlayerOwnedOutputSession, old: SelectedOutput, token: Any,
        transfer: PlayerConverterTransfer, beforeSessionClose: (() -> Unit)? = null) {
        synchronized(lock) { check(playerOwner === owner && active.get() === old) }
        try {
            old.retirePlayerConverter(token, transfer, beforeSessionClose)
        } catch (failure: Throwable) {
            synchronized(lock) { unresolvedNamedRetirement = failure }
            throw failure
        }
    }

    internal fun playerCancelAdoption(owner: PlayerOwnedOutputSession, selected: SelectedOutput, token: Any): Boolean = synchronized(lock) {
        playerOwner === owner && active.get() === selected && selected.cancelPlayerAdoption(token) { playerOwner = null }
    }

    internal fun playerReleaseComplete(owner: PlayerOwnedOutputSession, old: SelectedOutput) = synchronized(lock) {
        val receipt = old.session?.usbHandBack?.value
        check(playerOwner === owner && old.stream?.playerCloseFailure == null && unresolvedNamedRetirement == null &&
            (receipt == UsbHostHandBack.Released || receipt is UsbHostHandBack.Detached && receipt.detail == null))
        active.compareAndSet(old, null)
        playerOwner = null
    }

    private fun openResolved(resolved: Resolution, strictLayout: Boolean = false): SelectedOutput {
        val opened = checkNotNull(resolved.opened)
        return SelectedOutput(
            output = opened.output,
            decision = resolved.decision,
            format = opened.format,
            session = opened.session,
            stream = opened.stream,
            volume = opened.volume,
            releaseSession = opened.releaseSession,
            onClosed = { done, success -> playerClosed(done, success, strictLayout) },
            strictLayout = strictLayout,
        ).also { selected ->
            // SourceFidelityOutput only changes reporting; its PCM target remains the writer.
            // Guarded and transforming wrappers need their own pump/retirement authority.
            selected.trackedConverter = when (val pcm = opened.output) {
                is ConvertingOutput -> pcm
                is SourceFidelityOutput -> pcm.target as? ConvertingOutput
                else -> null
            }
            active.set(selected)
        }
    }

    private fun playerClosed(done: SelectedOutput, success: Boolean, strictLayout: Boolean) {
        val owner = playerOwner
        if (owner != null && owner.outputClosed(done, success)) {
            if (!success) unresolvedNamedRetirement = done.playerCloseFailure() ?: IllegalStateException("player output retirement failed")
        } else if (success || !strictLayout) active.compareAndSet(done, null)
    }

    private fun requireIdle() {
        if (active.get() != null || playerOwner != null || preparation != null || unresolvedNamedRetirement != null) {
            throw DacException(
                DacErrorCode.INVALID_STATE,
                "close the output or prepared DAC this selector owns before selecting again",
            )
        }
    }

    // ---- the decision ----

    private class Opened(
        val output: PcmOutput,
        val format: WriteFormat,
        val session: DacSession? = null,
        val stream: DacStream? = null,
        val volume: DacVolume? = null,
        /** Gives back what the output sits on: the DAC session. */
        val releaseSession: () -> Unit = {},
    )

    private class Resolution(val decision: OutputDecision, val opened: Opened?)

    /** An output that can be used, looked at but not yet opened for good. */
    private class Candidate(
        val kind: OutputKind,
        val guarantee: Guarantee,
        val reason: String,
        val dac: DacDeviceInfo? = null,
        val conversion: ConversionPlan? = null,
        val wireFormat: StreamFormat? = null,
        val processing: OutputConversion? = null,
        val route: OutputRoute? = null,
        /** Opens it for good. */
        val commit: () -> Opened,
        /** Gives back what the look opened; for a candidate that is committed, nothing more to do. */
        val release: () -> Unit = {},
    )

    private sealed interface Attempt {
        class Ready(val candidate: Candidate) : Attempt

        class Rejected(val rejection: Rejection, val cause: DacException?) : Attempt
    }

    /** The routes media is sent to, sorted into what matters here. */
    private class RouteView(val devices: List<OutputRoute>) {
        val wireless: OutputRoute? = devices.firstOrNull { it.kind == RouteKind.WIRELESS }
        val usb: OutputRoute? = devices.firstOrNull { it.kind == RouteKind.USB }
        val primary: OutputRoute? = wireless ?: usb ?: devices.firstOrNull()
    }

    /** What one pass over the candidates learns on the way. */
    private class Pass(
        val request: StreamRequest,
        val route: RouteView,
        val matchesUsb: ((DacDeviceInfo) -> Boolean)?,
        val playerPreflight: Boolean = false,
        val originalScope: PlayerOriginalOpenScope? = null,
    ) {
        var needsPermission: DacDeviceInfo? = null
    }

    private fun resolve(
        request: StreamRequest,
        keep: Boolean,
        matchesUsb: ((DacDeviceInfo) -> Boolean)? = null,
        forcedKind: OutputKind? = null,
        playerPreflight: Boolean = false,
        originalScope: PlayerOriginalOpenScope? = null,
    ): Resolution {
        val pass = Pass(request, RouteView(platform.activeRoute()), matchesUsb, playerPreflight, originalScope)
        val rejected = mutableListOf<Rejection>()
        val forced = if (matchesUsb != null) OutputKind.DIRECT_USB else forcedKind ?: policy.force
        var firstFailure: DacException? = null
        for (kind in if (forced != null) listOf(forced) else ORDER) {
            for (attempt in attempts(kind, pass)) {
                when (attempt) {
                    is Attempt.Rejected -> {
                        rejected += attempt.rejection
                        if (firstFailure == null) firstFailure = attempt.cause ?: failureOf(attempt.rejection)
                    }
                    is Attempt.Ready -> {
                        val candidate = attempt.candidate
                        val decision = decisionOf(candidate, pass, rejected)
                        if (!keep) {
                            candidate.release.quietly()
                            return Resolution(decision, null)
                        }
                        try {
                            return Resolution(decision, candidate.commit())
                        } catch (error: DacException) {
                            candidate.release.quietly()
                            rejected += rejectionOf(kind, error, null)
                            if (firstFailure == null) firstFailure = error
                        } catch (error: Throwable) {
                            candidate.release.quietly()
                            throw error
                        }
                    }
                }
            }
        }
        // Nothing worked. A forced output reports its own failure; otherwise every rejection is listed.
        if (forced != null) throw checkNotNull(firstFailure)
        throw DacException(
            DacErrorCode.UNSUPPORTED,
            "no output can play ${describe(request)}: " + rejected.joinToString("; ") { "${it.kind}: ${it.why}" },
        )
    }

    private fun decisionOf(candidate: Candidate, pass: Pass, rejected: List<Rejection>): OutputDecision =
        OutputDecision(
            kind = candidate.kind,
            guarantee = candidate.guarantee,
            reason = candidate.reason,
            route = candidate.route ?: pass.route.primary,
            dac = candidate.dac,
            conversion = candidate.conversion,
            needsUsbPermission = if (candidate.kind == OutputKind.DIRECT_USB) null else pass.needsPermission,
            alternativesRejected = rejected.toList(),
            source = pass.request,
            wireFormat = candidate.wireFormat,
            processing = candidate.processing,
        )

    private fun attempts(kind: OutputKind, pass: Pass): Sequence<Attempt> {
        if (kind != OutputKind.DIRECT_USB && policy.downstreamLimits != null &&
            (kind != OutputKind.AAUDIO_EXCLUSIVE || policy.downstreamBinding == null)) {
            return sequenceOf(reject(kind, RejectionReason.POLICY,
                "the platform output cannot verify the configured downstream decoder limits"))
        }
        if (kind != OutputKind.DIRECT_USB && pass.request.encoding in listOf(StreamEncoding.DSD_NATIVE, StreamEncoding.DOP)) {
            return androidDsdAttempts(kind, pass)
        }
        return when (kind) {
        OutputKind.DIRECT_USB -> directAttempts(pass)
        OutputKind.ANDROID_BIT_PERFECT -> sequence { yield(bitPerfectAttempt(pass)) }
        OutputKind.AAUDIO_EXCLUSIVE -> sequence { yield(aaudioAttempt(pass)) }
        OutputKind.ANDROID_STANDARD -> sequence { yield(standardAttempt(pass)) }
        }
    }

    /** PCM targets are finite and lower-first around the DSD intermediate rate. */
    private fun androidDsdAttempts(kind: OutputKind, pass: Pass): Sequence<Attempt> = sequence {
        val source = pass.request
        val bitRate = source.dsdBitRate
        if (!canConvertDsd(source)) {
            yield(reject(kind, RejectionReason.REQUEST_NOT_SUPPORTED,
                "DSD-to-PCM conversion requires supported source format and explicit conversion consent"))
            return@sequence
        }
        val rate = checkNotNull(bitRate)
        val rates = listOf(44_100, 48_000, 88_200, 96_000, 176_400, 192_000, 352_800, 384_000, 705_600)
        val floatTarget = kind == OutputKind.AAUDIO_EXCLUSIVE && policy.aaudioConfig.floatSamples
        val depths = if (floatTarget) listOf(32) else if (platform.apiLevel >= 31) listOf(24, 32, 16) else listOf(16)
        for (targetRate in platform.rankRates(rate / 16, rates)) for (depth in depths) {
            val target = StreamRequest.pcm(targetRate, source.channels, depth)
            val targetPass = Pass(target, pass.route, pass.matchesUsb)
            val attempt = when (kind) {
                OutputKind.ANDROID_BIT_PERFECT -> bitPerfectAttempt(targetPass)
                OutputKind.AAUDIO_EXCLUSIVE -> aaudioAttempt(targetPass, requireStreamMatch = true)
                OutputKind.ANDROID_STANDARD -> standardAttempt(targetPass)
                OutputKind.DIRECT_USB -> error("direct output has its own negotiation")
            }
            if (attempt !is Attempt.Ready) {
                yield(attempt)
                continue
            }
            val candidate = attempt.candidate
            val gain = if (targetRate == rate / 16) 0.0 else policy.conversionOptions.headroomDb
            val description = "${if (source.encoding == StreamEncoding.DOP) "DoP unpacked" else "Native DSD"} converted to $depth-bit PCM at $targetRate Hz; resampling gain $gain dB"
            val sourceRate = if (source.encoding == StreamEncoding.DOP) rate / 16 else rate / 8
            val written = if (source.encoding == StreamEncoding.DOP)
                WriteFormat(sourceRate, source.channels, 3, 24, sourceRate, StreamEncoding.DOP)
            else WriteFormat(sourceRate, source.channels, 1, 8, sourceRate, StreamEncoding.DSD_NATIVE)
            yield(Attempt.Ready(Candidate(
                kind = kind,
                guarantee = Guarantee.NONE,
                reason = "${candidate.reason} $description; the result is not bit-perfect.",
                processing = OutputConversion(description, false),
                route = candidate.route,
                commit = {
                    val opened = candidate.commit()
                    try {
                        val options = policy.conversionOptions.copy(headroomDb = gain, sourceLayout = null)
                        val converted = DsdPcmOutput(opened.output, rate, source.channels, targetRate,
                            source.channels, if (floatTarget) PcmLayout.FLOAT_32 else when (depth) {
                                24 -> PcmLayout.PCM_24_PACKED
                                32 -> PcmLayout.PCM_32
                                else -> PcmLayout.PCM_16
                            }, options)
                        val convertedSource = if (source.encoding == StreamEncoding.DOP) DopInputOutput(converted, source.channels, 3) else converted
                        val output = if (opened.output is RouteGuardedOutput) RouteGuardedOutput(convertedSource, opened.output.guard, false) else convertedSource
                        Opened(output, written, opened.session, opened.stream, opened.volume, opened.releaseSession)
                    } catch (error: Throwable) {
                        try { opened.output.close() } catch (closeError: Throwable) { error.addSuppressed(closeError) }
                        throw error
                    }
                },
                release = candidate.release,
            )))
        }
    }

    private fun canConvertDsd(source: StreamRequest): Boolean {
        val rate = source.dsdBitRate ?: return false
        if (!policy.allowConversion || source.channels !in 1..8 ||
            rate !in listOf(2_822_400, 5_644_800, 11_289_600)) return false
        return when (source.encoding) {
            StreamEncoding.DSD_NATIVE -> source.sampleRate == 0 && source.bitDepth == 0
            StreamEncoding.DOP -> policy.allowDopPcmConversion && source.sampleRate == rate / 16 && source.bitDepth == 24
            else -> false
        }
    }

    // ---- 1. direct USB ----

    private fun directAttempts(pass: Pass): Sequence<Attempt> = sequence {
        val kind = OutputKind.DIRECT_USB
        if (!policy.allowDirectUsb) {
            yield(reject(kind, RejectionReason.POLICY, "the app asked not to take the DAC away from other apps (allowDirectUsb is off)"))
            return@sequence
        }
        pass.route.wireless?.let { wireless ->
            yield(
                reject(
                    kind,
                    RejectionReason.ROUTE_UNSUITABLE,
                    "audio is routed to ${wireless.name}, a Bluetooth or cast output: a USB DAC would not be where the listener is",
                ),
            )
            return@sequence
        }
        val attached = platform.attachedDacs()
        val dacs = pass.matchesUsb?.let { attached.filter(it) } ?: attached
        if (pass.matchesUsb != null && dacs.size != 1) {
            yield(reject(kind, RejectionReason.NOT_AVAILABLE, "the USB target is absent or ambiguous"))
            return@sequence
        }
        if (dacs.isEmpty()) {
            yield(reject(kind, RejectionReason.NOT_AVAILABLE, "no USB DAC is attached"))
            return@sequence
        }
        for (dac in dacs) {
            if (!platform.hasPermission(dac)) {
                if (pass.needsPermission == null) pass.needsPermission = dac
                yield(
                    reject(
                        kind,
                        RejectionReason.PERMISSION_MISSING,
                        "the app has no USB permission for ${dac.productName}: ask with UsbDac.requestPermission and select again",
                    ),
                )
                continue
            }
            yield(directAttempt(pass.request, dac, pass.playerPreflight, pass.originalScope))
        }
    }

    private enum class DsdFallback { NONE, DOP, PCM, DOP_PCM }
    private class Negotiated(val format: StreamFormat, val plan: ConversionPlan?, val dsdFallback: DsdFallback = DsdFallback.NONE, val driver: DriverPlaybackDecision? = null)

    private fun directAttempt(request: StreamRequest, dac: DacDeviceInfo, playerPreflight: Boolean, originalScope: PlayerOriginalOpenScope?): Attempt {
        val kind = OutputKind.DIRECT_USB
        val binding = policy.downstreamBinding
        val classification = binding?.classify(dac)
        if (classification == UsbBindingClassification.PROTECTED_ABSENT) {
            return reject(kind, RejectionReason.POLICY, "protected USB attachment disappeared; only the bound independent AAudio route is eligible")
        }
        val bypassLimits = classification == UsbBindingClassification.DISTINCT
        val link = try {
            val original = if (platform.supportsPlayerOriginalControls()) originalScope?.parameters(dac) else null
            if (original != null) platform.openPlayerDac(dac, if (original.claimSnapshot > 0) policy.dacConfig.copy(startupVolume = StartupVolume.Keep) else policy.dacConfig,
                original.generation, original.ownerId, original.claimSnapshot)
            else platform.openDac(dac, policy.dacConfig)
        } catch (error: DacException) {
            return Attempt.Rejected(rejectionOf(kind, error, dac.productName), error)
        }
        try {
            if (policy.dacConfig.requireHardwareVolume && !link.hasUsableVolume) {
                link.closeQuietly()
                val rejected = reject(
                    kind,
                    RejectionReason.NO_HARDWARE_VOLUME,
                    "${dac.productName} has no usable hardware volume, so a stream would play at the DAC's own level " +
                        "(allow it with DacConfig.requireHardwareVolume = false)",
                    DacErrorCode.VOLUME_UNAVAILABLE,
                )
                val cause = failureOf(rejected.rejection)
                link.session?.let { cause.addSuppressed(UsbHostSessionHandBack(it)) }
                return Attempt.Rejected(rejected.rejection, cause)
            }
            cachePcm(link)
            val negotiated = negotiate(link, request, bypassLimits)
            if (bypassLimits && binding?.classify(dac) != UsbBindingClassification.DISTINCT) {
                throw DacException(DacErrorCode.DEVICE_LOST, "independent USB attachment changed during negotiation")
            }
            return Attempt.Ready(directCandidate(request, dac, link, negotiated, bypassLimits, playerPreflight))
        } catch (error: DacException) {
            link.closeQuietly()
            link.session?.let { error.addSuppressed(UsbHostSessionHandBack(it)) }
            return Attempt.Rejected(rejectionOf(kind, error, dac.productName), error)
        } catch (error: Throwable) {
            link.closeQuietly()
            throw error
        }
    }

    private fun permitsWire(format: StreamFormat, bypassLimits: Boolean): Boolean {
        if (format.encoding == StreamEncoding.DOP && policy.dopSupport != DopSupport.CONFIRMED) return false
        if (bypassLimits) return true
        val limit = policy.downstreamLimits ?: return true
        // Native DSD is not PCM; the supplied PCM/DoP carrier limits cannot prove its compatibility.
        if (format.encoding == StreamEncoding.DSD_NATIVE) return false
        return format.sampleRate <= limit.maxSampleRateHz && format.validBits in limit.allowedValidBits
    }

    /** Settle [request] exactly first, then try permitted conversions in ranked order. */
    private fun negotiate(link: DirectLink, request: StreamRequest, bypassLimits: Boolean): Negotiated {
        if (link.supportsDriverPlayback) {
            val decision = link.resolvePlayback(request.copy(ratePolicy = RatePolicy.EXACT), policy, bypassLimits)
            if (!permitsWire(decision.format, bypassLimits)) throw DacException(DacErrorCode.UNSUPPORTED, "driver returned a disallowed wire format")
            return Negotiated(decision.format, null, driver = decision)
        }
        if (request.encoding == StreamEncoding.PCM) return negotiatePcmCandidates(link, request, bypassLimits)
        if (request.encoding == StreamEncoding.PCM_FLOAT32 && policy.allowConversion &&
            link.capabilities.altSettings.isNotEmpty() && !hasFloatAlternate(link.capabilities.altSettings, request)) {
            return negotiatePcmCandidates(link, request, bypassLimits)
        }
        val exact = request.copy(ratePolicy = RatePolicy.EXACT)
        val first = if (request.encoding == StreamEncoding.DOP && policy.dopSupport != DopSupport.CONFIRMED) {
            DacException(DacErrorCode.UNSUPPORTED, "DoP decoder support has not been confirmed")
        } else try {
            val format = link.negotiate(exact)
            if (permitsWire(format, bypassLimits) && format.encoding == request.encoding && format.channels == request.channels &&
                (request.encoding == StreamEncoding.DSD_NATIVE || format.sampleRate == request.sampleRate)) {
                return Negotiated(format, null)
            }
            DacException(DacErrorCode.UNSUPPORTED, "negotiated wire format exceeds downstream limits")
        } catch (error: DacException) {
            error
        }
        if (first.code != DacErrorCode.UNSUPPORTED) throw first
        if (request.encoding == StreamEncoding.DSD_NATIVE || request.encoding == StreamEncoding.DOP) {
            val bitRate = request.dsdBitRate ?: throw first
            if (request.encoding == StreamEncoding.DSD_NATIVE && policy.dopSupport == DopSupport.CONFIRMED) {
                try {
                    val dop = link.negotiate(StreamRequest.dop(bitRate, request.channels))
                    if (dop.encoding == StreamEncoding.DOP && dop.sampleRate == bitRate / 16 &&
                        dop.channels == request.channels && dop.subslotBytes in 3..4 && permitsWire(dop, bypassLimits)) {
                        return Negotiated(dop, null, DsdFallback.DOP)
                    }
                } catch (error: DacException) {
                    if (error.code != DacErrorCode.UNSUPPORTED) throw error
                }
            }
            if (canConvertDsd(request)) {
                try {
                    val pcm = negotiate(link, StreamRequest.pcm(bitRate / 16, request.channels, 24), bypassLimits)
                    if (pcm.format.encoding == StreamEncoding.PCM) return Negotiated(pcm.format, null, if (request.encoding == StreamEncoding.DOP) DsdFallback.DOP_PCM else DsdFallback.PCM)
                } catch (error: DacException) {
                    if (error.code != DacErrorCode.UNSUPPORTED) throw error
                }
            }
            throw first
        }
        throw first
    }

    private fun hasFloatAlternate(alts: List<AltSetting>, request: StreamRequest): Boolean =
        alts.any { pcmAlternateSupports(it, request) }

    /** Construct and validate the complete PCM candidate set before programming a clock. */
    private fun negotiatePcmCandidates(link: DirectLink, request: StreamRequest, bypassLimits: Boolean): Negotiated {
        val exact = request.copy(ratePolicy = RatePolicy.EXACT)
        if (link.capabilities.altSettings.isEmpty()) {
            val limit = if (bypassLimits) null else policy.downstreamLimits
            if (limit != null && (request.sampleRate > limit.maxSampleRateHz || request.bitDepth !in limit.allowedValidBits)) {
                throw DacException(DacErrorCode.UNSUPPORTED, "exact PCM request exceeds downstream limits")
            }
            val format = link.negotiate(exact)
            if (!permitsWire(format, bypassLimits) || format.encoding != StreamEncoding.PCM ||
                format.sampleRate != request.sampleRate || format.channels != request.channels || format.validBits != request.bitDepth) {
                throw DacException(DacErrorCode.UNSUPPORTED, "unknown descriptors did not provide the exact PCM request")
            }
            return Negotiated(format, null)
        }
        val alts = link.capabilities.altSettings.filter { it.format == AltFormat.PCM && it.channels == request.channels }
        val pairs = mutableSetOf<Pair<Int, Int>>()
        val standardRates = listOf(8000, 11025, 16000, 22050, 32000, 44100, 48000, 88200, 96000,
            176400, 192000, 352800, 384000, 705600, 768000)
        fun addRange(depth: Int, range: RateRange) {
            if (range.minHz <= 0 || range.maxHz < range.minHz || range.stepHz < 0) return
            fun add(rate: Int) {
                if (rate in range.minHz..range.maxHz && (range.stepHz == 0 ||
                        (rate.toLong() - range.minHz) % range.stepHz == 0L)) pairs += rate to depth
            }
            if (range.stepHz == 0) {
                if (range.minHz == range.maxHz) add(range.minHz)
            } else {
                val step = range.stepHz.toLong()
                val n = ((request.sampleRate.toLong() - range.minHz) / step).coerceAtLeast(0)
                val ceiling = minOf(range.maxHz, (if (bypassLimits) null else policy.downstreamLimits?.maxSampleRateHz) ?: range.maxHz)
                val limitIndex = ((ceiling.toLong() - range.minHz) / step).coerceAtLeast(0)
                for (index in listOf(0L, n, n + 1, limitIndex, (range.maxHz.toLong() - range.minHz) / step)) {
                    val value = range.minHz.toLong() + index * step
                    if (value <= Int.MAX_VALUE) add(value.toInt())
                }
                standardRates.forEach(::add)
                for (divisor in 1..request.sampleRate.coerceAtLeast(1)) {
                    if (divisor.toLong() * divisor > request.sampleRate) break
                    if (request.sampleRate % divisor == 0) {
                        add(divisor)
                        add(request.sampleRate / divisor)
                    }
                }
                val familyStep = if (request.sampleRate % 11025 == 0) 11025 else if (request.sampleRate % 8000 == 0) 8000 else 0
                if (familyStep > 0) {
                    val maximum = minOf(range.maxHz, (if (bypassLimits) null else policy.downstreamLimits?.maxSampleRateHz) ?: range.maxHz, 768_000)
                    for (rate in familyStep..maximum step familyStep) add(rate)
                }
            }
        }
        // Each alternate offers the request depth its container carries (pcmRequestDepth), so a 3/20
        // alternate is a 24-bit candidate as in the core (DESC2-1). Downstream limits apply to the
        // wire's own valid bits.
        val limits = if (bypassLimits) null else policy.downstreamLimits
        val usable = alts.filter { alt -> limits == null || alt.validBits in limits.allowedValidBits }
        for (alt in usable) {
            val depth = pcmRequestDepth(alt.subslotBytes, alt.validBits) ?: continue
            alt.sampleRates.forEach { if (it > 0) pairs += it to depth }
            alt.rateRanges.forEach { addRange(depth, it) }
        }
        val eligible = pairs.filter { (rate, depth) ->
            rate > 0 && depth in listOf(16, 24, 32) &&
                (limits == null || rate <= limits.maxSampleRateHz) &&
                ((rate == request.sampleRate && depth == request.bitDepth) || policy.allowConversion ||
                    (policy.allowWidening && rate == request.sampleRate && depth > request.bitDepth))
        }
        val rank = platform.rankRates(request.sampleRate, eligible.map { it.first }).withIndex().associate { it.value to it.index }
        val ordered = eligible.sortedWith(compareBy<Pair<Int, Int>>(
            { rank[it.first] ?: Int.MAX_VALUE },
            { if (it.second >= request.bitDepth) 0 else 1 },
            { kotlin.math.abs(it.second - request.bitDepth) },
        ))
        fun supports(alt: AltSetting, rate: Int, depth: Int): Boolean =
            pcmAlternateSupports(alt, exact.copy(sampleRate = rate, bitDepth = depth, encoding = StreamEncoding.PCM))
        val candidates = mutableListOf<StreamRequest>()
        for ((rate, depth) in ordered) {
            // The core ranks an alternate that keeps every requested bit first
            // (negotiate.rs TRUNCATING_ALTERNATE_PENALTY); plan against the wire it would pick.
            val alt = usable.filter { supports(it, rate, depth) }.minByOrNull { if (it.validBits == depth) 0 else 1 } ?: continue
            val target = exact.copy(sampleRate = rate, bitDepth = depth, encoding = StreamEncoding.PCM)
            // A wire with fewer valid bits than the request depth is never the request as it is.
            if (request.encoding != StreamEncoding.PCM || rate != request.sampleRate || depth != request.bitDepth || alt.validBits != depth) {
                val layout = StreamFormat(0, StreamEncoding.PCM, null, rate, alt.channels, alt.validBits,
                    alt.subslotBytes, alt.subslotBytes * alt.channels, rate, alt.interfaceNumber,
                    alt.altSetting, alt.endpointAddress, alt.syncType, alt.feedbackEndpoint != null,
                    link.capabilities.linkSpeed, alt.serviceIntervalUs, false, alt.pacing ?: Pacing.Unknown)
                val options = if (rate == request.sampleRate) policy.conversionOptions.copy(headroomDb = 0.0) else policy.conversionOptions
                // A failed origin transform is terminal; do not guess that a different target fixes it.
                val plan = platform.plan(request, layout, options)
                if ((plan.preservesBitPerfect && !policy.allowWidening) ||
                    (!plan.preservesBitPerfect && !policy.allowConversion) || plan.kind == ConversionKind.NONE) continue
            }
            candidates += target
            if (candidates.size == 8) break
        }
        if (candidates.isEmpty()) throw DacException(DacErrorCode.UNSUPPORTED, "no descriptor-proven permitted PCM candidate")
        val format = link.negotiateCandidates(candidates)
        // The negotiated format reports the alternate's own valid bits; match the request depth they carry.
        val carried = pcmRequestDepth(format.subslotBytes, format.validBits)
        val selected = candidates.firstOrNull { it.sampleRate == format.sampleRate && it.bitDepth == carried }
            ?: throw DacException(DacErrorCode.UNSUPPORTED, "negotiation returned an unplanned PCM format")
        if (!permitsWire(format, bypassLimits) || format.encoding != StreamEncoding.PCM || format.channels != request.channels) {
            throw DacException(DacErrorCode.UNSUPPORTED, "negotiation returned an incompatible PCM layout")
        }
        if (request.encoding == StreamEncoding.PCM && selected.sampleRate == request.sampleRate && selected.bitDepth == request.bitDepth &&
            format.validBits == request.bitDepth) return Negotiated(format, null)
        val options = if (selected.sampleRate == request.sampleRate) policy.conversionOptions.copy(headroomDb = 0.0) else policy.conversionOptions
        val plan = platform.plan(request, format, options)
        if ((plan.preservesBitPerfect && !policy.allowWidening) || (!plan.preservesBitPerfect && !policy.allowConversion) || plan.kind == ConversionKind.NONE) {
            throw DacException(DacErrorCode.UNSUPPORTED, "negotiated conversion is not permitted")
        }
        return Negotiated(format, plan)
    }

    /**
     * The DSD-to-PCM converter target for a signed PCM wire: the wire's own valid bits,
     * left-justified in its subslot, as the core's `playback.rs` `engine_for` targets
     * `SampleFormat::int(valid_bits, subslot_bytes)`. A 3/20 wire carries a 24-bit request
     * (`pcmRequestDepth`; Frmts20 §2.3.1.3, the device discards the bits below its resolution), so
     * the converter quantizes to 20 bits and leaves the low four zero (FMT2-2).
     */
    private fun dsdPcmTarget(format: StreamFormat, refusal: String): Pair<Int, Int> {
        if (pcmRequestDepth(format.subslotBytes, format.validBits) == null || format.validBits !in 8..format.subslotBytes * 8) {
            throw DacException(DacErrorCode.UNSUPPORTED, refusal)
        }
        return format.validBits to format.subslotBytes
    }

    private fun directCandidate(request: StreamRequest, dac: DacDeviceInfo, link: DirectLink, negotiated: Negotiated, bypassLimits: Boolean, playerPreflight: Boolean = false): Candidate {
        negotiated.driver?.let { return driverCandidate(request, dac, link, it, bypassLimits, playerPreflight) }
        val format = negotiated.format
        val plan = negotiated.plan
        val unsynchronized = format.pacing == Pacing.Unsynchronized ||
            (format.pacing == Pacing.Unknown && format.syncType == SyncType.ASYNCHRONOUS && !format.explicitFeedback)
        val guarantee = if (negotiated.dsdFallback !in listOf(DsdFallback.PCM, DsdFallback.DOP_PCM) && (plan?.preservesBitPerfect ?: true) && !unsynchronized) Guarantee.VERIFIED_BY_LIBRARY else Guarantee.NONE
        val reason = buildString {
            append("The library drives ${dac.productName} directly over USB (${describe(format)}): ")
            append("Android's mixer, resampler and volume are out of the path. Live stream diagnostics report whether clock and feedback are verified.")
            if (negotiated.dsdFallback == DsdFallback.DOP) append(" Native DSD is framed as DoP for the confirmed decoder.")
            if (negotiated.dsdFallback in listOf(DsdFallback.PCM, DsdFallback.DOP_PCM)) {
                val gain = if (format.sampleRate != checkNotNull(request.dsdBitRate) / 16) policy.conversionOptions.headroomDb else 0.0
                append(" ${if (negotiated.dsdFallback == DsdFallback.DOP_PCM) "DoP is validated, unpacked and converted" else "Native DSD is converted"} to PCM and is not bit-perfect; resampling gain $gain dB.")
            }
            if (plan != null) {
                if (plan.preservesBitPerfect) {
                    append(" The DAC does not run the request as it is, so the audio is first converted without changing any sample value: ${plan.description}")
                } else {
                    append(" The DAC cannot run the request as it is, so the audio is converted first and the result is not bit-perfect: ${plan.description}")
                }
            }
            if (unsynchronized) {
                append(" The DAC's endpoint has no feedback endpoint, so the stream is paced at the nominal rate and is never verified.")
            }
            if (!link.hasUsableVolume) append(" The DAC has no hardware volume: the app cannot control the level.")
        }
        // What the host writes: the wire layout, or, behind a converter, the request's own.
        val written = if (negotiated.dsdFallback == DsdFallback.DOP_PCM) {
            WriteFormat(request.sampleRate, request.channels, 3, 24, request.sampleRate, StreamEncoding.DOP)
        } else if (negotiated.dsdFallback != DsdFallback.NONE) {
            val byteRate = checkNotNull(request.dsdBitRate) / 8
            WriteFormat(byteRate, request.channels, 1, 8, byteRate, StreamEncoding.DSD_NATIVE)
        } else if (plan == null) {
            WriteFormat(format.sampleRate, format.channels, format.subslotBytes, format.validBits, format.counterRateHz, format.encoding)
        } else {
            layoutOf(request)
        }
        return Candidate(
            kind = OutputKind.DIRECT_USB,
            guarantee = guarantee,
            reason = reason,
            dac = dac,
            conversion = plan,
            wireFormat = format,
            processing = when (negotiated.dsdFallback) {
                DsdFallback.DOP -> OutputConversion("Native DSD framed as DoP for confirmed decoder", true)
                DsdFallback.PCM, DsdFallback.DOP_PCM -> {
                    val gain = if (format.sampleRate != checkNotNull(request.dsdBitRate) / 16) policy.conversionOptions.headroomDb else 0.0
                    OutputConversion("${if (negotiated.dsdFallback == DsdFallback.DOP_PCM) "DoP unpacked" else "Native DSD"} converted to PCM; resampling gain $gain dB", false)
                }
                DsdFallback.NONE -> plan?.let { OutputConversion(it.description, it.preservesBitPerfect) }
            },
            commit = {
                if (bypassLimits && policy.downstreamBinding?.classify(dac) != UsbBindingClassification.DISTINCT) {
                    throw DacException(DacErrorCode.DEVICE_LOST, "independent USB attachment changed before opening")
                }
                val stream = link.openStream(format)
                val output = try {
                    if (bypassLimits && policy.downstreamBinding?.classify(dac) != UsbBindingClassification.DISTINCT) {
                        throw DacException(DacErrorCode.DEVICE_LOST, "independent USB attachment changed during opening")
                    }
                    when (negotiated.dsdFallback) {
                        DsdFallback.DOP -> DsdDopOutput(stream, request.channels, format.subslotBytes, true)
                        DsdFallback.PCM, DsdFallback.DOP_PCM -> {
                            val (bits, slot) = dsdPcmTarget(format, "unsupported DSD-to-PCM wire layout")
                            val bitRate = checkNotNull(request.dsdBitRate)
                            val options = if (format.sampleRate == bitRate / 16) policy.conversionOptions.copy(headroomDb = 0.0, sourceLayout = null)
                                else policy.conversionOptions.copy(sourceLayout = null)
                            val converted = DsdPcmOutput(stream, bitRate, request.channels, format.sampleRate, format.channels, bits, slot, options)
                            if (negotiated.dsdFallback == DsdFallback.DOP_PCM) DopInputOutput(converted, request.channels, 3) else converted
                        }
                        DsdFallback.NONE -> if (plan == null) stream else if (playerPreflight) ConvertingOutput.createForPlayer(stream, plan) else platform.converting(stream, plan)
                    }
                } catch (error: Throwable) {
                    runCatching { stream.close() }
                    throw error
                }
                val guarded = if (bypassLimits) {
                    val guardedOutput = BoundDirectOutput(output, checkNotNull(policy.downstreamBinding), dac)
                    try { guardedOutput.checkLive() } catch (error: Throwable) {
                        runCatching { guardedOutput.close() }.onFailure(error::addSuppressed)
                        throw error
                    }
                    guardedOutput
                } else output
                Opened(guarded, written, session = link.session, stream = link.stream, volume = link.volume, releaseSession = { link.close() })
            },
            release = { link.close() },
        )
    }

    /** Open exactly the format chosen by the shared driver; wrappers only realize that decision. */
    private fun driverCandidate(request: StreamRequest, dac: DacDeviceInfo, link: DirectLink, choice: DriverPlaybackDecision, bypassLimits: Boolean, playerPreflight: Boolean): Candidate {
        val format = choice.format
        val inputSlot = choice.sourceFrameBytes / request.channels
        require(choice.sourceFrameBytes > 0 && choice.sourceFrameBytes % request.channels == 0)
        val inputRate = if (request.encoding == StreamEncoding.DSD_NATIVE) checkNotNull(request.dsdBitRate) / 8 else request.sampleRate
        val inputBits = when (request.encoding) { StreamEncoding.DSD_NATIVE, StreamEncoding.PCM_U8 -> 8; StreamEncoding.DOP -> 24; else -> request.bitDepth }
        val sourceLayout = WriteFormat(inputRate, request.channels, inputSlot, inputBits, inputRate, request.encoding)
        val preserved = choice.fidelity in listOf("exact", "bit_exact")
        val unsynchronized = format.pacing == Pacing.Unsynchronized || (format.pacing == Pacing.Unknown && format.syncType == SyncType.ASYNCHRONOUS && !format.explicitFeedback)
        val description = when (choice.transform) {
            "direct" -> "Direct USB playback"
            "pcm", "pcm_u8" -> "Driver-selected PCM conversion (${choice.fidelity})"
            "dsd_to_pcm" -> "Native DSD converted to PCM"
            "dop_to_pcm" -> "DoP validated and converted to PCM"
            "dop_to_native" -> "DoP validated and unpacked to native DSD"
            "native_to_dop" -> "Native DSD framed as DoP for a confirmed decoder"
            "dsd_expand" -> "Native mono DSD duplicated to stereo"
            "dop_repack" -> "DoP validated and reframed for a confirmed decoder"
            else -> throw DacException(DacErrorCode.UNSUPPORTED, "unknown driver playback transform ${choice.transform}")
        }
        // DoP v1.1: a DoP wire carries DSD under marker bytes and a native DSD wire carries DSD
        // words, so converted PCM must never be framed onto either. The core refuses this too;
        // refuse it here before a stream opens, whatever the decision says.
        if (choice.transform in listOf("pcm", "pcm_u8", "dsd_to_pcm", "dop_to_pcm") &&
            format.encoding != StreamEncoding.PCM && format.encoding != StreamEncoding.PCM_FLOAT32) {
            throw DacException(DacErrorCode.UNSUPPORTED, "driver chose ${choice.transform} onto a ${format.encoding} wire; PCM can only go to a PCM wire")
        }
        val plan = when (choice.transform) {
            "pcm", "pcm_u8" -> {
                val pcmSource = if (choice.transform == "pcm_u8") StreamRequest.pcm(request.sampleRate, request.channels, 16) else request
                val options = policy.conversionOptions.copy(
                    headroomDb = choice.selectedHeadroomDb ?: policy.conversionOptions.headroomDb,
                    sourceLayout = if (choice.transform == "pcm_u8") null else policy.conversionOptions.sourceLayout,
                )
                platform.plan(pcmSource, format, options)
            }
            else -> null
        }
        val reason = buildString {
            append("The library drives ${dac.productName} directly over USB (${describe(format)}). $description.")
            if (choice.exactRefusal != null) append(" Original format: ${choice.exactRefusal}.")
            if (!preserved) append(" Source bit-perfect playback is not claimed.")
            if (unsynchronized) append(" The endpoint uses unverified nominal pacing.")
        }
        return Candidate(
            kind = OutputKind.DIRECT_USB,
            guarantee = if (preserved && !unsynchronized) Guarantee.VERIFIED_BY_LIBRARY else Guarantee.NONE,
            reason = reason, dac = dac, conversion = plan, wireFormat = format,
            processing = if (choice.transform == "direct") null else OutputConversion(description, preserved),
            commit = {
                if (bypassLimits && policy.downstreamBinding?.classify(dac) != UsbBindingClassification.DISTINCT) throw DacException(DacErrorCode.DEVICE_LOST, "independent USB attachment changed before opening")
                val stream = link.openStream(format)
                val output = try {
                    if (bypassLimits && policy.downstreamBinding?.classify(dac) != UsbBindingClassification.DISTINCT) throw DacException(DacErrorCode.DEVICE_LOST, "independent USB attachment changed during opening")
                    when (choice.transform) {
                        "direct" -> if (request.encoding == StreamEncoding.DSD_NATIVE) NativeDsdInputOutput(stream, request.channels, format.subslotBytes) else stream
                        "pcm" -> if (playerPreflight) ConvertingOutput.createForPlayer(stream, checkNotNull(plan)) else platform.converting(stream, checkNotNull(plan))
                        "pcm_u8" -> UnsignedPcmOutput(if (playerPreflight) ConvertingOutput.createForPlayer(stream, checkNotNull(plan)) else platform.converting(stream, checkNotNull(plan)), request.channels)
                        "dop_to_native" -> {
                            val target = NativeDsdInputOutput(stream, format.channels, format.subslotBytes)
                            val source = if (request.channels == 1 && format.channels == 2) DsdMonoExpansionOutput(target) else target
                            DopInputOutput(source, request.channels, inputSlot)
                        }
                        "native_to_dop" -> {
                            val target = DsdDopOutput(stream, format.channels, format.subslotBytes, true)
                            if (request.channels == 1 && format.channels == 2) DsdMonoExpansionOutput(target) else target
                        }
                        "dsd_expand" -> DsdMonoExpansionOutput(NativeDsdInputOutput(stream, format.channels, format.subslotBytes))
                        "dop_repack" -> {
                            val target = DsdDopOutput(stream, format.channels, format.subslotBytes, true)
                            val source = if (request.channels == 1 && format.channels == 2) DsdMonoExpansionOutput(target) else target
                            DopInputOutput(source, request.channels, inputSlot)
                        }
                        "dsd_to_pcm", "dop_to_pcm" -> {
                            val (bits, slot) = if (format.encoding == StreamEncoding.PCM_FLOAT32) PcmLayout.FLOAT_32.bits to PcmLayout.FLOAT_32.slotBytes
                                else dsdPcmTarget(format, "unsupported DSD-to-PCM layout")
                            val dsd = DsdPcmOutput(stream, checkNotNull(request.dsdBitRate), request.channels, format.sampleRate, format.channels, bits, slot,
                                policy.conversionOptions.copy(headroomDb = choice.selectedHeadroomDb ?: policy.conversionOptions.headroomDb, sourceLayout = null))
                            if (choice.transform == "dop_to_pcm") DopInputOutput(dsd, request.channels, inputSlot) else dsd
                        }
                        else -> throw DacException(DacErrorCode.UNSUPPORTED, "unknown driver playback transform")
                    }
                } catch (error: Throwable) { runCatching { stream.close() }.onFailure(error::addSuppressed); throw error }
                val fidelityOutput = if (preserved) output else SourceFidelityOutput(output, description)
                val guarded = if (bypassLimits) BoundDirectOutput(fidelityOutput, checkNotNull(policy.downstreamBinding), dac).also {
                    try { it.checkLive() } catch (error: Throwable) { runCatching { it.close() }.onFailure(error::addSuppressed); throw error }
                } else fidelityOutput
                Opened(guarded, sourceLayout, session = link.session, stream = link.stream, volume = link.volume, releaseSession = { link.close() })
            },
            release = { link.close() },
        )
    }

    // ---- 2. the platform's bit-perfect mixer ----

    private fun bitPerfectAttempt(pass: Pass): Attempt {
        val kind = OutputKind.ANDROID_BIT_PERFECT
        val request = pass.request
        if (request.encoding != StreamEncoding.PCM) {
            return reject(kind, RejectionReason.REQUEST_NOT_SUPPORTED, "the platform's bit-perfect mixer carries PCM only")
        }
        if (platform.apiLevel < API_BIT_PERFECT) {
            return reject(
                kind,
                RejectionReason.PLATFORM_TOO_OLD,
                "the bit-perfect mixer behavior needs Android 14 (API 34); this is API ${platform.apiLevel}",
            )
        }
        AndroidManagedOutput.carryProblem(request, platform.apiLevel)?.let {
            return reject(kind, RejectionReason.REQUEST_NOT_SUPPORTED, it)
        }
        pass.route.wireless?.let { wireless ->
            return reject(
                kind,
                RejectionReason.ROUTE_UNSUITABLE,
                "audio is routed to ${wireless.name}; the bit-perfect mixer exists for USB devices only",
            )
        }
        val usb = pass.route.usb ?: return reject(kind, RejectionReason.NOT_AVAILABLE, "audio is not routed to a USB device")
        if (!platform.supportsBitPerfect(usb, request)) {
            return reject(
                kind,
                RejectionReason.REQUEST_NOT_SUPPORTED,
                "the platform offers no bit-perfect mixer attributes for ${describe(request)} on ${usb.name}",
            )
        }
        return Attempt.Ready(
            Candidate(
                kind = kind,
                guarantee = Guarantee.REQUESTED_FROM_PLATFORM,
                reason = "Android's bit-perfect mixer is offered for ${usb.name} at ${describe(request)}. " +
                    "The platform enforces it and other apps keep the DAC; the library cannot verify it.",
                commit = {
                    val output = platform.openManaged(request, usb)
                    val state = output.bitPerfect.value
                    if (state !is BitPerfectState.RequestedViaPlatform) {
                        runCatching { output.close() }
                        throw DacException(
                            DacErrorCode.OPEN_FAILED,
                            "the platform did not keep the bit-perfect request" +
                                ((state as? BitPerfectState.Unverifiable)?.let { ": ${it.reason}" } ?: ""),
                        )
                    }
                    Opened(output, layoutOf(request))
                },
            ),
        )
    }

    // ---- 3. an exclusive AAudio stream ----

    private fun aaudioAttempt(pass: Pass, requireStreamMatch: Boolean = false): Attempt {
        val kind = OutputKind.AAUDIO_EXCLUSIVE
        val request = pass.request
        val binding = policy.downstreamBinding.takeIf { policy.downstreamLimits != null }
        val config = policy.aaudioConfig.copy(requireExclusive = binding != null || policy.requireExclusiveForAAudio)
        if (request.encoding != StreamEncoding.PCM) {
            return reject(kind, RejectionReason.REQUEST_NOT_SUPPORTED, "AAudio plays PCM only; DSD and DoP need the direct USB output")
        }
        if (request.channels !in 1..AAUDIO_MAX_CHANNELS) {
            return reject(kind, RejectionReason.REQUEST_NOT_SUPPORTED, "${request.channels} channels are not supported by AAudio (1 to $AAUDIO_MAX_CHANNELS)")
        }
        when (request.bitDepth) {
            16 -> Unit
            24, 32 -> if (platform.apiLevel < API_AAUDIO_WIDE && !(request.bitDepth == 32 && config.floatSamples)) {
                return reject(
                    kind,
                    RejectionReason.PLATFORM_TOO_OLD,
                    "AAudio carries ${request.bitDepth}-bit integer samples from Android 12 (API 31); this is API ${platform.apiLevel}",
                )
            }
            else -> return reject(kind, RejectionReason.REQUEST_NOT_SUPPORTED, "${request.bitDepth}-bit PCM is not available through AAudio (16, 24 or 32)")
        }
        pass.route.wireless?.takeIf { binding == null }?.let { wireless ->
            return reject(
                kind,
                RejectionReason.ROUTE_UNSUITABLE,
                "audio is routed to ${wireless.name}, a Bluetooth or cast output: an exclusive stream is not possible there",
            )
        }
        pass.route.usb?.takeIf { binding == null }?.let { usb ->
            if (!policy.allowDirectUsb) {
                return reject(
                    kind,
                    RejectionReason.POLICY,
                    "audio is routed to ${usb.name} and an exclusive stream would keep it from other apps (allowDirectUsb is off)",
                )
            }
        }
        val offer: AAudioOffer = try {
            if (binding == null) platform.probeAAudio(request, config) else {
                binding.ensureLive()
                platform.probeAAudio(request, config, binding.independent)
            }
        } catch (error: DacException) {
            return Attempt.Rejected(rejectionOf(kind, error, null), error)
        }
        val grant = offer.grant
        if (binding != null && (!binding.isLive() || !grant.matchesStrictRoute(platform.apiLevel, binding.independent.id))) {
            offer.closeQuietly()
            return reject(kind, RejectionReason.NOT_AS_REQUESTED, "AAudio did not grant the bound independent route")
        }
        val exclusive = grant.isExclusive
        val expectedFormat = when {
            request.bitDepth == 16 -> AAudioSampleFormat.PCM_16
            request.bitDepth == 24 -> AAudioSampleFormat.PCM_24_PACKED
            config.floatSamples -> AAudioSampleFormat.FLOAT_32
            else -> AAudioSampleFormat.PCM_32
        }
        if (requireStreamMatch && (grant.sampleRate != request.sampleRate || grant.channels != request.channels || grant.format != expectedFormat)) {
            offer.closeQuietly()
            return reject(kind, RejectionReason.NOT_AS_REQUESTED, "AAudio granted a different PCM input layout")
        }
        if (!exclusive && policy.requireExclusiveForAAudio) {
            offer.closeQuietly()
            return reject(kind, RejectionReason.EXCLUSIVE_NOT_GRANTED, "the platform granted a shared stream, not an exclusive one. ${grant.reason}")
        }
        if (exclusive && !grant.asRequested) {
            offer.closeQuietly()
            return reject(kind, RejectionReason.NOT_AS_REQUESTED, grant.reason)
        }
        return Attempt.Ready(
            Candidate(
                kind = kind,
                guarantee = if (exclusive) Guarantee.EXCLUSIVE_GRANTED_UNVERIFIABLE else Guarantee.NONE,
                reason = if (exclusive) {
                    "The platform granted an exclusive AAudio stream at ${describe(request)}: the app mixer is bypassed. " +
                        "What the audio path does beyond that cannot be verified from an app."
                } else {
                    "The platform granted a shared AAudio stream at ${describe(request)}, so the system mixer is in the path."
                },
                route = binding?.independent,
                commit = {
                    if (binding == null) Opened(offer.start(), layoutOf(request)) else {
                        val guard = RouteGuard(binding, offer)
                        var started: PcmOutput? = null
                        try {
                            guard.check()
                            started = offer.start()
                            val output = started as? AAudioExclusiveOutput
                                ?: throw DacException(DacErrorCode.UNSUPPORTED, "constrained AAudio backend unavailable")
                            guard.output = output
                            guard.check()
                            Opened(RouteGuardedOutput(output, guard, true), layoutOf(request))
                        } catch (error: Throwable) {
                            guard.close()
                            val failedOutput = started
                            if (failedOutput != null) runCatching { failedOutput.close() }.onFailure(error::addSuppressed)
                            else runCatching { offer.close() }.onFailure(error::addSuppressed)
                            throw error
                        }
                    }
                },
                release = { offer.close() },
            ),
        )
    }

    // ---- 4. the standard output ----

    private fun standardAttempt(pass: Pass): Attempt {
        val kind = OutputKind.ANDROID_STANDARD
        val request = pass.request
        AndroidManagedOutput.carryProblem(request, platform.apiLevel)?.let { problem ->
            val tooOld = request.encoding == StreamEncoding.PCM &&
                request.bitDepth in 24..32 && platform.apiLevel < API_AAUDIO_WIDE
            return reject(kind, if (tooOld) RejectionReason.PLATFORM_TOO_OLD else RejectionReason.REQUEST_NOT_SUPPORTED, problem)
        }
        val wireless = pass.route.wireless
        return Attempt.Ready(
            Candidate(
                kind = kind,
                guarantee = Guarantee.NONE,
                reason = if (wireless != null) {
                    "Audio is routed to ${wireless.name}, a Bluetooth or cast output: there is no bit-perfect path to it, " +
                        "so Android's standard output is used and the system volume applies."
                } else {
                    "No bit-perfect route was available (the rejected alternatives say why), so Android's standard output is used: " +
                        "the system mixer may resample, mix and scale the audio, and the system volume applies."
                },
                commit = { Opened(platform.openManaged(request, null), layoutOf(request)) },
            ),
        )
    }

    // ---- helpers ----

    private fun reject(
        kind: OutputKind,
        reason: RejectionReason,
        why: String,
        error: DacErrorCode = reason.defaultCode(),
    ): Attempt.Rejected = Attempt.Rejected(Rejection(kind, reason, why, error), null)

    private fun rejectionOf(kind: OutputKind, error: DacException, subject: String?): Rejection =
        Rejection(kind, reasonOf(error.code), if (subject == null) error.detail else "$subject: ${error.detail}", error.code)

    private fun failureOf(rejection: Rejection): DacException = DacException(rejection.error, rejection.why)

    private fun layoutOf(request: StreamRequest): WriteFormat =
        WriteFormat(request.sampleRate, request.channels, request.bitDepth / 8, request.bitDepth, request.sampleRate, request.encoding)

    private fun describe(request: StreamRequest): String = when (request.encoding) {
        StreamEncoding.PCM -> "${request.sampleRate} Hz, ${request.bitDepth}-bit, ${request.channels} channels"
        StreamEncoding.PCM_U8 -> "${request.sampleRate} Hz, unsigned 8-bit PCM, ${request.channels} channels"
        StreamEncoding.PCM_FLOAT32 -> "${request.sampleRate} Hz, IEEE float32 PCM, ${request.channels} channels"
        StreamEncoding.DOP -> "DoP at DSD ${request.dsdBitRate} Hz, ${request.channels} channels"
        StreamEncoding.DSD_NATIVE -> "native DSD at ${request.dsdBitRate} Hz, ${request.channels} channels"
    }

    private fun describe(format: StreamFormat): String = when (format.encoding) {
        StreamEncoding.PCM -> "${format.sampleRate} Hz, ${format.validBits}-bit, ${format.channels} channels"
        StreamEncoding.PCM_U8 -> "${format.sampleRate} Hz, unsigned 8-bit PCM, ${format.channels} channels"
        StreamEncoding.PCM_FLOAT32 -> "${format.sampleRate} Hz, IEEE float32 PCM, ${format.channels} channels"
        StreamEncoding.DOP -> "DoP, ${format.sampleRate} Hz carrier, ${format.channels} channels"
        StreamEncoding.DSD_NATIVE -> "native DSD at ${format.dsdBitRate} Hz, ${format.channels} channels"
    }

    private fun (() -> Unit).quietly() {
        runCatching { this() }
    }

    private fun DirectLink.closeQuietly() {
        runCatching { close() }
    }

    private fun AAudioOffer.closeQuietly() {
        runCatching { close() }
    }

    private companion object {
        val NEXT_POLICY_GENERATION = java.util.concurrent.atomic.AtomicLong()
        val ORDER = listOf(
            OutputKind.DIRECT_USB,
            OutputKind.ANDROID_BIT_PERFECT,
            OutputKind.AAUDIO_EXCLUSIVE,
            OutputKind.ANDROID_STANDARD,
        )

        /** Android 14: the bit-perfect mixer behavior. */
        const val API_BIT_PERFECT = 34

        /** Android 12: 24-bit packed and 32-bit integer samples in AAudio and `AudioTrack`. */
        const val API_AAUDIO_WIDE = 31

        const val AAUDIO_MAX_CHANNELS = 8

        fun reasonOf(code: DacErrorCode): RejectionReason = when (code) {
            DacErrorCode.IMPLICIT_FEEDBACK_UNSUPPORTED -> RejectionReason.IMPLICIT_FEEDBACK
            DacErrorCode.VOLUME_UNAVAILABLE -> RejectionReason.NO_HARDWARE_VOLUME
            DacErrorCode.BUSY -> RejectionReason.BUSY
            DacErrorCode.EXCLUSIVE_UNAVAILABLE -> RejectionReason.EXCLUSIVE_NOT_GRANTED
            DacErrorCode.UNSUPPORTED -> RejectionReason.REQUEST_NOT_SUPPORTED
            DacErrorCode.PERMISSION_DENIED -> RejectionReason.PERMISSION_MISSING
            DacErrorCode.DEVICE_LOST -> RejectionReason.NOT_AVAILABLE
            else -> RejectionReason.FAILED
        }

        /** The code a forced output fails with when the rejection did not come from a failure that has one. */
        fun RejectionReason.defaultCode(): DacErrorCode = when (this) {
            RejectionReason.POLICY,
            RejectionReason.PLATFORM_TOO_OLD,
            RejectionReason.ROUTE_UNSUITABLE,
            RejectionReason.REQUEST_NOT_SUPPORTED,
            RejectionReason.NOT_AS_REQUESTED,
            -> DacErrorCode.UNSUPPORTED
            RejectionReason.NOT_AVAILABLE -> DacErrorCode.DEVICE_LOST
            RejectionReason.PERMISSION_MISSING -> DacErrorCode.PERMISSION_DENIED
            RejectionReason.IMPLICIT_FEEDBACK -> DacErrorCode.IMPLICIT_FEEDBACK_UNSUPPORTED
            RejectionReason.NO_HARDWARE_VOLUME -> DacErrorCode.VOLUME_UNAVAILABLE
            RejectionReason.BUSY -> DacErrorCode.BUSY
            RejectionReason.EXCLUSIVE_NOT_GRANTED -> DacErrorCode.EXCLUSIVE_UNAVAILABLE
            RejectionReason.FAILED -> DacErrorCode.UNKNOWN
        }
    }
}

/** Immutable preflight facts for the selector's standard Android PCM fallback. */
public class ManagedPcmFallbackSnapshot internal constructor(
    private val apiLevel: Int,
    private val forced: OutputKind?,
    private val hasDownstreamLimits: Boolean,
) {
    /** Whether policy permits the managed fallback and the framework can carry this input layout. */
    public fun supports(request: StreamRequest): Boolean =
        !hasDownstreamLimits && (forced == null || forced == OutputKind.ANDROID_STANDARD) &&
            AndroidManagedOutput.carryProblem(request, apiLevel) == null
}

private class RouteGuard(private val binding: DownstreamBinding, offer: AAudioOffer) : java.io.Closeable {
    @Volatile var output: AAudioExclusiveOutput? = null
    private val subscription = binding.observe { runCatching { offer.invalidateRoute() } }
    fun check() {
        binding.ensureLive()
        output?.checkRouteFailure()
    }
    override fun close() = subscription.close()
}

private class RouteGuardedOutput(
    private val target: PcmOutput,
    val guard: RouteGuard,
    private val ownsGuard: Boolean,
) : PcmOutput by target {
    override fun write(buffer: java.nio.ByteBuffer): Int { guard.check(); return target.write(buffer) }
    override val writableBytes: Int get() = try { guard.check(); target.writableBytes } catch (_: DacException) { 0 }
    fun resetDopInputMarkerPhase(): Boolean {
        guard.check()
        val candidate = (target as? SourceFidelityOutput)?.target ?: target
        val dop = candidate as? DopInputOutput ?: return false
        dop.resetInputMarkerPhase()
        return true
    }
    override fun close() { try { target.close() } finally { if (ownsGuard) guard.close() } }
}

private class BoundDirectOutput(
    private val target: PcmOutput,
    private val binding: DownstreamBinding,
    private val dac: DacDeviceInfo,
) : PcmOutput by target {
    private val failed = AtomicBoolean(false)
    private fun invalidate() {
        if (failed.compareAndSet(false, true)) {
            Thread({ runCatching { target.close() } }, "usbdac-bound-route-close").start()
        }
    }
    private val routeSubscription = binding.observe { invalidate() }
    private val usbSubscription = binding.observeUsb {
        if (binding.classify(dac) != UsbBindingClassification.DISTINCT) invalidate()
    }
    fun checkLive() {
        if (failed.get() || binding.classify(dac) != UsbBindingClassification.DISTINCT) {
            invalidate()
            throw DacException(DacErrorCode.DEVICE_LOST, "independent USB attachment or binding was invalidated")
        }
    }
    override fun write(buffer: java.nio.ByteBuffer): Int { checkLive(); return target.write(buffer) }
    override val writableBytes: Int get() = try { checkLive(); target.writableBytes } catch (_: DacException) { 0 }
    override fun close() {
        routeSubscription.close()
        usbSubscription.close()
        target.close()
    }
    fun resetDopInputMarkerPhase(): Boolean {
        checkLive()
        val candidate = (target as? SourceFidelityOutput)?.target ?: target
        val dop = candidate as? DopInputOutput ?: return false
        dop.resetInputMarkerPhase()
        return true
    }

}
