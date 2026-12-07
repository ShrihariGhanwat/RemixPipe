package dev.passage.profiles

/** What kind of headphone a correction was measured on. */
public enum class CorrectionKind {
    OVER_EAR,
    IN_EAR,
    EARBUD,
    OTHER,
}

/** One search/list result. The source and rig disambiguate model variants. */
public data class CorrectionProfileSummary(
    public val id: String,
    public val name: String,
    public val source: String,
    public val rig: String,
    public val kind: CorrectionKind,
    public val preampDb: Float,
    public val filterCount: Int,
    public val designRateHz: Int,
    public val peakGainDb: Float,
)

/** A log-spaced correction curve from 20 Hz to 20 kHz. */
public data class ProfileCurve(
    public val frequenciesHz: FloatArray,
    /** The correction filters alone, preamp excluded. */
    public val magnitudeDb: FloatArray,
    /** `magnitudeDb + effectivePreampDb`: what the signal actually gets. */
    public val outputDb: FloatArray,
    public val effectivePreampDb: Float,
    /** The actual peak of the final cascade, not the requested ceiling. */
    public val peakGainDb: Float,
)

/** One stage actually applied, for the signal-path display. */
public data class ProfileStageInfo(
    public val kind: String,
    public val profileId: String,
    public val name: String,
    public val label: String,
    public val customized: Boolean,
)

/** The live counters and settings of a [ProfileProcessor]. */
public data class ProfileStats(
    public val effectivePreampDb: Float,
    public val peakGainDb: Float,
    public val bassBoostDb: Float,
    public val trebleBoostDb: Float,
    public val requestedMaxGainDb: Float?,
    public val customized: Boolean,
    public val clampedBands: Int,
    public val clippedSamples: Long,
    public val invalidSamples: Long,
    public val addedLatencyFrames: Int,
    public val stages: List<ProfileStageInfo>,
)

/** A catalogue entry and its raw AutoEq curve. */
public class CorrectionProfile internal constructor(
    public val summary: CorrectionProfileSummary,
) {
    /**
     * The raw AutoEq fit at its design rate, preamp excluded in
     * [ProfileCurve.magnitudeDb]. For the live, customised graph use
     * [ProfileOutput.curve] or [PassageProfiles.curve].
     */
    public fun curve(points: Int = 128): ProfileCurve {
        val profile = PassageProfile(
            PROFILE_SCHEMA,
            null,
            null,
            true,
            listOf(HeadphoneCorrection(summary.id)),
        )
        return PassageProfiles.curve(profile, points, summary.designRateHz)
    }
}
