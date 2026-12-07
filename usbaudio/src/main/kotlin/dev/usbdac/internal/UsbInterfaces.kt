package dev.usbdac.internal

import android.hardware.usb.UsbConfiguration
import android.hardware.usb.UsbConstants
import android.hardware.usb.UsbDevice
import android.hardware.usb.UsbDeviceConnection
import android.hardware.usb.UsbInterface
import dev.usbdac.DacErrorCode
import dev.usbdac.DacException

private const val SUBCLASS_AUDIO_CONTROL = 0x01
private const val SUBCLASS_AUDIO_STREAMING = 0x02
private const val SUBCLASS_MIDI_STREAMING = 0x03

/** The facts about one USB interface (one alternate setting of it) that the claim plan needs. */
internal data class InterfaceInfo(
    val id: Int,
    val alternateSetting: Int,
    val interfaceClass: Int,
    val interfaceSubclass: Int,
    /** Has an isochronous OUT endpoint: it can carry playback. */
    val hasIsochronousOut: Boolean,
    /** Has a data IN endpoint; feedback-only endpoints do not count as capture. */
    val hasIsochronousIn: Boolean = false,
) {
    val isAudioControl: Boolean
        get() = interfaceClass == UsbConstants.USB_CLASS_AUDIO && interfaceSubclass == SUBCLASS_AUDIO_CONTROL
    val isAudioStreaming: Boolean
        get() = interfaceClass == UsbConstants.USB_CLASS_AUDIO && interfaceSubclass == SUBCLASS_AUDIO_STREAMING
}

/**
 * Which interface numbers the library needs claimed: AudioControl and playback AudioStreaming.
 * For a vendor PCM plan, [controlIds] is the interface holding the kernel card but no stream (the
 * DJM-S11 mixer), claimed before the streaming interfaces. [vendorPrimaryIds] are the vendor PCM interfaces among them that snd-usb-audio's quirks table
 * binds as a card primary, so the hand-back treats them as it treats AudioControl ([planHandBack]).
 */
internal data class ClaimPlan(
    val controlIds: List<Int>,
    val streamingIds: List<Int>,
    val vendorPrimaryIds: Set<Int> = emptySet(),
) {
    /** Control first, then streaming, without repeats: the order they are claimed in. */
    val allIds: List<Int> get() = (controlIds + streamingIds).distinct()
}

/** Discovery is prospective; the native read-only proof is required before any claim. */
internal fun isVendorPcmCandidate(vendorId: Int, productId: Int): Boolean =
    vendorPcmInterfaceIds(vendorId, productId) != null

/** DDJ-RB's vendor IN endpoint carries timing data, not recorded PCM. */
internal fun isVendorPcmCaptureCandidate(vendorId: Int, productId: Int): Boolean =
    isVendorPcmCandidate(vendorId, productId) && !(vendorId == 0x2b73 && productId == 0x000e)

private fun isPioneerController(vendorId: Int, productId: Int): Boolean =
    vendorId == 0x2b73 && productId in listOf(0x0023, 0x000d, 0x001e, 0x0029, 0x000e)

private fun isProgrammedPioneerMixer(vendorId: Int, productId: Int): Boolean =
    (vendorId == 0x2b73 && productId in listOf(0x000a, 0x0034, 0x0013)) ||
        (vendorId == 0x08e4 && productId in listOf(0x017f, 0x0163, 0x0191)) // 0x0191: DDJ-SZ (CAP-V2)

/** DJM-S11 (CAP-V2): OUT on interface 1, IN on interface 2 (quirks-table.h:3616-3682). */
private fun isDjmS11(vendorId: Int, productId: Int): Boolean = vendorId == 0x2b73 && productId == 0x0037

/**
 * The DJM-S11's standard mixer, `QUIRK_DATA_STANDARD_MIXER(0)`: snd-usb-audio builds the card on
 * it and records only it in `chip->intf` (`references/linux/sound/usb/card.c:1069-1071`), and its
 * composite claims 1-5 with `USB_AUDIO_IFACE_UNUSED` (`quirks.c:58-69`), whose disconnect returns
 * at once (`card.c:1137-1138`). So the session claims it, first, to take the card and its streams
 * down (`card.c:1103-1130`); the native profile's `card_interface`.
 */
