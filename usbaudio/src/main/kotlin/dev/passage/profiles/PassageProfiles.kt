package dev.passage.profiles

import dev.usbdac.BitPerfectState
import dev.usbdac.OutputDecision
import dev.usbdac.PcmOutput
import dev.usbdac.StreamEncoding
import dev.usbdac.WriteFormat
import kotlinx.coroutines.flow.StateFlow
import org.json.JSONArray
import org.json.JSONObject

/**
 * The app-facing Passage Profiles API. It owns the catalogue search, the profile
 * document and the output wrapper; it never stores a profile or downloads data.
 *
 * Every call that reaches the native library can fail with a [ProfileException].
 * Look at [ProfileErrorCode] and offer the matching action: choose another
 * profile, disable it for a DSD track, or report a build error.
 */
public object PassageProfiles {
    /** AutoEq revision embedded in this build, for an About screen. */
    public val catalogVersion: String
        get() = profileCall { backend.catalogVersion() }

    /** Number of correction profiles in this build. */
    public val profileCount: Int
        get() = profileCall { backend.catalogCount() }

    /** The fixed AutoEq boost shelves: 105 Hz and 10 kHz, Q 0.70. */
    public const val BASS_BOOST_FREQUENCY_HZ: Int = 105
    public const val TREBLE_BOOST_FREQUENCY_HZ: Int = 10_000
    public const val BOOST_Q: Float = 0.70f

    /** AutoEq's optimizer default, a suggested initial max-gain value. */
    public const val DEFAULT_MAX_GAIN_DB: Float = 6.0f

    internal var backend: ProfilesBackend = NativeProfilesBackend

    /** Name search; empty query returns the first page. Call off the main thread. */
    public fun search(query: String, limit: Int = 50): List<CorrectionProfileSummary> {
        val text = profileCall { backend.search(query, limit.coerceIn(1, 200)) }
        return parseSummaries(text)
    }

    /** A page in name order, for a browse list with no query. */
    public fun browse(offset: Int = 0, limit: Int = 50): List<CorrectionProfileSummary> {
        val text = profileCall { backend.browse(offset.coerceAtLeast(0), limit.coerceIn(1, 200)) }
        return parseSummaries(text)
    }

    /** One catalogue entry, or null when this build does not contain the id. */
    public fun correction(id: String): CorrectionProfile? {
        val text = profileCall { backend.correction(id) } ?: return null
        return CorrectionProfile(parseSummary(JSONObject(text)))
    }

    /** A disabled profile with the current schema, for an app template. */
    public fun defaultProfile(): PassageProfile =
        parseProfile(profileCall { backend.profileTemplate() })

    /** Parses through the native validator and returns the canonical document. */
    public fun profileFromJson(json: String): PassageProfile =
        parseProfile(profileCall { backend.profileParse(json) })

    /** Serialises the document. The native validator is not re-run. */
    public fun profileToJson(profile: PassageProfile): String = profile.toJson()

    /**
     * Imports an Equalizer APO parametric EQ: the `ParametricEQ.txt` format AutoEq,
     * Squiglink and most headphone databases export. It reads `Preamp:` and
     * `Filter:` lines (`PK`, `LSC`/`LS`, `HSC`/`HS`, `LP`, `HP`, `BP`, `NO`, `AP`,
     * with `Q`, `BW Oct` or a shelf slope), keeps `OFF` bands disabled and ignores
     * comments. Anything else Equalizer APO would apply (GraphicEQ, per-channel
     * filters, convolution) is refused with the line number, so the EQ never
     * plays fewer bands than the file lists. Add the result to a profile with
     * [PassageProfile.withParametricEq]. Call off the main thread.
     */
    public fun importEqualizerApo(text: String, name: String? = null): ParametricEq =
        parametricEqFromJson(JSONObject(profileCall { backend.importEqualizerApo(text, name) }))
            .also { it.validate() }

    /** Builds a processor. The profile is validated by the native layer. */
    public fun processor(format: WriteFormat, profile: PassageProfile): ProfileProcessor {
        profile.validate()
        val handle = profileCall { backend.processorCreate(formatJson(format), profile.toJson()) }
        return ProfileProcessor(handle, format, profile)
    }

