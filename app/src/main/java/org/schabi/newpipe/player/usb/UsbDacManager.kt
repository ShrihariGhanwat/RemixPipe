/*
 * SPDX-FileCopyrightText: 2026 NewPipe contributors <https://newpipe.net>
 * SPDX-License-Identifier: GPL-3.0-or-later
 */

package org.schabi.newpipe.player.usb

import android.content.Context
import android.media.AudioManager
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.support.v4.media.session.MediaSessionCompat
import android.util.Log
import androidx.annotation.StringRes
import androidx.media.VolumeProviderCompat
import dev.usbdac.ClockReadbackPolicy
import dev.usbdac.DacConfig
import dev.usbdac.DacDeviceInfo
import dev.usbdac.DacErrorCode
import dev.usbdac.DacException
import dev.usbdac.DacSession
import dev.usbdac.DacState
import dev.usbdac.DacStream
import dev.usbdac.QuirkPolicy
import dev.usbdac.StartupVolume
import dev.usbdac.UsbDac
import java.util.Locale
import java.util.concurrent.CopyOnWriteArraySet
import java.util.concurrent.Executor
import java.util.function.Consumer
import kotlin.math.pow
import kotlin.math.roundToInt
import kotlin.math.sign
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.asCoroutineDispatcher
import kotlinx.coroutines.cancel
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import org.schabi.newpipe.R

/**
 * Owns the single [DacSession] of the process: finds the attached USB DAC, asks for the USB
 * permission, opens the session and keeps it in sync with plug/unplug events.
 *
 * Android's own audio stack is not used as a fallback, so whenever the state is not [State.Ready]
 * the player has to stay paused.
 *
 * Use [acquire]/[release] (main thread) around the lifetime of every user. Listeners are called
 * on the main thread; [session] may be read from any thread.
 */
class UsbDacManager private constructor(context: Context) {

    sealed interface State {
        data object NoDevice : State
        data class PermissionRequired(val dac: DacDeviceInfo) : State
        data class Opening(val dac: DacDeviceInfo) : State
        data class Ready(val session: DacSession, val fixedVolume: Boolean) : State
        data class Failed(val dac: DacDeviceInfo, val message: String) : State
    }

    fun interface Listener {
        fun onDacStateChanged(state: State)
    }

    private val appContext = context.applicationContext
    private val prefs = appContext.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
    private val mainDispatcher = Executor { Handler(Looper.getMainLooper()).post(it) }
        .asCoroutineDispatcher()
    private val listeners = CopyOnWriteArraySet<Listener>()

    private val mutableState = MutableStateFlow<State>(State.NoDevice)
    val state: StateFlow<State> get() = mutableState

    // Only touched on the main thread
    private var scope: CoroutineScope? = null
    private var refCount = 0
    private var openJob: Job? = null
    private var sessionWatchJob: Job? = null
    private var permissionRequestedAt = 0L
    private var mediaSession: MediaSessionCompat? = null
    private var volumeProviderJob: Job? = null

    @Volatile
    var session: DacSession? = null
        private set

    val isReady: Boolean get() = session != null

    /** Called on the main thread when the audio sink cannot stream to the DAC. */
    @Volatile
    var streamErrorListener: Consumer<String>? = null

    private var lastStreamErrorAt = 0L

    /** Lets the audio sink (any thread) tell the user why there is no sound. Rate limited. */
    fun reportStreamError(message: String) {
        val now = SystemClock.elapsedRealtime()
        if (now - lastStreamErrorAt < STREAM_ERROR_INTERVAL_MS) {
            return
        }
        lastStreamErrorAt = now
        Handler(Looper.getMainLooper()).post { streamErrorListener?.accept(message) }
    }

    fun addListener(listener: Listener) {
        listeners.add(listener)
    }

    fun removeListener(listener: Listener) {
        listeners.remove(listener)
    }

    fun acquire() {
        if (refCount++ > 0) {
            return
        }
        val newScope = CoroutineScope(SupervisorJob() + mainDispatcher)
        scope = newScope
        newScope.launch {
            try {
                UsbDac.hotplug(appContext).collect { refresh() }
            } catch (e: Exception) {
                Log.e(TAG, "USB hotplug monitoring failed", e)
            }
        }
        refresh()
    }

    fun release() {
        if (refCount == 0 || --refCount > 0) {
            return
        }
        scope?.cancel()
        scope = null
        openJob = null
        closeSession()
        publish(State.NoDevice)
    }

