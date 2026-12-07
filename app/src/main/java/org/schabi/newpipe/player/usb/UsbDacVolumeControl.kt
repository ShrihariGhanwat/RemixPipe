/*
 * SPDX-FileCopyrightText: 2026 NewPipe contributors <https://newpipe.net>
 * SPDX-License-Identifier: GPL-3.0-or-later
 */

package org.schabi.newpipe.player.usb

import android.app.Activity
import android.graphics.Typeface
import android.os.Handler
import android.os.Looper
import android.view.KeyEvent
import android.widget.LinearLayout
import android.widget.SeekBar
import android.widget.TextView
import android.widget.Toast
import androidx.appcompat.app.AlertDialog
import java.lang.ref.WeakReference
import org.schabi.newpipe.R

/**
 * In-app volume control for the USB DAC. The phone's volume keys only change Android's (dead)
 * system volume, so inside NewPipe they are routed here instead, and a slider dialog is shown.
 */
object UsbDacVolumeControl {
    private const val KEY_STEP_PERCENT = 5
    private const val AUTO_DISMISS_MS = 6_000L
    private const val DIAGNOSTICS_REFRESH_MS = 500L
    private const val DIAGNOSTICS_TEXT_SP = 11f

    private var dialogRef: WeakReference<AlertDialog>? = null
    private var sliderRef: WeakReference<SeekBar>? = null
    private val handler = Handler(Looper.getMainLooper())
    private val dismissRunnable = Runnable { dialogRef?.get()?.dismiss() }

    /**
     * Handles a volume key while a USB DAC is in use. Returns false (the system should handle the
     * key) when no DAC is ready or the key is not a volume key.
     */
    @JvmStatic
    fun handleVolumeKey(activity: Activity, keyCode: Int): Boolean {
        val direction = when (keyCode) {
            KeyEvent.KEYCODE_VOLUME_UP -> 1
            KeyEvent.KEYCODE_VOLUME_DOWN -> -1
            else -> return false
        }
        val manager = UsbDacManager.get(activity)
        val current = manager.volumePercent()
        if (current < 0) {
            return false
        }
        manager.setVolumePercent(current + direction * KEY_STEP_PERCENT)
        showDialog(activity, autoDismiss = true)
        return true
    }

    /** Shows the USB DAC volume slider, or explains why there is none. */
    @JvmStatic
    @JvmOverloads
    fun showDialog(activity: Activity, autoDismiss: Boolean = false) {
        val manager = UsbDacManager.get(activity)
        val percent = manager.volumePercent()
        if (percent < 0) {
            Toast.makeText(activity, manager.unavailableMessage(), Toast.LENGTH_SHORT).show()
            return
        }

        val existing = dialogRef?.get()
        val existingSlider = sliderRef?.get()
        if (existing != null && existing.isShowing && existingSlider != null) {
            existingSlider.progress = percent
            scheduleDismiss(autoDismiss)
            return
        }

        val padding = (24 * activity.resources.displayMetrics.density).toInt()
        val label = TextView(activity)
        val slider = SeekBar(activity).apply {
            max = 100
            progress = percent
        }
        val labelRes = if (manager.hasHardwareVolume) {
            R.string.usb_dac_volume_hardware
        } else {
            R.string.usb_dac_volume_software
        }
        val updateLabel = { value: Int -> label.text = activity.getString(labelRes, value) }
        updateLabel(percent)
        val diagnostics = TextView(activity).apply {
            typeface = Typeface.MONOSPACE
            textSize = DIAGNOSTICS_TEXT_SP
            setPadding(0, padding / 2, 0, 0)
            // Tapping the report keeps the dialog open so it can be read
            setOnClickListener { handler.removeCallbacks(dismissRunnable) }
        }
        val refreshDiagnostics = object : Runnable {
            override fun run() {
                diagnostics.text = manager.diagnostics()
                handler.postDelayed(this, DIAGNOSTICS_REFRESH_MS)
            }
        }
        slider.setOnSeekBarChangeListener(object : SeekBar.OnSeekBarChangeListener {
            override fun onProgressChanged(seekBar: SeekBar, progress: Int, fromUser: Boolean) {
                if (fromUser) {
                    manager.setVolumePercent(progress)
                }
                updateLabel(progress)
            }

            override fun onStartTrackingTouch(seekBar: SeekBar) = handler.removeCallbacks(dismissRunnable)

            override fun onStopTrackingTouch(seekBar: SeekBar) = Unit
        })
        val content = LinearLayout(activity).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(padding, padding / 2, padding, 0)
            addView(label)
            addView(slider)
            addView(diagnostics)
        }

        val dialog = AlertDialog.Builder(activity)
            .setTitle(R.string.usb_dac_volume)
            .setView(content)
            .setPositiveButton(R.string.ok, null)
            .create()
        // While the dialog is in front it receives the volume keys, so it has to handle them too
        dialog.setOnKeyListener { _, keyCode, event ->
            if (keyCode != KeyEvent.KEYCODE_VOLUME_UP && keyCode != KeyEvent.KEYCODE_VOLUME_DOWN) {
                return@setOnKeyListener false
            }
            if (event.action == KeyEvent.ACTION_DOWN) {
                val direction = if (keyCode == KeyEvent.KEYCODE_VOLUME_UP) 1 else -1
                val next = (slider.progress + direction * KEY_STEP_PERCENT).coerceIn(0, 100)
                manager.setVolumePercent(next)
                slider.progress = next
                scheduleDismiss(autoDismiss)
            }
            true
        }
        dialog.setOnDismissListener {
            handler.removeCallbacks(dismissRunnable)
            handler.removeCallbacks(refreshDiagnostics)
            dialogRef = null
            sliderRef = null
        }
        dialogRef = WeakReference(dialog)
        sliderRef = WeakReference(slider)
        dialog.show()
        refreshDiagnostics.run()
        scheduleDismiss(autoDismiss)
    }

    private fun scheduleDismiss(autoDismiss: Boolean) {
        handler.removeCallbacks(dismissRunnable)
        if (autoDismiss) {
            handler.postDelayed(dismissRunnable, AUTO_DISMISS_MS)
        }
    }
}
