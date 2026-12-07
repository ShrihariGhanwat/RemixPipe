package dev.usbdac.internal

import dev.usbdac.*
import org.json.JSONArray
import org.json.JSONException
import org.json.JSONObject
import java.util.Locale

internal fun DsdChannelConstraint.toDsdLayoutJson(): String = JSONObject().apply {
    put("version", 1); put("positions", JSONArray(positions.map { it.name.lowercase(Locale.ROOT) }))
}.toString()

internal fun parseDsdLayout(json: String, owner: Any, request: StreamRequest, constraint: DsdChannelConstraint): ConstrainedDsdFormat {
    if (json.toByteArray(Charsets.UTF_8).size > 16384) throw JSONException("DSD layout envelope too large")
    val value = JSONObject(json)
    if (value.keys().asSequence().toSet() != setOf("version", "receipt_id", "format", "positions", "wire_to_source") ||
        value.getInt("version") != 1) throw JSONException("invalid DSD layout schema")
    val id = value.getLong("receipt_id"); if (id <= 0) throw JSONException("invalid DSD receipt")
    val positions = value.getJSONArray("positions")
    if (positions.length() != constraint.positions.size || constraint.positions.indices.any {
            positions.getString(it) != constraint.positions[it].name.lowercase(Locale.ROOT)
        }) throw JSONException("DSD source order changed")
    val formatValue = value.getJSONObject("format")
    if (formatValue.getLong("format_id") != 0L || formatValue.getString("encoding") != "dsd_native" || !formatValue.has("channel_map"))
        throw JSONException("invalid native DSD format")
    val format = parseStreamFormat(formatValue.toString())
    val rate = request.dsdBitRate ?: throw JSONException("missing DSD rate")
    if (request.encoding != StreamEncoding.DSD_NATIVE || request.ratePolicy != RatePolicy.EXACT ||
        rate <= 0 || rate % 8 != 0 || format.encoding != StreamEncoding.DSD_NATIVE || format.dsdBitRate != rate ||
        format.channels != constraint.positions.size || format.validBits != 1 || format.subslotBytes !in setOf(1, 2, 4, 8) ||
        format.bytesPerFrame != format.channels * format.subslotBytes || format.counterRateHz != rate / 8 ||
        rate.toLong() != format.sampleRate.toLong() * format.subslotBytes * 8 || format.rateDiffersFromRequest ||
        format.channelMap.size != format.channels) throw JSONException("invalid native DSD geometry")
    val indices = value.getJSONArray("wire_to_source")
    val permutation = List(indices.length()) { indices.getInt(it) }
    if (permutation.size != format.channels || permutation.toSet() != constraint.positions.indices.toSet() ||
        format.channelMap.indices.any { format.channelMap[it].index != it || format.channelMap[it].topology != null ||
            format.channelMap[it].position != constraint.positions[permutation[it]] }) throw JSONException("invalid DSD lane map")
    return ConstrainedDsdFormat(owner, id, format, constraint, permutation)
}