    /** Wraps an output; a disabled profile is a pass-through with the target's verdict. */
    public fun wrap(
        target: PcmOutput,
        format: WriteFormat,
        profile: PassageProfile,
        transport: StateFlow<BitPerfectState> = target.bitPerfect,
    ): ProfileOutput {
        val processor = if (profile.enabled) processor(format, profile) else null
        return ProfileOutput(target, format, profile, processor, transport)
    }

    /**
     * The correction graph for a profile document at `sampleRateHz`. The live
     * [ProfileOutput.curve] uses the output's real rate; this is for a preview
     * before a stream is open.
     */
    public fun curve(
        profile: PassageProfile,
        points: Int = 128,
        sampleRateHz: Int = 48_000,
    ): ProfileCurve {
        // A disabled profile still has stages; preview what it would do.
        val preview = if (profile.enabled || profile.stages.isEmpty()) profile else profile.withEnabled(true)
        preview.validate()
        return parseCurve(JSONObject(profileCall { backend.curve(preview.toJson(), sampleRateHz, points) }))
    }

    /** One pure function implementing the source × stages × transport rules. */
    public fun describeSignalPath(
        decision: OutputDecision,
        transport: BitPerfectState,
        stages: List<ProfileStageInfo>,
        source: SourceFidelity,
        sourceLabel: String? = null,
        softwareGainDb: Float = 0f,
    ): SignalPath = buildSignalPath(decision, transport, stages, source, sourceLabel, softwareGainDb)

    internal fun formatJson(format: WriteFormat): String {
        val encoding = when (format.encoding) {
            StreamEncoding.PCM -> "pcm"
            StreamEncoding.PCM_U8 -> "pcm_u8"
            StreamEncoding.PCM_FLOAT32 -> "pcm_float32"
            StreamEncoding.DOP, StreamEncoding.DSD_NATIVE -> throw ProfileException(
                ProfileErrorCode.UNSUPPORTED_FORMAT,
                "DoP and native DSD need an explicit DSD-to-PCM conversion before a profile",
            )
        }
        return JSONObject()
            .put("sampleRate", format.sampleRate)
            .put("channels", format.channels)
            .put("validBits", format.validBits)
            .put("subslotBytes", format.subslotBytes)
            .put("encoding", encoding)
            .toString()
    }
}

/** An open native profile processor. Build it off the audio thread. */
public class ProfileProcessor internal constructor(
    internal val handle: Long,
    public val format: WriteFormat,
    public val profile: PassageProfile,
) {
    private val closed = java.util.concurrent.atomic.AtomicBoolean(false)

    /** Processes whole frames in place and returns the bytes processed. */
    public fun process(buffer: java.nio.ByteBuffer, offset: Int = buffer.position(), count: Int = buffer.remaining()): Int {
        checkOpen()
        return profileCall { PassageProfiles.backend.processorProcess(handle, buffer, offset, count) }
    }

    /** Clears filter state and clipping counters; call it on a seek or flush. */
    public fun reset(): Unit {
        checkOpen()
        profileCall { PassageProfiles.backend.processorReset(handle) }
    }

    /** The effective preamp, peak, clipping counters and applied stages. */
    public fun stats(): ProfileStats = profileCall {
        parseStats(JSONObject(PassageProfiles.backend.processorStats(handle)))
    }

    /** The graph of the exact final cascade, including boosts and preamp. */
    public fun curve(points: Int = 128): ProfileCurve = profileCall {
        parseCurve(JSONObject(PassageProfiles.backend.processorCurve(handle, points)))
    }

    /** The stages applied, in order. */
    public val stages: List<ProfileStageInfo> get() = stats().stages

    /** A profile handed over by [crossfadeTo] is fading in, or waiting for a running fade. */
    public val isCrossfading: Boolean
        get() = profileCall { JSONObject(PassageProfiles.backend.processorStats(handle)).optBoolean("crossfading", false) }

    public val effectivePreampDb: Float get() = stats().effectivePreampDb
    public val peakGainDb: Float get() = stats().peakGainDb
    public val clippedSamples: Long get() = stats().clippedSamples
    public val invalidSamples: Long get() = stats().invalidSamples

    /**
     * Hands [next] over without a click: for [fadeFrames] frames (20 ms when
     * negative) the output moves from this profile to [next]'s, whose filters
     * first settle on the most recent input. A hand-over during a running fade
     * waits for it; a later one replaces a waiting one. [next] must have the same
     * format. Afterwards [next] is closed: this processor owns it.
     */
    public fun crossfadeTo(next: ProfileProcessor, fadeFrames: Int = -1): Unit {
        checkOpen()
        next.checkOpen()
        profileCall { PassageProfiles.backend.processorCrossfade(handle, next.handle, fadeFrames) }
        next.closed.set(true)
    }

    /** Releases the native processor. Safe to call again. */
    public fun close(): Unit {
        if (!closed.compareAndSet(false, true)) return
        profileCall { PassageProfiles.backend.processorClose(handle) }
    }

    private fun checkOpen() {
        if (closed.get()) throw ProfileException(ProfileErrorCode.INVALID_ARGUMENT, "the profile processor is closed")
    }
}

