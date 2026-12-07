package dev.passage.profiles

import dev.usbdac.internal.Native
import java.nio.ByteBuffer

/**
 * The native functions Passage Profiles needs. The real implementation forwards
 * to `dev.usbdac.internal.Native`; JVM tests can install a fake because the
 * library cannot be loaded on the JVM.
 */
internal interface ProfilesBackend {
    fun catalogVersion(): String
    fun catalogCount(): Int
    fun search(query: String, limit: Int): String
    fun browse(offset: Int, limit: Int): String
    fun correction(id: String): String?
    fun profileTemplate(): String
    fun profileParse(json: String): String
    fun curve(profileJson: String, sampleRate: Int, points: Int): String
    fun processorCreate(formatJson: String, profileJson: String): Long
    fun processorProcess(handle: Long, buffer: ByteBuffer, offset: Int, count: Int): Int
    fun processorReset(handle: Long)
    fun processorStats(handle: Long): String
    fun processorCurve(handle: Long, points: Int): String
    fun processorClose(handle: Long)
    fun importEqualizerApo(text: String, name: String?): String
    fun processorCrossfade(handle: Long, next: Long, fadeFrames: Int)
}

internal object NativeProfilesBackend : ProfilesBackend {
    override fun catalogVersion(): String = Native.profilesCatalogVersion()
    override fun catalogCount(): Int = Native.profilesCatalogCount()
    override fun search(query: String, limit: Int): String = Native.profilesSearch(query, limit)
    override fun browse(offset: Int, limit: Int): String = Native.profilesBrowse(offset, limit)
    override fun correction(id: String): String? = Native.profilesCorrection(id)
    override fun profileTemplate(): String = Native.profilesProfileTemplate()
    override fun profileParse(json: String): String = Native.profilesProfileParse(json)
    override fun curve(profileJson: String, sampleRate: Int, points: Int): String =
        Native.profilesCurve(profileJson, sampleRate, points)
    override fun processorCreate(formatJson: String, profileJson: String): Long =
        Native.profilesProcessorCreate(formatJson, profileJson)
    override fun processorProcess(handle: Long, buffer: ByteBuffer, offset: Int, count: Int): Int =
        Native.profilesProcessorProcess(handle, buffer, offset, count)
    override fun processorReset(handle: Long): Unit = Native.profilesProcessorReset(handle)
    override fun processorStats(handle: Long): String = Native.profilesProcessorStats(handle)
    override fun processorCurve(handle: Long, points: Int): String =
        Native.profilesProcessorCurve(handle, points)
    override fun processorClose(handle: Long): Unit = Native.profilesProcessorClose(handle)
    override fun importEqualizerApo(text: String, name: String?): String =
        Native.profilesImportEqualizerApo(text, name)
    override fun processorCrossfade(handle: Long, next: Long, fadeFrames: Int): Unit =
        Native.profilesProcessorCrossfade(handle, next, fadeFrames)
}
