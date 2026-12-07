package dev.usbdac.internal

import dev.usbdac.*
import org.json.JSONArray
import org.json.JSONException
import org.json.JSONObject
import java.util.Locale

internal fun PcmChannelConstraint.toLayoutJson(): String = JSONObject().apply {
    put("version", 1)
    put("policy", if (policy == PcmLayoutPolicy.EXACT_ORDER) "exact_order" else "permutation")
    put("positions", JSONArray(positions.map { it.name.lowercase(Locale.ROOT) }))
}.toString()

internal fun parsePcmLayout(json: String, owner: Any, request: StreamRequest, expected: PcmChannelConstraint): ConstrainedPcmFormat {
    if (json.toByteArray(Charsets.UTF_8).size > 16384) throw JSONException("PCM layout envelope too large")
    val value = JSONObject(json)
    if (value.keys().asSequence().toSet() != setOf("version", "receipt_id", "format", "positions", "policy", "wire_to_source")) {
        throw JSONException("invalid PCM layout envelope schema")
    }
    fun integer(value: Any): Long = when (value) {
        is Int -> value.toLong()
        is Long -> value
        else -> throw JSONException("PCM layout integer required")
    }
    if (integer(value.get("version")) != 1L) throw JSONException("unknown PCM layout version")
    val id = integer(value.get("receipt_id"))
    if (id <= 0) throw JSONException("invalid PCM layout receipt")
    val policy = when (value.getString("policy")) {
        "exact_order" -> PcmLayoutPolicy.EXACT_ORDER
        "permutation" -> PcmLayoutPolicy.PERMUTATION
        else -> throw JSONException("invalid PCM layout policy")
    }
    val positionsJson = value.getJSONArray("positions")
    val positions = List(positionsJson.length()) { index ->
        try {
            val label = positionsJson.getString(index)
            val position = CaptureChannelPosition.valueOf(label.uppercase(Locale.ROOT))
            if (position.name.lowercase(Locale.ROOT) != label) throw JSONException("noncanonical PCM position")
            position
        }
        catch (_: IllegalArgumentException) { throw JSONException("unknown PCM position") }
    }
    if (positions != expected.positions || policy != expected.policy) throw JSONException("PCM source layout changed")
    val formatJson = value.getJSONObject("format")
    if (!formatJson.has("channel_map") || integer(formatJson.get("format_id")) != 0L || formatJson.getString("encoding") != (if (request.encoding == StreamEncoding.PCM_FLOAT32) "pcm_float32" else "pcm")) {
        throw JSONException("invalid strict PCM format")
    }
    listOf("sample_rate", "channels", "valid_bits", "subslot_bytes", "bytes_per_frame", "counter_rate_hz", "interface_number", "alt_setting", "endpoint_address", "service_interval_us").forEach {
        if (integer(formatJson.get(it)) !in 0L..Int.MAX_VALUE.toLong()) throw JSONException("invalid PCM numeric field")
    }
    if (formatJson.get("rate_differs_from_request") !is Boolean || formatJson.get("explicit_feedback") !is Boolean) {
        throw JSONException("invalid PCM format flags")
    }
    val wireJson = formatJson.getJSONArray("channel_map")
    if (wireJson.length() != positions.size) throw JSONException("invalid PCM wire count")
    for (index in 0 until wireJson.length()) {
        val channel = wireJson.getJSONObject(index)
        if (integer(channel.get("index")) != index.toLong() || channel.has("topology")) throw JSONException("invalid PCM wire entry")
        val label = channel.getString("label")
        val named = try { CaptureChannelPosition.valueOf(label.uppercase(Locale.ROOT)) }
            catch (_: IllegalArgumentException) { throw JSONException("unknown PCM wire position") }
        if (named !in CONVENTIONAL_PCM_POSITIONS || named.name.lowercase(Locale.ROOT) != label) throw JSONException("invalid PCM wire position")
    }
    val format = parseStreamFormat(formatJson.toString())
    if (format.channels != positions.size || format.channelMap.size != positions.size ||
        format.channelMap.any { it.position !in CONVENTIONAL_PCM_POSITIONS || it.topology != null } ||
        format.encoding != request.encoding || (format.encoding == StreamEncoding.PCM_FLOAT32 && format.subslotBytes != 4) || format.sampleRate != request.sampleRate ||
        format.validBits != request.bitDepth || format.subslotBytes !in 2..4 ||
        format.validBits > format.subslotBytes * 8 || format.bytesPerFrame != format.channels * format.subslotBytes ||
        format.counterRateHz != request.sampleRate || format.rateDiffersFromRequest || format.dsdBitRate != null) {
        throw JSONException("invalid PCM wire map")
    }
    val permutationJson = value.getJSONArray("wire_to_source")
    val permutation = List(permutationJson.length()) {
        val index = integer(permutationJson.get(it))
        if (index !in 0L until positions.size.toLong()) throw JSONException("invalid PCM wire index")
        index.toInt()
    }
    if (permutation.size != positions.size || permutation.toSet() != positions.indices.toSet() ||
        permutation.indices.any { positions[permutation[it]] != format.channelMap[it].position } ||
        (policy == PcmLayoutPolicy.EXACT_ORDER && permutation.indices.any { permutation[it] != it })) {
        throw JSONException("invalid PCM wire permutation")
    }
    return ConstrainedPcmFormat.create(owner, id, format, PcmChannelConstraint(positions, policy), permutation)
}
