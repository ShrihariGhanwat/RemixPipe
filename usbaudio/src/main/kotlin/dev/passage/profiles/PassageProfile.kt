package dev.passage.profiles

import org.json.JSONArray
import org.json.JSONObject

/** The profile document schema this build understands. */
public const val PROFILE_SCHEMA: String = "usbdac.profiles/v1"

/** AutoEq's bass-boost shelf: 105 Hz, Q 0.70. */
public const val BASS_BOOST_FREQUENCY_HZ: Int = 105

/** AutoEq's treble-boost shelf: 10 kHz, Q 0.70. */
public const val TREBLE_BOOST_FREQUENCY_HZ: Int = 10_000

/** The Q of both AutoEq boost shelves. */
public const val BOOST_Q: Float = 0.70f

/** AutoEq's optimizer default, a suggested starting point for `maxGainDb`. */
public const val DEFAULT_MAX_GAIN_DB: Float = 6.0f

private const val MAX_BOOST_DB: Float = 12.0f
private const val MAX_GAIN_CEILING_DB: Float = 24.0f

/** One typed stage in a [PassageProfile]. */
public interface ProfileStage {
    /** Stable stage name, for example `headphone_correction`. */
    public val kind: String
}

/**
 * AutoEq headphone correction plus the three AutoEq-style controls.
 *
 * `bassBoostDb` and `trebleBoostDb` add shelves at [BASS_BOOST_FREQUENCY_HZ]
 * and [TREBLE_BOOST_FREQUENCY_HZ], Q [BOOST_Q]. `maxGainDb` is a per-band
 * ceiling on positive gains; it is a post-fit clamp, not a re-optimisation.
 */
public data class HeadphoneCorrection(
    public val profileId: String,
    public val extraHeadroomDb: Float = 0f,
    public val bassBoostDb: Float = 0f,
    public val trebleBoostDb: Float = 0f,
    public val maxGainDb: Float? = null,
    public val catalogVersion: String? = null,
) : ProfileStage {
    override val kind: String get() = "headphone_correction"
}

/** The most enabled bands a [ParametricEq] may have. */
public const val MAX_EQ_BANDS: Int = 32

/** The most bands, enabled or not, a [ParametricEq] may store. */
public const val MAX_STORED_EQ_BANDS: Int = 64

/** The quietest and loudest preamp a [ParametricEq] may ask for, in dB. */
public const val MIN_EQ_PREAMP_DB: Double = -60.0
public const val MAX_EQ_PREAMP_DB: Double = 30.0

/**
 * The filter type of a [ParametricBand]. Equalizer APO's names: `PK`/`PEQ`/`Modal`,
 * `LSC`/`LS`, `HSC`/`HS`, `LP`/`LPQ`, `HP`/`HPQ`, `BP`, `NO`, `AP`.
 */
public enum class BandType(internal val jsonName: String) {
    PEAKING("peaking"),
    LOW_SHELF("lowShelf"),
    HIGH_SHELF("highShelf"),
    LOW_PASS("lowPass"),
    HIGH_PASS("highPass"),
    BAND_PASS("bandPass"),
    NOTCH("notch"),
    ALL_PASS("allPass"),
    ;

    /** Peaking and shelves have a gain; the others do not. */
    public val usesGain: Boolean get() = this == PEAKING || this == LOW_SHELF || this == HIGH_SHELF

    /** Shelves can take a slope and a corner frequency. */
    public val isShelf: Boolean get() = this == LOW_SHELF || this == HIGH_SHELF

    internal companion object {
        fun fromJson(name: String): BandType =
            entries.firstOrNull { it.jsonName == name }
                ?: throw ProfileException(ProfileErrorCode.INVALID_PROFILE, "unknown band type $name")
    }
}

/**
 * One band of a [ParametricEq]. Exactly one of [q], [slope] and [bandwidthOctaves]
 * describes its width. [gainDb] is set for peaking and shelves only.
 */