private const val DJM_S11_CARD_INTERFACE = 0

/** Output on the first interface, input on the second, one endpoint each. */
private fun isSplitVendorPair(vendorId: Int, productId: Int): Boolean = vendorId == 0x0582 || isDjmS11(vendorId, productId)

private fun vendorPcmInterfaceIds(vendorId: Int, productId: Int): List<Int>? = when {
    vendorId == 0x2b73 && productId in listOf(0x0017, 0x001b) || isPioneerController(vendorId, productId) || isProgrammedPioneerMixer(vendorId, productId) -> listOf(0)
    vendorId == 0x0582 && productId in listOf(0x0120, 0x012f) -> listOf(0, 1)
    isDjmS11(vendorId, productId) -> listOf(DJM_S11_CARD_INTERFACE, 1, 2)
    else -> null
}

/** The claimed interface that holds the snd-usb-audio card but no stream, if the model has one. */
private fun vendorPcmCardInterface(vendorId: Int, productId: Int): Int? =
    DJM_S11_CARD_INTERFACE.takeIf { isDjmS11(vendorId, productId) }

/**
 * Corroborate the exact native-proven interface set without claiming neighboring MIDI/control
 * interfaces. The DJM-S11 card interface 0 is part of that set: only its presence is checked,
 * since the pinned source does not give its class.
 */
internal fun planVendorPcmClaims(
    interfaces: List<InterfaceInfo>,
    vendorId: Int,
    productId: Int,
    interfaceIds: List<Int> = vendorPcmInterfaceIds(vendorId, productId).orEmpty(),
): ClaimPlan? {
    val expected = vendorPcmInterfaceIds(vendorId, productId) ?: return null
    if (interfaceIds.distinct().size != interfaceIds.size || interfaceIds.sorted() != expected) return null
    val card = vendorPcmCardInterface(vendorId, productId)
    // The card interface carries no stream; it must only exist (the native proof requires it).
    if (card != null && interfaces.none { it.id == card }) return null
    val streams = expected.filter { it != card }
    val split = isSplitVendorPair(vendorId, productId)
    for (id in streams) {
        val requiredAlternatesOnly = split || isPioneerController(vendorId, productId) || isProgrammedPioneerMixer(vendorId, productId)
        val alternates = interfaces.filter { it.id == id && (!requiredAlternatesOnly || it.alternateSetting in 0..1) }
        if (alternates.size != 2 || alternates.any { it.interfaceClass != 0xff }) return null
        if (alternates.none { it.alternateSetting == 0 && !it.hasIsochronousIn && !it.hasIsochronousOut }) return null
        val output = !split || id == streams[0]
        val input = !split || id == streams[1]
        if (alternates.none { it.alternateSetting == 1 && it.hasIsochronousOut == output && it.hasIsochronousIn == input }) return null
    }
    // LIFE2-4: each is an interface a quirks-table row matches, which usb_audio_probe binds as a
    // card primary (the table is usb_audio_ids, card.c:1303-1304). The Pioneer rows (2b73, 08e4) are
    // USB_DEVICE_VENDOR_SPEC (quirks-table.h:20-26, the vendor-class interfaces only); the Roland
    // OCTA-CAPTURE 0582:0120 and QUAD-CAPTURE 0582:012f rows are USB_DEVICE
    // (quirks-table.h:1245, 1392), which match every interface of the device. So is the DJM-S11
    // 2b73:0037 row (quirks-table.h:3620): its composite probes the standard mixer on interface 0
    // as the card and claims 1-5 into it (quirks.c:37-72), so the session claims interface 0
    // first and the hand-back gives it back last, as AudioControl.
    return ClaimPlan(listOfNotNull(card), streams, vendorPrimaryIds = expected.toSet())
}

/**
 * Whether the interfaces of a configuration can play audio: an AudioStreaming interface with
 * an alternate setting that has an isochronous OUT endpoint.
 */
internal fun hasPlayback(interfaces: List<InterfaceInfo>): Boolean =
    interfaces.any { it.isAudioStreaming && it.hasIsochronousOut }

internal fun hasCapture(interfaces: List<InterfaceInfo>): Boolean =
    interfaces.any { it.isAudioStreaming && it.hasIsochronousIn }

