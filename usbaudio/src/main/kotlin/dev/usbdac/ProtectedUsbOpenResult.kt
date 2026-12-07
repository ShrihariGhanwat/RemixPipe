package dev.usbdac

import kotlinx.coroutines.flow.StateFlow
import androidx.annotation.RestrictTo

/** One player-owned direct USB open attempt and its actual cleanup disposition. */
@RestrictTo(RestrictTo.Scope.LIBRARY_GROUP)
public sealed interface ProtectedUsbOpenResult {
    public data class Opened(val output: SelectedOutput, val wireToSource: List<Int>) : ProtectedUsbOpenResult
    public data class CleanRefusal(val cause: Throwable) : ProtectedUsbOpenResult
    public data class Retiring(val cause: Throwable, val handBack: StateFlow<UsbHostHandBack>) : ProtectedUsbOpenResult
    public data class Unresolved(val cause: Throwable) : ProtectedUsbOpenResult
}

/** The indicated direct-open attempt failed before it acquired any host ownership. */
internal class UsbHostOpenNoResources(val attachment: DacDeviceInfo) : Exception("USB open acquired no host resources")