public data class ParametricBand(
    public val type: BandType,
    public val frequencyHz: Double,
    public val gainDb: Double? = null,
    public val q: Double? = null,
    /** Shelf slope S: Equalizer APO's `<n>dB` divided by 12. */
    public val slope: Double? = null,
    /** Equalizer APO `BW Oct`; not for shelves. */
    public val bandwidthOctaves: Double? = null,
    /** Equalizer APO `LS`/`HS` with a width: [frequencyHz] is a corner frequency. */
    public val cornerFrequency: Boolean = false,
    /** A disabled band stays in the document but is not processed. */
    public val enabled: Boolean = true,
)

/**
 * A parametric EQ stored in the profile, usually imported from an Equalizer APO
 * `ParametricEQ.txt` with [PassageProfiles.importEqualizerApo]. The profile keeps
 * the bands themselves, so the EQ plays the same after a library update.
 */
public data class ParametricEq(
    public val bands: List<ParametricBand>,
    /** The file's `Preamp:` total. The processor lowers it further if the bands would clip. */
    public val preampDb: Double = 0.0,
    public val name: String? = null,
    public val source: String? = null,
) : ProfileStage {
    override val kind: String get() = "parametric_eq"
}

/**
 * A user-owned playback profile. The app persists it, names it and decides which
 * one is active; the library validates and applies it.
 *
 * Use [PassageProfiles.profileFromJson] to parse (the native schema validator is
 * authoritative) and [toJson] to store. A disabled profile keeps its stages.
 */
