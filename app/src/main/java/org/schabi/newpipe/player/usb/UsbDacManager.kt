/*
 * SPDX-FileCopyrightText: 2026 NewPipe contributors <https://newpipe.net>
 * SPDX-License-Identifier: GPL-3.0-or-later
 */

package org.schabi.newpipe.player.usb

import android.content.Context
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.util.Log
import androidx.annotation.StringRes
import dev.usbdac.DacConfig
import dev.usbdac.DacDeviceInfo
import dev.usbdac.DacErrorCode
import dev.usbdac.DacException
import dev.usbdac.DacSession
import dev.usbdac.DacState
import dev.usbdac.UsbDac
import java.util.concurrent.CopyOnWriteArraySet
import java.util.concurrent.Executor
import kotlin.math.roundToInt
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

    @Volatile
    var session: DacSession? = null
        private set

    val isReady: Boolean get() = session != null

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

    /** The DAC's hardware volume in percent, or -1 when there is none (or no DAC). */
    fun hardwareVolumePercent(): Int {
        val volume = session?.volume ?: return -1
        return (volume.state.value.fraction * 100).roundToInt().coerceIn(0, 100)
    }

    /** Sets the DAC's hardware volume; false when there is none. */
    fun setHardwareVolumePercent(percent: Int): Boolean {
        val volume = session?.volume ?: return false
        return try {
            volume.setFraction(percent.coerceIn(0, 100) / 100.0)
            true
        } catch (e: DacException) {
            Log.w(TAG, "Setting the DAC volume failed", e)
            false
        }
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

    private suspend fun open(dac: DacDeviceInfo) {
        var fixedVolume = false
        val result: Any = withContext(Dispatchers.IO) {
            try {
                try {
                    UsbDac.open(appContext, dac, DacConfig())
                } catch (e: DacException) {
                    if (e.code != DacErrorCode.VOLUME_UNAVAILABLE) {
                        throw e
                    }
                    // The DAC has no hardware volume: play at its fixed output level
                    fixedVolume = true
                    UsbDac.open(appContext, dac, DacConfig(requireHardwareVolume = false))
                }
            } catch (e: DacException) {
                Log.e(TAG, "Could not open USB DAC", e)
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
            session = result
            watch(result)
            publish(State.Ready(result, fixedVolume))
        } else {
            val error = result as Throwable
            publish(State.Failed(dac, error.message ?: error.javaClass.simpleName))
        }
    }

    private fun watch(newSession: DacSession) {
        sessionWatchJob?.cancel()
        sessionWatchJob = scope?.launch {
            newSession.state.collect { dacState ->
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
        mutableState.value = newState
        listeners.forEach { it.onDacStateChanged(newState) }
    }

    companion object {
        private const val TAG = "UsbDacManager"
        private const val PERMISSION_DIALOG_TIMEOUT_MS = 10_000L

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
