package dev.passage.profiles

/** Why a Passage Profiles operation failed. */
public enum class ProfileErrorCode {
    /** The saved catalogue id is absent from this build. */
    PROFILE_NOT_FOUND,

    /** The profile contains a stage this build does not implement. */
    UNSUPPORTED_STAGE,

    /** The profile document is malformed or out of range. */
    INVALID_PROFILE,

    /** The PCM layout cannot carry a profile (DoP/DSD, odd depth, below 32 kHz). */
    UNSUPPORTED_FORMAT,

    /** More than two channels: a headphone correction is stereo/mono only. */
    UNSUPPORTED_CHANNELS,

    /** The embedded catalogue is unavailable or corrupt. */
    CATALOG_UNAVAILABLE,

    /** The call or an argument was invalid. */
    INVALID_ARGUMENT,

    /** A code this version of the library does not know. */
    UNKNOWN,
}

/**
 * A typed Passage Profiles failure. The native layer reports
 * `IllegalStateException("usbdac:<code>: <message>")`; this class preserves the
 * code so an app can offer the right action (choose another profile, disable
 * the profile for a DSD track, report a build error).
 */
public class ProfileException(
    public val code: ProfileErrorCode,
    message: String,
    cause: Throwable? = null,
) : Exception(message, cause)

internal fun profileException(error: IllegalStateException): ProfileException {
    val message = error.message ?: return ProfileException(ProfileErrorCode.UNKNOWN, "native failure", error)
    val prefix = "usbdac:"
    if (!message.startsWith(prefix)) return ProfileException(ProfileErrorCode.UNKNOWN, message, error)
    val rest = message.substring(prefix.length)
    val split = rest.indexOf(": ")
    val wire = if (split < 0) rest else rest.substring(0, split)
    val detail = if (split < 0) "" else rest.substring(split + 2)
    val code = when (wire) {
        "profile_not_found" -> ProfileErrorCode.PROFILE_NOT_FOUND
        "unsupported_stage" -> ProfileErrorCode.UNSUPPORTED_STAGE
        "invalid_profile" -> ProfileErrorCode.INVALID_PROFILE
        "unsupported_format" -> ProfileErrorCode.UNSUPPORTED_FORMAT
        "unsupported_channels" -> ProfileErrorCode.UNSUPPORTED_CHANNELS
        "catalog_corrupt" -> ProfileErrorCode.CATALOG_UNAVAILABLE
        "invalid_argument" -> ProfileErrorCode.INVALID_ARGUMENT
        else -> ProfileErrorCode.UNKNOWN
    }
    return ProfileException(code, detail.ifEmpty { wire }, error)
}

internal inline fun <T> profileCall(block: () -> T): T =
    try {
        block()
    } catch (error: IllegalStateException) {
        throw profileException(error)
    }