/** Match native vendor precedence while retaining discovery of standard Audio configurations. */
internal fun hasConfigurationCapture(interfaces: List<InterfaceInfo>, vendorId: Int, productId: Int): Boolean =
    if (planVendorPcmClaims(interfaces, vendorId, productId) != null) {
        isVendorPcmCaptureCandidate(vendorId, productId)
    } else {
        hasCapture(interfaces)
    }

/** Validate the native descriptor ownership proof against Android's active interface inventory. */
internal fun planCaptureClaims(interfaces: List<InterfaceInfo>, controls: List<Int>, inputs: List<Int>): ClaimPlan? {
    if (controls.isEmpty() || inputs.isEmpty() || controls.distinct() != controls || inputs.distinct() != inputs) return null
    if (controls.any { id -> interfaces.none { it.id == id && it.isAudioControl } }) return null
    if (inputs.any { id -> interfaces.none { it.id == id && it.isAudioStreaming && it.hasIsochronousIn } }) return null
    return ClaimPlan(controls, inputs)
}

/** What a standalone capture does with one interface of its audio function (CAP2-1). */
internal sealed interface FunctionClaimStep {
    val id: Int

    /** `claimInterface(force = [force])`: forced only to take it from the torn-down snd-usb-audio card. */
    data class Claim(override val id: Int, val force: Boolean) : FunctionClaimStep

    /** Left alone and logged, with [reason]. */
    data class Skip(override val id: Int, val reason: String) : FunctionClaimStep
}

/**
 * The native preflight's `function_interfaces` a standalone capture session also claims (CAP2-1):
 * the other AudioStreaming and MIDI interfaces of the UAC2 or UAC3 audio function (IAD) that owns
 * its input, which Linux binds to its card the same way for both versions
 * (`references/linux/sound/usb/card.c:397-441`). The native session changes a clock shared with
 * the output side (for UAC3, through a clock selector) only when it owns the whole function, as
 * Linux programs a capture-only clock no other open endpoint holds
 * (`references/linux/sound/usb/endpoint.c:1335-1355`, `:1438-1460`). Claiming AudioControl
 * already tore down the kernel card (`references/linux/sound/usb/card.c:1112-1119`), but left
 * these interfaces bound to the torn-down instance (`card.c:1137-1138`). Only card secondaries in
 * [interfaces] are considered, never one already in [alreadyClaimed].
 *
 * Android's force claim sends `USBDEVFS_DISCONNECT` after `EBUSY` whatever driver holds the
 * interface, another app's usbfs claim included, so the force is used only where [driverOf] names
 * `snd-usb-audio`, the stale binding, as the hand-back does ([planHandBack]). One with no driver
 * is claimed without force, which cannot disconnect anyone. One held by `usbfs` (another
 * connection) or any other driver, and one whose driver cannot be read (the request failed, was
 * refused or threw), is skipped. Each is optional: one left unclaimed only keeps a shared clock
 * at its current rate, and a capture at another rate is refused because it needs the whole audio
 * function. The LIFE-2 hand-back resets and releases claimed ones with the session's other
 * interfaces, before AudioControl.
 */
internal fun planCaptureFunctionClaims(
    interfaces: List<InterfaceInfo>,
    functionIds: List<Int>,
    alreadyClaimed: List<Int>,
    driverOf: (Int) -> InterfaceDriver,
): List<FunctionClaimStep> = functionIds.distinct().filter { id ->
    id !in alreadyClaimed && interfaces.any { it.id == id && it.isCardSecondary() }
}.map { id ->
    when (val driver = runCatching { driverOf(id) }.getOrElse { InterfaceDriver.Unknown(it.toString()) }) {
        InterfaceDriver.Bound(SND_USB_AUDIO) -> FunctionClaimStep.Claim(id, force = true)
        is InterfaceDriver.Bound -> FunctionClaimStep.Skip(id, "held by ${driver.name}")
        InterfaceDriver.Unbound -> FunctionClaimStep.Claim(id, force = false)
        is InterfaceDriver.Unknown -> FunctionClaimStep.Skip(id, "driver unknown: ${driver.reason}")
    }
}