    /** Asks for the USB permission if it is missing, or retries after a failure. */
    fun requestPermission() {
        val current = mutableState.value
        if (current is State.PermissionRequired) {
            val now = SystemClock.elapsedRealtime()
            // Don't stack dialogs while one is already shown
            if (now - permissionRequestedAt < PERMISSION_DIALOG_TIMEOUT_MS) {
                return
            }
            permissionRequestedAt = now
            UsbDacPermissionActivity.start(appContext)
        } else if (current !is State.Opening && current !is State.Ready) {
            refresh()
        }
    }

    /** Called by [UsbDacPermissionActivity] once the user has answered. */
    fun onPermissionResult(granted: Boolean) {
        permissionRequestedAt = 0L
        if (granted) {
            refresh()
        }
    }

    /** Whether the DAC's own (hardware) volume is in use, rather than software gain. */
    val hasHardwareVolume: Boolean get() = session?.volume != null

    /**
     * Gain the audio sink applies on top of the player's volume. 1 unless the DAC has no
     * hardware volume, in which case the app's volume control is applied in software.
     */
    @Volatile
    var softwareGain: Float = 1f
        private set

    /** The DAC volume in percent (hardware, else software), or -1 when no DAC is ready. */
    fun volumePercent(): Int {
        val current = session ?: return -1
        val volume = current.volume
        val fraction = volume?.state?.value?.fraction
            ?: prefs.getFloat(PREF_SOFTWARE_VOLUME, 1f).toDouble()
        return (fraction * 100).roundToInt().coerceIn(0, 100)
    }

    /** Sets the DAC volume (hardware, else software gain); false when no DAC is ready. */
    fun setVolumePercent(percent: Int): Boolean {
        val current = session ?: return false
        val fraction = percent.coerceIn(0, 100) / 100.0
        val volume = current.volume
        if (volume == null) {
            prefs.edit().putFloat(PREF_SOFTWARE_VOLUME, fraction.toFloat()).apply()
            softwareGain = softwareGainFor(fraction)
            return true
        }
        return try {
            volume.setFraction(fraction)
            if (volume.hasMute && volume.state.value.muted == true && fraction > 0.0) {
                volume.setMute(false)
            }
            prefs.edit().putFloat(PREF_VOLUME, fraction.toFloat()).apply()
            true
        } catch (e: DacException) {
            Log.w(TAG, "Setting the DAC volume failed", e)
            false
        }
    }

    // Same shape as the hardware curve: 0 is silent, the rest spans -60 dB..0 dB linearly in dB
    private fun softwareGainFor(fraction: Double): Float = if (fraction <= 0.0) {
        0f
    } else {
        10.0.pow((fraction - 1.0) * SOFTWARE_RANGE_DB / 20.0).toFloat()
    }

    /** Why no audio can play right now, as a string resource; 0 when the DAC is ready. */
    @StringRes
    fun unavailableMessageRes(): Int = when (mutableState.value) {
        is State.Ready -> 0
        is State.NoDevice -> R.string.usb_dac_required
        is State.PermissionRequired -> R.string.usb_dac_permission_needed
        is State.Opening -> R.string.usb_dac_opening
        is State.Failed -> R.string.usb_dac_error
    }

    /** A user-facing text for the current state, with the error detail when opening failed. */
    fun unavailableMessage(): String = when (val current = mutableState.value) {
        is State.Failed -> appContext.getString(R.string.usb_dac_error_detail, current.message)
        else -> appContext.getString(unavailableMessageRes().takeIf { it != 0 } ?: R.string.usb_dac_connected)
    }

    /** Looks at the attached devices again. */
    fun refresh() {
        val activeScope = scope ?: return
        val dacs = UsbDac.attachedDacs(appContext)

        session?.let { current ->
            val stillThere = dacs.any { it.deviceName == current.info.deviceName }
            val dacState = current.state.value
            if (stillThere && dacState != DacState.LOST && dacState != DacState.CLOSED) {
                return
            }
            closeSession()
        }

        val dac = dacs.firstOrNull()
        if (dac == null) {
            publish(State.NoDevice)
            return
        }
        if (!UsbDac.hasPermission(appContext, dac)) {
            publish(State.PermissionRequired(dac))
            return
        }
        if (openJob?.isActive == true) {
            return
        }
        publish(State.Opening(dac))
        openJob = activeScope.launch { open(dac) }
    }

    // Favour "plays at all" over strict bit-perfect verification: the KT02H20 (and many dongles)
    // have a flaky clock readback, and there is no other audio output to fall back to.
    private fun config(hardwareVolume: Boolean) = DacConfig(
        requireVerifiedRate = false,
        clockReadbackPolicy = ClockReadbackPolicy.ALLOW_UNUSABLE_AFTER_SUCCESSFUL_SET,
        allowUnsynchronizedAsync = true,
        quirkPolicy = QuirkPolicy.SOURCE_BACKED,
        // The library default of -40 dB is nearly inaudible; the saved level is applied after open
        startupVolume = StartupVolume.Keep,
        requireHardwareVolume = hardwareVolume
    )

