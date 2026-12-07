package dev.passage.profiles

import dev.usbdac.BitPerfectState
import dev.usbdac.OutputDecision

/** What the app knows about the source. The library cannot inspect a codec. */
public enum class SourceFidelity {
    LOSSLESS,
    LOSSY,
    UNKNOWN,
}

/** The one verdict for the whole signal path. */
public enum class FidelityVerdict {
    BIT_PERFECT,
    PERSONALIZED,
    CONVERTED,
    PERSONALIZED_AND_CONVERTED,
    SOFTWARE_GAIN,
    SOURCE_LOSSY,
    SOURCE_UNKNOWN,
    NOT_VERIFIED,
}

/**
 * The source, the transforms the library can see, the transport verdict, and
 * the one line an app should show.
 */
public data class SignalPath(
    public val verdict: FidelityVerdict,
    public val source: SourceFidelity,
    public val sourceLabel: String?,
    public val stages: List<ProfileStageInfo>,
    public val conversion: String?,
    public val softwareGainDb: Float,
    public val transport: BitPerfectState,
    public val headline: String,
    public val detail: String,
)

/**
 * The honesty rules in one function. `BIT_PERFECT` is never set unless the
 * source is lossless, no stage, conversion or software gain is active, and the
 * transport is [BitPerfectState.Verified].
 */
internal fun buildSignalPath(
    decision: OutputDecision,
    transport: BitPerfectState,
    stages: List<ProfileStageInfo>,
    source: SourceFidelity,
    sourceLabel: String?,
    softwareGainDb: Float,
): SignalPath {
    val conversion = decision.conversion?.description
    val profile = stages.firstOrNull()
    val gain = softwareGainDb != 0f
    val sourceText = sourceLabel?.takeIf { it.isNotBlank() }
    val profileText = profile?.name?.takeIf { it.isNotBlank() }

    if (transport !is BitPerfectState.Verified) {
        val headline = when (transport) {
            is BitPerfectState.RequestedViaPlatform -> "Bit-perfect requested from Android (not verifiable)"
            is BitPerfectState.Unverifiable -> transport.reason
            is BitPerfectState.NotVerified -> transport.reason
            else -> "Transport not verified"
        }
        val parts = buildList {
            if (profileText != null) add("Profile: $profileText")
            if (conversion != null) add(conversion)
            if (gain) add("Software gain ${formatDb(softwareGainDb)}")
            add("USB transport not verified")
        }
        return SignalPath(
            verdict = FidelityVerdict.NOT_VERIFIED,
            source = source,
            sourceLabel = sourceText,
            stages = stages,
            conversion = conversion,
            softwareGainDb = softwareGainDb,
            transport = transport,
            headline = headline,
            detail = parts.joinToString(" · "),
        )
    }

    val verdict = when {
        profile != null && conversion != null -> FidelityVerdict.PERSONALIZED_AND_CONVERTED
        profile != null -> FidelityVerdict.PERSONALIZED
        conversion != null -> FidelityVerdict.CONVERTED
        gain -> FidelityVerdict.SOFTWARE_GAIN
        source == SourceFidelity.LOSSY -> FidelityVerdict.SOURCE_LOSSY
        source == SourceFidelity.UNKNOWN -> FidelityVerdict.SOURCE_UNKNOWN
        else -> FidelityVerdict.BIT_PERFECT
    }
    val headline = when (verdict) {
        FidelityVerdict.BIT_PERFECT -> "Bit-perfect"
        FidelityVerdict.PERSONALIZED ->
            "Personalized · ${profileText ?: "profile"}" + if (source == SourceFidelity.LOSSY && sourceText != null) " · $sourceText" else ""
        FidelityVerdict.CONVERTED ->
            "Converted · ${conversion ?: "format change"}" + if (source == SourceFidelity.LOSSY && sourceText != null) " · $sourceText" else ""
        FidelityVerdict.PERSONALIZED_AND_CONVERTED ->
            "Personalized · ${profileText ?: "profile"} · converted"
        FidelityVerdict.SOFTWARE_GAIN -> "Software gain · ${formatDb(softwareGainDb)}"
        FidelityVerdict.SOURCE_LOSSY -> "Direct USB · ${sourceText ?: "lossy source"}"
        FidelityVerdict.SOURCE_UNKNOWN -> "Direct USB · source not declared"
        FidelityVerdict.NOT_VERIFIED -> "Transport not verified"
    }
    val detail = buildList {
        when (verdict) {
            FidelityVerdict.BIT_PERFECT -> add("Lossless source, no processing, USB transport verified.")
            FidelityVerdict.PERSONALIZED -> add("Source unchanged; ${profileText ?: "the profile"} is applied.")
            FidelityVerdict.CONVERTED -> add(conversion ?: "The library changed the sample rate or depth.")
            FidelityVerdict.PERSONALIZED_AND_CONVERTED -> {
                add("${profileText ?: "The profile"} is applied.")
                add(conversion ?: "The library also changed the format.")
            }
            FidelityVerdict.SOFTWARE_GAIN -> add("Software gain ${formatDb(softwareGainDb)} changed the samples.")
            FidelityVerdict.SOURCE_LOSSY -> add("The decoded stream is transported untouched; the source is lossy.")
            FidelityVerdict.SOURCE_UNKNOWN -> add("The app did not say whether the source is lossless.")
            FidelityVerdict.NOT_VERIFIED -> Unit
        }
        if (sourceText != null) add("Source: $sourceText")
        add("USB transport verified.")
    }
    return SignalPath(
        verdict = verdict,
        source = source,
        sourceLabel = sourceText,
        stages = stages,
        conversion = conversion,
        softwareGainDb = softwareGainDb,
        transport = transport,
        headline = headline,
        detail = detail.joinToString(" "),
    )
}

private fun formatDb(value: Float): String =
    if (value == 0f) "0 dB" else String.format(java.util.Locale.ROOT, "%+.1f dB", value)