public class PassageProfile internal constructor(
    public val schema: String,
    public val id: String?,
    public val name: String?,
    public val enabled: Boolean,
    public val stages: List<ProfileStage>,
) {
    /** The headphone-correction stage, when the profile has one. */
    public val headphoneCorrection: HeadphoneCorrection?
        get() = stages.filterIsInstance<HeadphoneCorrection>().firstOrNull()

    /** The parametric-EQ stage, when the profile has one. */
    public val parametricEq: ParametricEq?
        get() = stages.filterIsInstance<ParametricEq>().firstOrNull()

    /** The stage names this build understands, in profile order. */
    public val stageKinds: List<String>
        get() = stages.map { it.kind }

    /** Same profile, enabled or disabled; the stages are kept. */
    public fun withEnabled(enabled: Boolean): PassageProfile =
        PassageProfile(schema, id, name, enabled, stages)

    /** Replaces the headphone-correction stage, or removes it when null. */
    public fun withHeadphoneCorrection(correction: HeadphoneCorrection?): PassageProfile {
        val remaining = stages.filterNot { it is HeadphoneCorrection }
        return PassageProfile(
            schema,
            id,
            name,
            enabled,
            if (correction == null) remaining else remaining + correction,
        )
    }

    /** Replaces the parametric-EQ stage, or removes it when null. */
    public fun withParametricEq(eq: ParametricEq?): PassageProfile {
        val remaining = stages.filterNot { it is ParametricEq }
        return PassageProfile(schema, id, name, enabled, if (eq == null) remaining else remaining + eq)
    }

    /** A stable `usbdac.profiles/v1` document for app storage. */
    public fun toJson(): String {
        val root = JSONObject()
        root.put("schema", schema)
        id?.let { root.put("id", it) }
        name?.let { root.put("name", it) }
        root.put("enabled", enabled)
        val array = JSONArray()
        for (stage in stages) {
            when (stage) {
                is HeadphoneCorrection -> {
                    val objectValue = JSONObject()
                    objectValue.put("type", "headphoneCorrection")
                    objectValue.put("profile", stage.profileId)
                    objectValue.put("extraHeadroomDb", stage.extraHeadroomDb.toDouble())
                    objectValue.put("bassBoostDb", stage.bassBoostDb.toDouble())
                    objectValue.put("trebleBoostDb", stage.trebleBoostDb.toDouble())
                    stage.maxGainDb?.let { objectValue.put("maxGainDb", it.toDouble()) }
                    stage.catalogVersion?.let { objectValue.put("catalogVersion", it) }
                    array.put(objectValue)
                }
                is ParametricEq -> array.put(stage.toJsonObject())
            }
        }
        root.put("stages", array)
        return root.toString()
    }

    internal fun validate(): Unit {
        if (schema != PROFILE_SCHEMA) {
            throw ProfileException(ProfileErrorCode.INVALID_PROFILE, "schema must be $PROFILE_SCHEMA, found $schema")
        }
        if (enabled && stages.isEmpty()) {
            throw ProfileException(ProfileErrorCode.INVALID_PROFILE, "an enabled profile needs at least one stage")
        }
        if (stages.count { it is HeadphoneCorrection } > 1) {
            throw ProfileException(ProfileErrorCode.INVALID_PROFILE, "a profile may contain one headphone correction")
        }
        if (stages.count { it is ParametricEq } > 1) {
            throw ProfileException(ProfileErrorCode.INVALID_PROFILE, "a profile may contain one parametric EQ")
        }
        for (stage in stages) {
            if (stage is ParametricEq) {
                stage.validate()
                continue
            }
            if (stage !is HeadphoneCorrection) {
                throw ProfileException(ProfileErrorCode.UNSUPPORTED_STAGE, stage.kind)
            }
            if (stage.profileId.isBlank()) {
                throw ProfileException(ProfileErrorCode.INVALID_PROFILE, "headphoneCorrection.profile must not be empty")
            }
            if (!stage.extraHeadroomDb.isFinite() || stage.extraHeadroomDb !in -24f..0f) {
                throw ProfileException(
                    ProfileErrorCode.INVALID_PROFILE,
                    "headphoneCorrection.extraHeadroomDb must be between -24 and 0 dB",
                )
            }
            if (!stage.bassBoostDb.isFinite() || stage.bassBoostDb !in -MAX_BOOST_DB..MAX_BOOST_DB) {
                throw ProfileException(
                    ProfileErrorCode.INVALID_PROFILE,
                    "headphoneCorrection.bassBoostDb must be between -$MAX_BOOST_DB and $MAX_BOOST_DB dB",
                )
            }
            if (!stage.trebleBoostDb.isFinite() || stage.trebleBoostDb !in -MAX_BOOST_DB..MAX_BOOST_DB) {
                throw ProfileException(
                    ProfileErrorCode.INVALID_PROFILE,
                    "headphoneCorrection.trebleBoostDb must be between -$MAX_BOOST_DB and $MAX_BOOST_DB dB",
                )
            }
            stage.maxGainDb?.let {
                if (!it.isFinite() || it !in 0f..MAX_GAIN_CEILING_DB) {
                    throw ProfileException(
                        ProfileErrorCode.INVALID_PROFILE,
                        "headphoneCorrection.maxGainDb must be between 0 and $MAX_GAIN_CEILING_DB dB",
                    )
                }
            }
        }
    }

    internal companion object {
        fun fromJsonObject(value: JSONObject): PassageProfile {
            val schema = value.optString("schema", PROFILE_SCHEMA)
            val id = if (value.isNull("id")) null else value.optString("id")
            val name = if (value.isNull("name")) null else value.optString("name")
            val enabled = value.optBoolean("enabled", false)
            val stages = mutableListOf<ProfileStage>()
            val array = value.optJSONArray("stages") ?: JSONArray()
            for (index in 0 until array.length()) {
                val stageValue = array.getJSONObject(index)
                when (val type = stageValue.optString("type")) {
                    "headphoneCorrection" -> {
                        stages += HeadphoneCorrection(
                            profileId = stageValue.optString("profile"),
                            extraHeadroomDb = stageValue.optDouble("extraHeadroomDb", 0.0).toFloat(),
                            bassBoostDb = stageValue.optDouble("bassBoostDb", 0.0).toFloat(),
                            trebleBoostDb = stageValue.optDouble("trebleBoostDb", 0.0).toFloat(),
                            maxGainDb = if (stageValue.isNull("maxGainDb")) null else stageValue.optDouble("maxGainDb").toFloat(),
                            catalogVersion = if (stageValue.isNull("catalogVersion")) null else stageValue.optString("catalogVersion"),
                        )
                    }
                    "parametricEq" -> stages += parametricEqFromJson(stageValue)
                    else -> throw ProfileException(ProfileErrorCode.UNSUPPORTED_STAGE, type)
                }
            }
            return PassageProfile(schema, id, name, enabled, stages).also { it.validate() }
        }
    }
}