private fun parseSummaries(json: String): List<CorrectionProfileSummary> {
    val array = JSONArray(json)
    return List(array.length()) { index -> parseSummary(array.getJSONObject(index)) }
}

private fun parseSummary(value: JSONObject): CorrectionProfileSummary = CorrectionProfileSummary(
    id = value.getString("id"),
    name = value.getString("name"),
    source = value.getString("source"),
    rig = value.getString("rig"),
    kind = when (value.optString("kind")) {
        "over_ear" -> CorrectionKind.OVER_EAR
        "in_ear" -> CorrectionKind.IN_EAR
        "earbud" -> CorrectionKind.EARBUD
        else -> CorrectionKind.OTHER
    },
    preampDb = value.optDouble("preampDb", 0.0).toFloat(),
    filterCount = value.optInt("filterCount", 0),
    designRateHz = value.optInt("designRateHz", 44_100),
    peakGainDb = value.optDouble("peakGainDb", 0.0).toFloat(),
)

internal fun parseProfile(json: String): PassageProfile =
    PassageProfile.fromJsonObject(JSONObject(json)).also { it.validate() }

private fun parseCurve(value: JSONObject): ProfileCurve = ProfileCurve(
    frequenciesHz = value.getJSONArray("frequencies").toFloatArray(),
    magnitudeDb = value.getJSONArray("magnitudeDb").toFloatArray(),
    outputDb = value.getJSONArray("outputDb").toFloatArray(),
    effectivePreampDb = value.optDouble("effectivePreampDb", 0.0).toFloat(),
    peakGainDb = value.optDouble("peakGainDb", 0.0).toFloat(),
)

private fun parseStats(value: JSONObject): ProfileStats {
    val stages = value.optJSONArray("stages") ?: JSONArray()
    return ProfileStats(
        effectivePreampDb = value.optDouble("effectivePreampDb", 0.0).toFloat(),
        peakGainDb = value.optDouble("peakGainDb", 0.0).toFloat(),
        bassBoostDb = value.optDouble("bassBoostDb", 0.0).toFloat(),
        trebleBoostDb = value.optDouble("trebleBoostDb", 0.0).toFloat(),
        requestedMaxGainDb = if (value.isNull("requestedMaxGainDb")) null else value.optDouble("requestedMaxGainDb").toFloat(),
        customized = value.optBoolean("customized", false),
        clampedBands = value.optInt("clampedBands", 0),
        clippedSamples = value.optLong("clippedSamples", 0L),
        invalidSamples = value.optLong("invalidSamples", 0L),
        addedLatencyFrames = value.optInt("addedLatencyFrames", 0),
        stages = List(stages.length()) { index ->
            val stage = stages.getJSONObject(index)
            ProfileStageInfo(
                kind = stage.getString("kind"),
                profileId = stage.getString("profileId"),
                name = stage.getString("name"),
                label = stage.getString("label"),
                customized = stage.optBoolean("customized", false),
            )
        },
    )
}

private fun JSONArray.toFloatArray(): FloatArray = FloatArray(length()) { index -> getDouble(index).toFloat() }