/**
 * The interfaces to claim for the active configuration, or `null` when it has no AudioControl
 * interface or no playback AudioStreaming interface.
 *
 * Playback AudioStreaming interfaces are those with at least one alternate setting that has an
 * isochronous OUT endpoint. Capture-only and MIDI interfaces are not claimed. Android still cannot
 * use them while the session is open: claiming AudioControl tears down the kernel driver's whole
 * card (see [planHandBack]). Closing gives them back.
 */
internal fun planClaims(interfaces: List<InterfaceInfo>): ClaimPlan? {
    val control = interfaces.filter { it.isAudioControl }.map { it.id }.distinct()
    val streaming = interfaces.filter { it.isAudioStreaming && it.hasIsochronousOut }.map { it.id }.distinct()
    if (control.isEmpty() || streaming.isEmpty()) return null
    return ClaimPlan(control, streaming)
}

// ---- Android glue ---------------------------------------------------------------

internal fun UsbInterface.toInfo(): InterfaceInfo =
    InterfaceInfo(
        id = id,
        alternateSetting = alternateSetting,
        interfaceClass = interfaceClass,
        interfaceSubclass = interfaceSubclass,
        hasIsochronousOut = (0 until endpointCount).any { index ->
            val endpoint = getEndpoint(index)
            endpoint.direction == UsbConstants.USB_DIR_OUT && endpoint.type == UsbConstants.USB_ENDPOINT_XFER_ISOC
        },
        hasIsochronousIn = (0 until endpointCount).any { index ->
            val endpoint = getEndpoint(index)
            endpoint.direction == UsbConstants.USB_DIR_IN && endpoint.type == UsbConstants.USB_ENDPOINT_XFER_ISOC &&
                ((endpoint.attributes shr 4) and 3) in listOf(0, 2)
        },
    )

internal fun UsbConfiguration.interfaces(): List<UsbInterface> =
    (0 until interfaceCount).map(::getInterface)

/** Every interface of every configuration. Enough to tell whether a device can play audio at all. */
internal fun UsbDevice.allInterfaces(): List<UsbInterface> =
    (0 until configurationCount).flatMap { getConfiguration(it).interfaces() }

/**
 * The interfaces of the configuration the device is in now. A device with one configuration is
 * simple; with several, interface numbers only mean something inside the selected one, so the
 * selected configuration is asked for with the standard GET_CONFIGURATION request.
 */
internal fun UsbDevice.activeConfiguration(connection: UsbDeviceConnection): UsbConfiguration {
    val configurations = (0 until configurationCount).map(::getConfiguration)
    configurations.singleOrNull()?.let { return it }
    val value = ByteArray(1)
    val read = connection.controlTransfer(UsbConstants.USB_DIR_IN, REQUEST_GET_CONFIGURATION, 0, 0, value, 1, 500)
    val active = configurations.firstOrNull { read == 1 && it.id == (value[0].toInt() and 0xff) }
        ?: throw DacException(DacErrorCode.CLAIM, "Could not read the active USB configuration of $deviceName.")
    return active
}

internal fun UsbDevice.activeInterfaces(connection: UsbDeviceConnection): List<UsbInterface> =
    activeConfiguration(connection).interfaces()

private const val REQUEST_GET_CONFIGURATION = 0x08

/**
 * Claims the interfaces the library drives, and gives them back.
 *
 * Android's USB audio driver normally owns a USB DAC. `claimInterface(interface, force = true)`
 * detaches the kernel driver from an interface and claims it for this connection, which is what
 * lets the library talk to the DAC through usbfs. That is done for the AudioControl interface
 * (clock and volume requests) and for every playback AudioStreaming interface.
 *
 * Releasing is the reverse and matters as much: a streaming interface is returned to alternate
 * setting 0 (no isochronous stream, the DAC stops), and `releaseInterface`, unlike closing the
 * connection, also asks Android to rebind its driver, so the DAC is usable by the system again.
 * AOSP's `android_hardware_UsbDeviceConnection_release_interface` issues `USBDEVFS_CONNECT` after
 * a successful release ("allow kernel to reconnect its driver"), and `claim_interface` with
 * `force` issues `USBDEVFS_DISCONNECT` and claims again when the first claim fails with `EBUSY`
 * (frameworks/base `core/jni/android_hardware_UsbDeviceConnection.cpp`; neither file is in the
 * pinned references). The session's own interfaces are released in reverse claim order with
 * AudioControl last, and every other streaming, MIDI and AudioControl interface of the card is
 * detached and released before that AudioControl, so the recreated card has its microphone and
 * MIDI again ([planHandBack]). The hand-back `setInterface` is not retried on a protocol error.
 */