internal fun ParametricEq.toJsonObject(): JSONObject {
    val value = JSONObject()
    value.put("type", "parametricEq")
    name?.let { value.put("name", it) }
    source?.let { value.put("source", it) }
    value.put("preampDb", preampDb)
    val array = JSONArray()
    for (band in bands) {
        val bandValue = JSONObject()
        bandValue.put("type", band.type.jsonName)
        bandValue.put("enabled", band.enabled)
        bandValue.put("frequencyHz", band.frequencyHz)
        band.gainDb?.let { bandValue.put("gainDb", it) }
        band.q?.let { bandValue.put("q", it) }
        band.slope?.let { bandValue.put("slope", it) }
        band.bandwidthOctaves?.let { bandValue.put("bandwidthOctaves", it) }
        if (band.cornerFrequency) bandValue.put("cornerFrequency", true)
        array.put(bandValue)
    }
    value.put("bands", array)
    return value
}

internal fun parametricEqFromJson(value: JSONObject): ParametricEq {
    val array = value.optJSONArray("bands") ?: JSONArray()
    fun JSONObject.optionalDouble(key: String): Double? = if (isNull(key)) null else getDouble(key)
    val bands = List(array.length()) { index ->
        val band = array.getJSONObject(index)
        ParametricBand(
            type = BandType.fromJson(band.optString("type")),
            frequencyHz = band.optDouble("frequencyHz", Double.NaN),
            gainDb = band.optionalDouble("gainDb"),
            q = band.optionalDouble("q"),
            slope = band.optionalDouble("slope"),
            bandwidthOctaves = band.optionalDouble("bandwidthOctaves"),
            cornerFrequency = band.optBoolean("cornerFrequency", false),
            enabled = band.optBoolean("enabled", true),
        )
    }
    return ParametricEq(
        bands = bands,
        preampDb = value.optDouble("preampDb", 0.0),
        name = if (value.isNull("name")) null else value.optString("name"),
        source = if (value.isNull("source")) null else value.optString("source"),
    )
}

/**
 * The structural rules of a stored EQ. The native layer also checks that each
 * band can be designed (slope and corner-frequency limits) when it parses or
 * builds a processor.
 */
internal fun ParametricEq.validate() {
    fun invalid(message: String): Nothing = throw ProfileException(ProfileErrorCode.INVALID_PROFILE, message)
    if (bands.size > MAX_STORED_EQ_BANDS) invalid("parametricEq may store at most $MAX_STORED_EQ_BANDS bands, found ${bands.size}")
    val enabled = bands.count { it.enabled }
    if (enabled > MAX_EQ_BANDS) invalid("parametricEq may enable at most $MAX_EQ_BANDS bands, found $enabled")
    if (!preampDb.isFinite() || preampDb !in MIN_EQ_PREAMP_DB..MAX_EQ_PREAMP_DB) {
        invalid("parametricEq.preampDb must be between $MIN_EQ_PREAMP_DB and $MAX_EQ_PREAMP_DB dB, found $preampDb")
    }
    bands.forEachIndexed { index, band ->
        val where = "parametricEq.bands[$index]"
        if (!band.frequencyHz.isFinite() || band.frequencyHz <= 0.0) invalid("$where: frequency must be positive")
        val widths = listOfNotNull(band.q, band.slope, band.bandwidthOctaves)
        if (widths.size != 1) invalid("$where: set exactly one of q, slope and bandwidthOctaves")
        if (!widths[0].isFinite() || widths[0] <= 0.0) invalid("$where: width must be positive")
        if (band.slope != null && !band.type.isShelf) invalid("$where: a slope applies to shelves only")
        if (band.bandwidthOctaves != null && band.type.isShelf) invalid("$where: bandwidthOctaves does not apply to shelves")
        if (band.cornerFrequency && !band.type.isShelf) invalid("$where: a corner frequency applies to shelves only")
        when {
            band.type.usesGain && band.gainDb == null -> invalid("$where: a ${band.type.jsonName} band needs gainDb")
            !band.type.usesGain && band.gainDb != null -> invalid("$where: a ${band.type.jsonName} band has no gain")
            band.gainDb != null && !band.gainDb.isFinite() -> invalid("$where: gain must be finite")
        }
    }
}
