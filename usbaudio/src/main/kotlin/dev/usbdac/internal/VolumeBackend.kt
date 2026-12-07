package dev.usbdac.internal

import dev.usbdac.VolumeControlInfo
import dev.usbdac.VolumeState
import dev.usbdac.nativeCall

/** The calls [dev.usbdac.DacVolume] makes on the DAC; a seam so the logic runs without a device. */
internal interface VolumeBackend {
    fun get(): VolumeState
    fun setDb(db: Double): VolumeState
    fun setFraction(fraction: Double): VolumeState
    fun step(direction: Int, steps: Int): VolumeState
    fun setMute(muted: Boolean): VolumeState
    fun originalDb(): Double?
    fun handBack(): Boolean
    /** The volume control the DAC has now (the route the last stream installed), or `null`. */
    fun control(): VolumeControlInfo?
    fun playerOriginalId(owner: Long, generation: Long): Long = throw UnsupportedOperationException("Player original controls unavailable")
    fun playerOriginalControls(owner: Long, snapshot: Long, generation: Long): String = throw UnsupportedOperationException("Player original controls unavailable")
    fun playerRestoreOriginal(owner: Long, snapshot: Long, generation: Long, expected: String): String = throw UnsupportedOperationException("Player original controls unavailable")
}

/** [VolumeBackend] over the JNI functions of one DAC handle. */
internal class NativeVolumeBackend(private val dac: Long) : VolumeBackend {
    override fun get() = nativeCall { parseVolumeState(Native.volumeGet(dac)) }
    override fun setDb(db: Double) = nativeCall { parseVolumeState(Native.volumeSetDb(dac, db)) }
    override fun setFraction(fraction: Double) = nativeCall { parseVolumeState(Native.volumeSetFraction(dac, fraction)) }
    override fun step(direction: Int, steps: Int) = nativeCall { parseVolumeState(Native.volumeStep(dac, direction, steps)) }
    override fun setMute(muted: Boolean) = nativeCall { parseVolumeState(Native.volumeSetMute(dac, muted)) }
    override fun originalDb(): Double? = nativeCall { Native.volumeOriginalDb(dac) }.takeUnless { it.isNaN() }
    override fun handBack(): Boolean = nativeCall { Native.volumeHandBack(dac) }
    override fun control(): VolumeControlInfo? = nativeCall {
        val range = Native.volumeRange(dac)?.let(::parseVolumeRange) ?: return@nativeCall null
        val startup = Native.volumeStartup(dac)?.let(::parseStartupReport) ?: return@nativeCall null
        VolumeControlInfo(range, parseCapabilities(Native.dacCapabilities(dac)).hasMute, startup)
    }
    override fun playerOriginalId(owner: Long, generation: Long): Long = nativeCall { Native.playerOriginalId(dac, owner, generation) }
    override fun playerOriginalControls(owner: Long, snapshot: Long, generation: Long): String = nativeCall { Native.playerOriginalControls(dac, owner, snapshot, generation) }
    override fun playerRestoreOriginal(owner: Long, snapshot: Long, generation: Long, expected: String): String =
        nativeCall { Native.playerRestoreOriginal(dac, owner, snapshot, generation, expected) }
}
