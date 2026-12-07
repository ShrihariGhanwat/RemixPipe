/*
 * SPDX-FileCopyrightText: 2026 NewPipe contributors <https://newpipe.net>
 * SPDX-License-Identifier: GPL-3.0-or-later
 */

package org.schabi.newpipe.player.usb

import android.app.Activity
import android.content.Context
import android.content.Intent
import android.os.Bundle
import android.util.Log
import dev.usbdac.UsbDac

/**
 * Invisible activity that gets the USB permission for the DAC.
 *
 * The permission dialog is requested from here and not from the player service, because some
 * ROMs (MIUI/HyperOS) do not show it for requests made from the background. It is also the
 * target of `USB_DEVICE_ATTACHED`: accepting the system's "open NewPipe for this device" dialog
 * grants the permission without a second prompt.
 */
class UsbDacPermissionActivity : Activity() {

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        if (savedInstanceState == null) {
            requestPermissionIfNeeded()
        } else {
            finish()
        }
    }

    private fun requestPermissionIfNeeded() {
        val manager = UsbDacManager.get(this)
        val dac = UsbDac.attachedDacs(this).firstOrNull()
        if (dac == null) {
            Log.w(TAG, "No USB DAC attached (action=${intent?.action})")
            finish()
            return
        }
        if (UsbDac.hasPermission(this, dac)) {
            manager.onPermissionResult(true)
            finish()
            return
        }
        UsbDac.requestPermission(this, dac) { granted ->
            Log.d(TAG, "USB permission for ${dac.deviceName}: $granted")
            manager.onPermissionResult(granted)
            finish()
        }
    }

    companion object {
        private const val TAG = "UsbDacPermission"
        private const val ACTION_REQUEST = "org.schabi.newpipe.usbdac.REQUEST_PERMISSION"

        fun start(context: Context) {
            val intent = Intent(context, UsbDacPermissionActivity::class.java)
                .setAction(ACTION_REQUEST)
                .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_NO_ANIMATION)
            try {
                context.startActivity(intent)
            } catch (e: RuntimeException) {
                Log.e(TAG, "Could not start the USB permission activity", e)
            }
        }
    }
}