internal class ClaimedInterfaces private constructor(
    private val connection: UsbDeviceConnection,
    /** Every interface (every alternate setting) of the configuration the claims were made in. */
    private val inventory: List<UsbInterface>,
    private val claimed: MutableList<UsbInterface>,
    /** The claimed vendor PCM interfaces snd-usb-audio bound as a card primary ([ClaimPlan.vendorPrimaryIds]). */
    private val vendorPrimaries: Set<Int> = emptySet(),
) {
    val ids: List<Int> get() = claimed.map { it.id }

    /** Optional claims are independent: one rejected source leaves other playback routes usable. */
    fun claimOptional(interfaces: List<UsbInterface>, sourceIds: List<Int>): List<Int> {
        return claimOptionalSources(sourceIds, ids) { id ->
            val candidates = interfaces.filter { it.id == id && it.toInfo().isAudioStreaming }
            val target = candidates.firstOrNull { it.alternateSetting == 0 } ?: candidates.firstOrNull()
            if (target != null && runCatching { connection.claimInterface(target, true) }.getOrDefault(false)) {
                claimed += target
                true
            } else false
        }
    }

    /**
     * Run the [FunctionClaimStep.Claim]s of [steps] ([planCaptureFunctionClaims]) independently,
     * alternate setting 0 first, each with its own force; returns the ids that could not be
     * claimed. Each claimed one is handed back like any other claim.
     */
    fun claimFunctionInterfaces(interfaces: List<UsbInterface>, steps: List<FunctionClaimStep>): List<Int> {
        val force = steps.filterIsInstance<FunctionClaimStep.Claim>().associate { it.id to it.force }
        return claimOptionalSources(force.keys.toList(), ids) { id ->
            val candidates = interfaces.filter { it.id == id }
            val target = candidates.firstOrNull { it.alternateSetting == 0 } ?: candidates.firstOrNull()
            if (target != null && runCatching { connection.claimInterface(target, force.getValue(id)) }.getOrDefault(false)) {
                claimed += target
                true
            } else false
        }
    }

    /** Give every claim back once; failures cannot be reported here, so they are logged. */
    fun release() {
        releaseLogged(handBackSteps(), handBackIo(), ::logWarning)
        claimed.clear()
    }

    /** Release every claim once; refuse configuration restoration if any hand-back failed. */
    fun releaseChecked() {
        val failures = runHandBack(handBackSteps(), handBackIo(), ::logWarning)
        claimed.clear()
        val first = failures.firstOrNull() ?: return
        failures.drop(1).forEach(first::addSuppressed)
        throw first
    }

    private fun handBackSteps(): List<HandBackStep> =
        planHandBack(claimed.map { it.toInfo() }, inventory.map { it.toInfo() }, vendorPrimaries) { id ->
            parseInterfaceDriver(Native.usbInterfaceDriver(connection.fileDescriptor, id))
        }

    private fun handBackIo(): HandBackIo = object : HandBackIo {
        fun owned(id: Int) = claimed.last { it.id == id }
        override fun reset(id: Int) = connection.setInterface(owned(id))
        override fun release(id: Int) = connection.releaseInterface(claimed.lastOrNull { it.id == id } ?: idle(id))
        override fun detach(id: Int) = connection.claimInterface(idle(id), true)
        fun idle(id: Int): UsbInterface {
            val candidates = inventory.filter { it.id == id }
            return candidates.firstOrNull { it.alternateSetting == 0 } ?: candidates.first()
        }
    }

    companion object {
        /** Claims [plan] on [connection], all or none. */
        fun claim(
            connection: UsbDeviceConnection,
            interfaces: List<UsbInterface>,
            plan: ClaimPlan,
            deviceLabel: String,
        ): ClaimedInterfaces {
            val claimed = ClaimedInterfaces(connection, interfaces, mutableListOf(), plan.vendorPrimaryIds)
            try {
                for (id in plan.allIds) {
                    // Any alternate setting names the interface; alternate 0 is the one to reset to on release.
                    val candidates = interfaces.filter { it.id == id }
                    val target = candidates.firstOrNull { it.alternateSetting == 0 } ?: candidates.first()
                    if (!connection.claimInterface(target, true)) {
                        throw DacException(
                            DacErrorCode.CLAIM,
                            "Could not claim USB audio interface $id on $deviceLabel. If Android keeps the DAC, " +
                                "try enabling \"Disable USB audio routing\" in Developer options and reconnect it.",
                        )
                    }
                    claimed.claimed += target
                }
            } catch (error: Throwable) {
                claimed.release()
                throw error
            }
            return claimed
        }
    }
}

