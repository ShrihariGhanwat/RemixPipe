package dev.usbdac.internal

import java.nio.ByteBuffer

/**
 * Receives native events. The library calls [onEvent] by name through JNI, on its own
 * `usbdac-events` thread, so this interface and its method must keep their names (see
 * `consumer-rules.pro`).
 */
internal interface NativeListener {
    fun onEvent(type: Int, a: Long, b: Double, message: String?)
}

/**
 * The JNI surface of `libusbdac.so`. Each method has the exported symbol
 * `Java_dev_usbdac_internal_Native_<name>`; the contract is in `docs/API.md` (section 10).
 *
 * Handles are opaque ids. A failure is an [IllegalStateException] whose message starts
 * with `usbdac:<code>:`; `nativeCall` turns it into a `DacException`.
 */
internal object Native {
    init {
        System.loadLibrary("usbdac")
    }

    @JvmStatic external fun validatorBegin(directory: String)
    @JvmStatic external fun validatorRun(dac: Long, directory: String): String
    @JvmStatic external fun validatorCancel()
    @JvmStatic external fun validatorDeviceLost()
    @JvmStatic external fun validatorFlush()
    @JvmStatic external fun validatorWriteHtml(directory: String)
    @JvmStatic external fun version(): String
    @JvmStatic external fun setLogLevel(level: Int)

    // Passage Profiles (`dev.passage.profiles`), section 15 of docs/API.md.
    @JvmStatic external fun profilesCatalogVersion(): String
    @JvmStatic external fun profilesCatalogCount(): Int
    @JvmStatic external fun profilesSearch(query: String, limit: Int): String
    @JvmStatic external fun profilesBrowse(offset: Int, limit: Int): String
    @JvmStatic external fun profilesCorrection(id: String): String?
    @JvmStatic external fun profilesProfileTemplate(): String
    @JvmStatic external fun profilesProfileParse(profileJson: String): String
    @JvmStatic external fun profilesCurve(profileJson: String, sampleRate: Int, points: Int): String
    @JvmStatic external fun profilesProcessorCreate(formatJson: String, profileJson: String): Long
    @JvmStatic external fun profilesProcessorProcess(handle: Long, buffer: ByteBuffer, offset: Int, count: Int): Int
    @JvmStatic external fun profilesProcessorReset(handle: Long)
    @JvmStatic external fun profilesProcessorStats(handle: Long): String
    @JvmStatic external fun profilesProcessorCurve(handle: Long, points: Int): String
    @JvmStatic external fun profilesProcessorClose(handle: Long)
    @JvmStatic external fun profilesImportEqualizerApo(text: String, name: String?): String
    @JvmStatic external fun profilesProcessorCrossfade(handle: Long, next: Long, fadeFrames: Int)