    private suspend fun open(dac: DacDeviceInfo) {
        var fixedVolume = false
        Log.i(TAG, "Opening USB DAC ${dac.productName} (${dac.deviceName})")
        val result: Any = withContext(Dispatchers.IO) {
            try {
                val opened = try {
                    UsbDac.open(appContext, dac, config(hardwareVolume = true))
                } catch (e: DacException) {
                    if (e.code != DacErrorCode.VOLUME_UNAVAILABLE) {
                        throw e
                    }
                    // The DAC has no hardware volume: play at its fixed output level
                    Log.w(TAG, "USB DAC has no usable hardware volume", e)
                    fixedVolume = true
                    UsbDac.open(appContext, dac, config(hardwareVolume = false))
                }
                applySavedVolume(opened)
                opened
            } catch (e: DacException) {
                Log.e(TAG, "Could not open USB DAC: ${e.code}", e)
                e
            } catch (e: RuntimeException) {
                Log.e(TAG, "Could not open USB DAC", e)
                e
            }
        }

        if (result is DacSession) {
            if (scope == null) {
                // released while opening
                withContext(Dispatchers.IO) { closeQuietly(result) }
                return
            }
            val caps = result.capabilities
            val details = "rates=${caps.pcmSampleRates} depths=${caps.pcmBitDepths} volume=${result.volume != null}"
            Log.i(TAG, "USB DAC ready: $details")
            session = result
            softwareGain = if (result.volume == null) {
                softwareGainFor(prefs.getFloat(PREF_SOFTWARE_VOLUME, 1f).toDouble())
            } else {
                1f
            }
            watch(result)
            publish(State.Ready(result, fixedVolume))
        } else {
            val error = result as Throwable
            val message = if (error is DacException) {
                "${error.code}: ${error.message}"
            } else {
                error.message ?: error.javaClass.simpleName
            }
            publish(State.Failed(dac, message))
        }
    }

    private fun applySavedVolume(opened: DacSession) {
        val volume = opened.volume ?: return
        try {
            volume.setFraction(prefs.getFloat(PREF_VOLUME, DEFAULT_VOLUME_FRACTION).toDouble())
            // The DAC keeps the mute it had; Android may have left it muted when it let go
            if (volume.hasMute) {
                volume.setMute(false)
            }
            Log.i(TAG, "DAC volume after open: ${volume.refresh()}")
        } catch (e: DacException) {
            Log.w(TAG, "Setting the initial DAC volume failed", e)
        }
    }

    /** The stream the audio sink is currently writing to; set by [UsbDacAudioSink]. */
    @Volatile
    var activeStream: DacStream? = null

    /** What the audio sink last did, shown in the diagnostics. */
    @Volatile
    var sinkStatus: String = "not used yet"

    /** A multi-line status report for the volume dialog, to tell why there is no sound. */
    fun diagnostics(): String {
        val current = session ?: return "DAC: ${mutableState.value}"
        val out = StringBuilder()
        out.append("DAC: ").append(current.info.productName)
            .append(" (").append(current.state.value).append(")\n")
        val volume = current.volume
        if (volume == null) {
            out.append("Volume: software ").append(volumePercent()).append("%\n")
        } else {
            val level = volume.state.value
            out.append("Volume: ").append(String.format(Locale.US, "%.1f", level.db))
                .append(" dB, muted=").append(level.muted).append('\n')
        }
        out.append("Rates: ").append(current.capabilities.pcmSampleRates.joinToString())
            .append(", bits: ").append(current.capabilities.pcmBitDepths.joinToString()).append('\n')
        out.append("Sink: ").append(sinkStatus).append('\n')
        val stream = activeStream
        if (stream == null) {
            out.append("Stream: none (no audio received from the player yet)")
            return out.toString()
        }
        try {
            val format = stream.format
            val stats = stream.stats()
            out.append("Format: ").append(format.sampleRate).append(" Hz, ")
                .append(format.validBits).append("/").append(format.subslotBytes * 8)
                .append(" bit, ").append(format.channels).append(" ch\n")
            out.append("Stream: ").append(stats.state)
                .append(", buffer ").append(stats.bufferMs).append(" ms\n")
            out.append("Written: ").append(stats.framesWritten)
                .append(", played: ").append(stats.playedFrames).append('\n')
            out.append("Underruns: ").append(stats.underruns)
                .append(", lost: ").append(stats.lostFrames)
                .append(", zero pkts: ").append(stats.zeroPackets).append('\n')
            out.append("Rate: ").append(String.format(Locale.US, "%.1f", stats.effectiveRateHz))
                .append(" Hz, feedback: ").append(stats.feedbackActive)
                .append(" (").append(stats.feedbackReports).append(")\n")
            out.append("Gain: ").append(stats.softwareGain)
        } catch (e: Exception) {
            out.append("Stream error: ").append(e.message)
        }
        return out.toString()
    }