/** Claim sources independently, preserving successful ownership when another source is unavailable. */
internal fun claimOptionalSources(sourceIds: List<Int>, alreadyClaimed: List<Int>, claim: (Int) -> Boolean): List<Int> =
    sourceIds.distinct().filterNot { it in alreadyClaimed }.filterNot { claim(it) }

/** One step of giving a session's interfaces back to Android, in the order the steps run. */
internal sealed interface HandBackStep {
    val id: Int

    /** `setInterface` to alternate setting 0 on an interface the session claimed. */
    data class Reset(override val id: Int) : HandBackStep

    /** `releaseInterface` on an interface the session claimed. */
    data class Release(override val id: Int) : HandBackStep

    /** `claimInterface(force = true)` on an interface the session did not claim. */
    data class Detach(override val id: Int) : HandBackStep

    /** An interface the session did not claim and must not take; only logged, with [reason]. */
    data class Skip(override val id: Int, val reason: String) : HandBackStep

    /** `releaseInterface` on an interface taken by [Detach]; skipped when that detach failed. */
    data class ReleaseDetached(override val id: Int) : HandBackStep
}

/** The connection operations a hand-back needs, by interface number. A seam for tests. */
internal interface HandBackIo {
    fun reset(id: Int): Boolean
    fun release(id: Int): Boolean
    fun detach(id: Int): Boolean
}

/** The kernel driver bound to an interface, from `USBDEVFS_GETDRIVER` on the session's usbfs fd. */
internal sealed interface InterfaceDriver {
    /** No driver is bound (`ENODATA`). */
    object Unbound : InterfaceDriver

    /** [name] is bound: `snd-usb-audio`, `usbfs` (any usbfs connection's claim), or another driver. */
    data class Bound(val name: String) : InterfaceDriver

    /** The request failed or was refused (a platform policy, for example), or could not be made. */
    data class Unknown(val reason: String) : InterfaceDriver
}

/** Parse `Native.usbInterfaceDriver`: `driver:<name>`, `none` or `error:<reason>`. */
internal fun parseInterfaceDriver(wire: String): InterfaceDriver = when {
    wire.startsWith("driver:") -> InterfaceDriver.Bound(wire.removePrefix("driver:"))
    wire == "none" -> InterfaceDriver.Unbound
    wire.startsWith("error:") -> InterfaceDriver.Unknown(wire.removePrefix("error:"))
    else -> InterfaceDriver.Unknown("unrecognised answer: $wire")
}

/** The name snd-usb-audio registers (`references/linux/sound/usb/card.c:1317`, `usb_audio_driver`). */
private const val SND_USB_AUDIO = "snd-usb-audio"

private fun InterfaceInfo.resetsOnRelease(): Boolean =
    alternateSetting == 0 && (interfaceSubclass == SUBCLASS_AUDIO_STREAMING || interfaceClass == 0xff)

/**
 * An interface snd-usb-audio binds to its card as a secondary when it probes an AudioControl
 * interface: AUDIO or VENDOR_SPEC class with the MIDI Streaming or Audio Streaming subclass,
 * `references/linux/sound/usb/card.c:287-299` and `:302-322` (`snd_usb_create_stream`).
 */
private fun InterfaceInfo.isCardSecondary(): Boolean =
    (interfaceClass == UsbConstants.USB_CLASS_AUDIO || interfaceClass == 0xff) &&
        (interfaceSubclass == SUBCLASS_AUDIO_STREAMING || interfaceSubclass == SUBCLASS_MIDI_STREAMING)