    @JvmStatic external fun baddDescriptorWitness(fd: Int, activeId: Int, snapshot: ByteArray): Int
    /** `USBDEVFS_GETDRIVER` for [interfaceNumber]: `driver:<name>`, `none` or `error:<reason>`. Never throws. */
    @JvmStatic external fun usbInterfaceDriver(fd: Int, interfaceNumber: Int): String
    @JvmStatic external fun dacVendorPcmPreflight(fd: Int, deviceInfoJson: String): String
    @JvmStatic external fun dacVendorPcmClaimsPreflight(fd: Int, deviceInfoJson: String): String
    @JvmStatic external fun dacFeedbackPreflight(fd: Int, deviceInfoJson: String): String
    @JvmStatic external fun dacCapturePreflight(fd: Int, deviceInfoJson: String): String
    @JvmStatic external fun dacOpenCaptureDevice(fd: Int, deviceInfoJson: String, configJson: String?): Long
    @JvmStatic external fun dacOpenDuplexDevice(fd: Int, deviceInfoJson: String, configJson: String?): Long
    @JvmStatic external fun duplexOpen(dac: Long, formatId: Long, requestJson: String, capacityFrames: Int, listener: Any): String
    @JvmStatic external fun captureOpen(dac: Long, requestJson: String, capacityFrames: Int): Long
    @JvmStatic external fun captureFormat(capture: Long): String
    @JvmStatic external fun captureStats(capture: Long): String
    @JvmStatic external fun captureRead(capture: Long, buffer: ByteBuffer, offset: Int, count: Int): Int
    @JvmStatic external fun captureClose(capture: Long)
    @JvmStatic external fun dacOpen(fd: Int, deviceInfoJson: String, configJson: String?): Long
    @JvmStatic external fun playerOriginalOwnerCreate(): Long
    @JvmStatic external fun playerOriginalOwnerRelease(ownerId: Long)
    @JvmStatic external fun playerOriginalOwnerRetired(ownerId: Long): Boolean
    @JvmStatic external fun playerOriginalId(dac: Long, ownerId: Long, attachmentGeneration: Long): Long
    @JvmStatic external fun playerOriginalControls(dac: Long, ownerId: Long, snapshotId: Long, attachmentGeneration: Long): String
    @JvmStatic external fun playerRestoreOriginal(dac: Long, ownerId: Long, snapshotId: Long, attachmentGeneration: Long, expectedJson: String): String
    @JvmStatic external fun dacOpenPlayer(fd: Int, deviceInfoJson: String, configJson: String?, attachmentGeneration: Long, ownerId: Long, claimSnapshot: Long): Long
    @JvmStatic external fun dacSetCloseHandBack(dac: Long, restoreVolume: Boolean, restoreRouting: Boolean)
    @JvmStatic external fun dacClose(dac: Long)
    @JvmStatic external fun dacAwaitRetirement(): Boolean
    @JvmStatic external fun dacRetirementToken(dac: Long): Long
    @JvmStatic external fun dacAwaitRetirementToken(token: Long): Boolean
    @JvmStatic external fun dacRetirementRoutingReport(token: Long): String
    @JvmStatic external fun dacReleaseRetirementToken(token: Long)
    @JvmStatic external fun dacAwaitConnectionRetirement(fd: Int): Boolean
    @JvmStatic external fun pioneerDjmDiscover(dac: Long): String
    @JvmStatic external fun pioneerDjmApply(dac: Long, editJson: String): String
    @JvmStatic external fun scarlettPreflight(fd: Int, deviceInfoJson: String): String
    @JvmStatic external fun scarlettCapability(dac: Long): String
    @JvmStatic external fun scarlettRead(dac: Long): String
    @JvmStatic external fun scarlettGen1Read(dac: Long): String
    @JvmStatic external fun scarlettGen1ReadSnapshot(dac: Long): String
    @JvmStatic external fun scarlettGen1Apply(dac: Long, snapshot: Long, editsJson: String): String
    @JvmStatic external fun fcpRead(dac: Long): String
    @JvmStatic external fun fcpReadSnapshot(dac: Long): String
    @JvmStatic external fun fcpApply(dac: Long, snapshot: Long, editsJson: String): String
    @JvmStatic external fun scarlettMuxRead(dac: Long): String
    @JvmStatic external fun scarlettMuxApply(dac: Long, snapshot: Long, editsJson: String): String
    @JvmStatic external fun scarlettMixApply(dac: Long, editJson: String): String
    @JvmStatic external fun routingDiscoverPowered(dac: Long): String
    @JvmStatic external fun routingReadPowered(dac: Long, snapshot: Long, keyJson: String): String
    @JvmStatic external fun routingApplyPowered(dac: Long, snapshot: Long, editsJson: String): String
    @JvmStatic external fun routingDiscover(dac: Long): String
    @JvmStatic external fun routingRead(dac: Long, snapshot: Long, keyJson: String): String
    @JvmStatic external fun routingApply(dac: Long, snapshot: Long, editsJson: String): String
    @JvmStatic external fun dacCapabilities(dac: Long): String
    @JvmStatic external fun dacFeedbackTrace(dac: Long): String
    @JvmStatic external fun playbackDsdMonoToStereo(input: ByteBuffer, output: ByteBuffer, count: Int): Int
    @JvmStatic external fun playbackU8ToI16(input: ByteBuffer, output: ByteBuffer, count: Int): Int
    @JvmStatic external fun playbackResolve(dac: Long, requestJson: String, policyJson: String): String
    @JvmStatic external fun dacNegotiate(dac: Long, requestJson: String): String
    @JvmStatic external fun dacNegotiateDsdLayout(dac: Long, requestJson: String, constraintJson: String): String
    @JvmStatic external fun dacNegotiatePcmLayout(dac: Long, requestJson: String, constraintJson: String): String
    @JvmStatic external fun dacNegotiatePcmLayoutCandidates(dac: Long, requestsJson: String, constraintJson: String): String
    @JvmStatic external fun dacNegotiateCandidates(dac: Long, requestsJson: String): String
    @JvmStatic external fun dacSetListener(dac: Long, listener: Any?)

    @JvmStatic external fun streamOpen(dac: Long, formatId: Long, listener: Any): Long
    @JvmStatic external fun streamOpenDsdLayout(dac: Long, receiptId: Long, listener: Any): Long
    @JvmStatic external fun streamOpenPcmLayout(dac: Long, receiptId: Long, listener: Any): Long
    @JvmStatic external fun streamReconfigure(dac: Long, current: Long, requestJson: String, timeoutMs: Long, listener: Any): String
    @JvmStatic external fun streamReconfigureCandidates(dac: Long, current: Long, requestsJson: String, timeoutMs: Long, listener: Any): String
    @JvmStatic external fun streamClose(stream: Long)
    @JvmStatic external fun streamWrite(stream: Long, buffer: ByteBuffer, offset: Int, count: Int): Int
    @JvmStatic external fun streamWritableBytes(stream: Long): Int
    @JvmStatic external fun streamPlay(stream: Long)
    @JvmStatic external fun streamPause(stream: Long)
    @JvmStatic external fun streamFlush(stream: Long)
    @JvmStatic external fun streamDrain(stream: Long)
    @JvmStatic external fun streamIsDrained(stream: Long): Boolean
    @JvmStatic external fun streamState(stream: Long): Int
    @JvmStatic external fun streamPlayedFrames(stream: Long): Long
    @JvmStatic external fun streamLatencyFrames(stream: Long): Long
    @JvmStatic external fun streamStats(stream: Long): String
    @JvmStatic external fun streamIsBitPerfect(stream: Long): Boolean
    @JvmStatic external fun streamSetSoftwareGain(stream: Long, gain: Float)
    @JvmStatic external fun streamSetHostProcessing(stream: Long, active: Boolean)

    @JvmStatic external fun volumeRange(dac: Long): String?
    @JvmStatic external fun volumeGet(dac: Long): String
    @JvmStatic external fun volumeSetDb(dac: Long, db: Double): String
    @JvmStatic external fun volumeSetFraction(dac: Long, fraction: Double): String
    @JvmStatic external fun volumeStep(dac: Long, direction: Int, steps: Int): String
    @JvmStatic external fun volumeSetMute(dac: Long, muted: Boolean): String
    @JvmStatic external fun volumeOriginalDb(dac: Long): Double
    @JvmStatic external fun volumeHandBack(dac: Long): Boolean
    @JvmStatic external fun volumeStartup(dac: Long): String?
}
