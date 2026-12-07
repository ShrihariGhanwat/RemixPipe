package dev.usbdac

import java.util.Collections

/** A preserved DSD target. DoP needs independent decoder confirmation. */
public enum class DsdTargetEncoding { NATIVE, DOP }

/** Chronological source lane order. Permutation moves whole lanes, never bits. */
public class DsdChannelConstraint(positions: List<CaptureChannelPosition>) {
    public val positions: List<CaptureChannelPosition> = Collections.unmodifiableList(positions.toList())
    init {
        require(this.positions.size in 1..8 && this.positions.distinct().size == this.positions.size &&
            this.positions.all { it in CONVENTIONAL_PCM_POSITIONS }) { "DSD needs unique named source lanes" }
    }
}

/** An immutable receipt minted only by the selector for its committed output. */
public class SelectedDsdLayout private constructor(
    private val selected: SelectedOutput,
    public val request: StreamRequest,
    public val target: DsdTargetEncoding,
    sourceOrder: List<CaptureChannelPosition>,
    producerOrder: List<CaptureChannelPosition>,
    public val wireFormat: StreamFormat,
    wireToSource: List<Int>,
) {
    public val sourceOrder: List<CaptureChannelPosition> = Collections.unmodifiableList(sourceOrder.toList())
    public val producerOrder: List<CaptureChannelPosition> = Collections.unmodifiableList(producerOrder.toList())
    public val wireChannels: List<CaptureChannel> = Collections.unmodifiableList(wireFormat.channelMap.toList())
    public val wireToSource: List<Int> = Collections.unmodifiableList(wireToSource.toList())
    init {
        require(this.sourceOrder.size in 1..8 && this.sourceOrder.distinct().size == this.sourceOrder.size &&
            this.sourceOrder.all { it in CONVENTIONAL_PCM_POSITIONS } &&
            this.producerOrder.size == this.sourceOrder.size && this.producerOrder.toSet() == this.sourceOrder.toSet() &&
            this.wireToSource.size == this.sourceOrder.size && this.wireToSource.toSet() == this.sourceOrder.indices.toSet() &&
            wireChannels.size == this.sourceOrder.size && wireChannels.indices.all {
                wireChannels[it].index == it && wireChannels[it].topology == null &&
                    wireChannels[it].position == this.sourceOrder[this.wireToSource[it]]
            })
        require(request.ratePolicy == RatePolicy.EXACT && request.channels == this.sourceOrder.size &&
            request.dsdBitRate != null && request.dsdBitRate > 0 && request.dsdBitRate % 16 == 0 &&
            when (target) {
                DsdTargetEncoding.NATIVE -> request.encoding == StreamEncoding.DSD_NATIVE && wireFormat.encoding == StreamEncoding.DSD_NATIVE &&
                    wireFormat.dsdBitRate == request.dsdBitRate
                DsdTargetEncoding.DOP -> request.encoding == StreamEncoding.DOP && wireFormat.encoding == StreamEncoding.PCM &&
                    wireFormat.sampleRate == request.dsdBitRate / 16 && wireFormat.validBits == 24 && wireFormat.subslotBytes in 3..4
            })
    }
    public fun belongsTo(output: PcmOutput): Boolean = selected === output && selected.ownsDsdLayout(this) && wireFormat.channelMap == wireChannels

    internal companion object {
        @JvmSynthetic internal fun mint(selected: SelectedOutput, request: StreamRequest, target: DsdTargetEncoding,
            sourceOrder: List<CaptureChannelPosition>, producerOrder: List<CaptureChannelPosition>, wireFormat: StreamFormat,
            wireToSource: List<Int>): SelectedDsdLayout = SelectedDsdLayout(selected, request, target,
                sourceOrder, producerOrder, wireFormat, wireToSource).also { selected.bindDsdLayout(it) }
    }
}

/** Session-bound, single-use proof of a specific native DSD alternate. */
public class ConstrainedDsdFormat internal constructor(
    @get:JvmSynthetic internal val owner: Any,
    @get:JvmSynthetic internal val receiptId: Long,
    public val format: StreamFormat,
    public val constraint: DsdChannelConstraint,
    wireToSource: List<Int>,
) {
    public val wireToSource: List<Int> = Collections.unmodifiableList(wireToSource.toList())
    @JvmSynthetic internal fun requireOwner(candidate: Any) {
        require(owner === candidate) { "DSD receipt belongs to another session" }
    }
}