/**
 * The hand-back of a session that claimed [claimed] (in claim order) in a configuration whose
 * interfaces are [active].
 *
 * The session's own interfaces keep the documented order: everything but AudioControl is reset
 * to alternate setting 0 (streaming and vendor interfaces) and released in reverse claim order,
 * and the session's AudioControl interfaces are released last, so the kernel driver's reprobe of
 * AudioControl can bind the streaming interfaces released before it.
 *
 * Between the two, when the session claimed an AudioControl interface, every other interface of
 * the card is detached and released (LIFE-2). Force-claiming AudioControl at open ran
 * `usb_audio_disconnect`, which tears down the whole card, capture and MIDI included
 * (`references/linux/sound/usb/card.c:1112-1119`, `__usb_audio_disconnect`), but leaves the
 * secondary interfaces bound to the torn-down instance (`card.c:1137-1138`: `chip ==
 * USB_AUDIO_IFACE_UNUSED` returns). The reprobe skips an interface that is still bound
 * (`card.c:281-285`, "skipping, already claimed"), so without this step the recreated card has no
 * microphone or MIDI until the device is replugged. Each is detached before any AudioControl is
 * released, so it is free when the reprobe runs. Another AudioControl interface of the same card
 * is detached as well: while it stays bound to the old instance, the reprobe refuses with "USB
 * device is in the shutdown state" (`card.c:963-968`, `usb_audio_probe`). Interfaces of other
 * classes (HID buttons, for example) are never touched.
 *
 * A vendor PCM session ([vendorPrimaries], from [planVendorPcmClaims]) claims no AudioControl
 * interface but tears the card down all the same (LIFE2-4): its vendor interface is matched by a
 * row of the quirks table (included in `usb_audio_ids` at `card.c:1303-1304`), so
 * `usb_audio_probe` bound it as a card primary, and
 * the force claim ran `usb_audio_disconnect` on a real chip (`card.c:1132-1141`). The Pioneer rows
 * (`2b73`, `08e4`) but the DJM-S11 are `USB_DEVICE_VENDOR_SPEC` (`quirks-table.h:20-26`,
 * vendor-class interfaces only); the Roland OCTA-CAPTURE `0582:0120`, QUAD-CAPTURE `0582:012f` and
 * DJM-S11 `2b73:0037` rows are `USB_DEVICE` (`quirks-table.h:1245`, `1392`, `3620`), which match
 * every interface of the device. The DJM-S11's streaming interfaces 1 and 2 are composite
 * secondaries of the mixer card on interface 0 (`quirks.c:37-72`), so its session claims
 * interface 0 as well, first, and gives it back last; claiming 1 and 2 alone would leave that card
 * up. Its ignored AudioControl 3 and MIDI 4 stay bound to the torn-down card and are freed by
 * the detach below; HID 5 is not touched. Any other
 * interface probed into that chip (a class AudioControl or MIDI function, another vendor
 * interface) keeps it in the shutdown state, and the reprobe of the released vendor interface is
 * refused (`card.c:964-968`). So those sessions run the same detach, over AudioControl, card
 * secondaries and the other vendor-class interfaces, and their vendor interfaces are reset and
 * released last, as AudioControl is. A session that claimed neither AudioControl nor a vendor
 * PCM primary did not tear the card down and gives back only what it claimed.
 *
 * Android's force claim sends `USBDEVFS_DISCONNECT` after `EBUSY` whatever driver holds the
 * interface, another process's usbfs claim included. So an interface is detached only when
 * [driverOf] names `snd-usb-audio`, the stale binding this step exists to undo. One held by
 * `usbfs` (another connection, possibly another app's MIDI) or by any other driver, one with no
 * driver, and one whose driver cannot be read (the request failed, was refused or threw) is
 * skipped and logged. On a build that refuses the query the hand-back is therefore what it was
 * before: the microphone and MIDI come back only after a replug.
 */
internal fun planHandBack(
    claimed: List<InterfaceInfo>,
    active: List<InterfaceInfo>,
    driverOf: (Int) -> InterfaceDriver,
): List<HandBackStep> = planHandBack(claimed, active, emptySet(), driverOf)