    /** Makes the phone's volume keys and the system volume panel drive the DAC's volume. */
    fun attachMediaSession(mediaSession: MediaSessionCompat) {
        this.mediaSession = mediaSession
        updateVolumeProvider()
    }

    fun detachMediaSession(mediaSession: MediaSessionCompat) {
        if (this.mediaSession !== mediaSession) {
            return
        }
        volumeProviderJob?.cancel()
        volumeProviderJob = null
        mediaSession.setPlaybackToLocal(AudioManager.STREAM_MUSIC)
        this.mediaSession = null
    }

    private fun updateVolumeProvider() {
        val target = mediaSession ?: return
        volumeProviderJob?.cancel()
        volumeProviderJob = null
        val volume = session?.volume
        if (volume == null) {
            target.setPlaybackToLocal(AudioManager.STREAM_MUSIC)
            return
        }
        val provider = object : VolumeProviderCompat(
            VOLUME_CONTROL_ABSOLUTE,
            VOLUME_PROVIDER_MAX,
            (volume.state.value.fraction * VOLUME_PROVIDER_MAX).roundToInt()
        ) {
            override fun onSetVolumeTo(volumeIndex: Int) {
                setVolumePercent(volumeIndex * 100 / VOLUME_PROVIDER_MAX)
            }

            override fun onAdjustVolume(direction: Int) {
                if (direction == 0) {
                    return
                }
                val current = (volume.state.value.fraction * VOLUME_PROVIDER_MAX).roundToInt()
                val step = VOLUME_PROVIDER_MAX / VOLUME_KEY_STEPS
                setVolumePercent(
                    (current + direction.sign * step) * 100 / VOLUME_PROVIDER_MAX
                )
            }
        }
        target.setPlaybackToRemote(provider)
        volumeProviderJob = scope?.launch {
            volume.state.collect {
                provider.currentVolume = (it.fraction * VOLUME_PROVIDER_MAX).roundToInt()
            }
        }
    }

    private fun watch(newSession: DacSession) {
        sessionWatchJob?.cancel()
        sessionWatchJob = scope?.launch {
            newSession.state.collect { dacState ->
                Log.d(TAG, "USB DAC session state: $dacState")
                if (dacState == DacState.LOST || dacState == DacState.CLOSED) {
                    // Do not close the session from inside its own collector
                    scope?.launch { if (session === newSession) refresh() }
                }
            }
        }
    }

    private fun closeSession() {
        val old = session ?: return
        session = null
        sessionWatchJob?.cancel()
        sessionWatchJob = null
        // close() blocks, so it must not run on the main thread
        CoroutineScope(Dispatchers.IO).launch { closeQuietly(old) }
    }

    private fun closeQuietly(toClose: DacSession) {
        try {
            toClose.close()
        } catch (e: Exception) {
            Log.w(TAG, "Closing USB DAC session failed", e)
        }
    }

    private fun publish(newState: State) {
        if (mutableState.value == newState) {
            return
        }
        Log.i(TAG, "State: $newState")
        mutableState.value = newState
        updateVolumeProvider()
        listeners.forEach { it.onDacStateChanged(newState) }
    }

    companion object {
        private const val TAG = "UsbDacManager"
        private const val PERMISSION_DIALOG_TIMEOUT_MS = 10_000L
        private const val PREFS_NAME = "usb_dac"
        private const val PREF_VOLUME = "volume_fraction"
        private const val PREF_SOFTWARE_VOLUME = "software_volume_fraction"
        private const val SOFTWARE_RANGE_DB = 60.0

        // On the library's curve (-80 dB..0 dB, linear in dB) this is about -20 dB
        private const val DEFAULT_VOLUME_FRACTION = 0.75f
        private const val VOLUME_PROVIDER_MAX = 100
        private const val VOLUME_KEY_STEPS = 20
        private const val STREAM_ERROR_INTERVAL_MS = 5_000L

        @Volatile
        private var instance: UsbDacManager? = null

        @JvmStatic
        fun get(context: Context): UsbDacManager {
            return instance ?: synchronized(this) {
                instance ?: UsbDacManager(context).also { instance = it }
            }
        }
    }
}