internal fun planHandBack(
    claimed: List<InterfaceInfo>,
    active: List<InterfaceInfo>,
    vendorPrimaries: Set<Int>,
    driverOf: (Int) -> InterfaceDriver,
): List<HandBackStep> {
    fun handBack(info: InterfaceInfo) =
        listOfNotNull(HandBackStep.Reset(info.id).takeIf { info.resetsOnRelease() }, HandBackStep.Release(info.id))
    val (ownPrimary, ownOther) = claimed.asReversed().partition { it.isAudioControl || it.id in vendorPrimaries }
    val steps = ownOther.flatMapTo(mutableListOf<HandBackStep>(), ::handBack)
    if (ownPrimary.isNotEmpty()) {
        val claimedIds = claimed.map { it.id }.toSet()
        // LIFE2-4: a vendor PCM session tore down a quirks-table card, which may hold other
        // vendor-class interfaces as well (a USB_DEVICE_VENDOR_SPEC row matches on the vendor
        // class, quirks-table.h:20-26; the USB_DEVICE rows, 1245, 1392 and 3620, match all).
        val vendorSession = ownPrimary.any { it.id in vendorPrimaries }
        val others = active.filter {
            it.id !in claimedIds &&
                (it.isAudioControl || it.isCardSecondary() || (vendorSession && it.interfaceClass == 0xff))
        }
        val taken = mutableSetOf<Int>()
        for (id in others.map { it.id }.distinct()) {
            val skip = when (val driver = runCatching { driverOf(id) }.getOrElse { InterfaceDriver.Unknown(it.toString()) }) {
                InterfaceDriver.Bound(SND_USB_AUDIO) -> null
                is InterfaceDriver.Bound -> "held by ${driver.name}"
                InterfaceDriver.Unbound -> "no driver bound"
                is InterfaceDriver.Unknown -> "driver unknown: ${driver.reason}"
            }
            if (skip == null) taken += id
            steps += skip?.let { HandBackStep.Skip(id, it) } ?: HandBackStep.Detach(id)
        }
        val secondaryIds = others.filter { it.isCardSecondary() }.map { it.id }.distinct()
        val primaryIds = others.map { it.id }.distinct().filterNot { it in secondaryIds }
        secondaryIds.filter { it in taken }.mapTo(steps) { HandBackStep.ReleaseDetached(it) }
        primaryIds.filter { it in taken }.mapTo(steps) { HandBackStep.ReleaseDetached(it) }
    }
    ownPrimary.flatMapTo(steps, ::handBack)
    return steps
}

/**
 * Runs [steps] in order. Every step is attempted; the result lists one [DacException] per failed
 * step on an interface the session held. A failed [HandBackStep.Detach] is not a failure: the
 * session never owned that interface, and its [HandBackStep.ReleaseDetached] is skipped.
 */
internal fun runHandBack(steps: List<HandBackStep>, io: HandBackIo, log: (String) -> Unit = {}): List<DacException> {
    val failures = mutableListOf<DacException>()
    val detached = mutableSetOf<Int>()
    fun attempt(description: String, action: () -> Boolean): Boolean {
        val result = runCatching(action)
        if (result.getOrDefault(false)) return true
        failures += DacException(DacErrorCode.CLAIM, description, result.exceptionOrNull())
        return false
    }
    for (step in steps) {
        when (step) {
            is HandBackStep.Reset -> attempt("could not reset USB interface ${step.id}") { io.reset(step.id) }
            is HandBackStep.Release -> attempt("could not release USB interface ${step.id}") { io.release(step.id) }
            is HandBackStep.Detach -> if (runCatching { io.detach(step.id) }.getOrDefault(false)) {
                detached += step.id
            } else {
                log("could not take USB interface ${step.id} from snd-usb-audio; it may stay missing from Android until replug")
            }
            is HandBackStep.Skip -> log("left USB interface ${step.id} alone: ${step.reason}")
            is HandBackStep.ReleaseDetached -> if (step.id in detached) {
                attempt("could not give USB interface ${step.id} back to Android") { io.release(step.id) }
            }
        }
    }
    return failures
}

/** [runHandBack] where nothing can be reported: every failure is logged instead. */
internal fun releaseLogged(steps: List<HandBackStep>, io: HandBackIo, log: (String) -> Unit) {
    runHandBack(steps, io, log).forEach { log(it.detail) }
}
