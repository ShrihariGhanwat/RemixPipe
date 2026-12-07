package dev.usbdac

import java.util.Collections

/** Whether the USB wire order must match the producer order. */
public enum class PcmLayoutPolicy { EXACT_ORDER, PERMUTATION }

/** Named producer channels; no channel mixing is implied. */
public class PcmChannelConstraint(
    positions: List<CaptureChannelPosition>,
    public val policy: PcmLayoutPolicy = PcmLayoutPolicy.PERMUTATION,
) {
    public val positions: List<CaptureChannelPosition> = Collections.unmodifiableList(positions.toList())

    init {
        require(this.positions.size in 1..8 && this.positions.distinct().size == this.positions.size &&
            this.positions.all { it in CONVENTIONAL_PCM_POSITIONS }) { "PCM layout requires 1..8 unique conventional positions" }
    }
}

internal val CONVENTIONAL_PCM_POSITIONS = setOf(
    CaptureChannelPosition.FRONT_LEFT, CaptureChannelPosition.FRONT_RIGHT, CaptureChannelPosition.FRONT_CENTER,
    CaptureChannelPosition.LOW_FREQUENCY, CaptureChannelPosition.BACK_LEFT, CaptureChannelPosition.BACK_RIGHT,
    CaptureChannelPosition.FRONT_LEFT_OF_CENTER, CaptureChannelPosition.FRONT_RIGHT_OF_CENTER,
    CaptureChannelPosition.BACK_CENTER, CaptureChannelPosition.SIDE_LEFT, CaptureChannelPosition.SIDE_RIGHT,
)

/** One session-bound native authority; diagnostic values do not grant legacy open. */
public class ConstrainedPcmFormat private constructor(
    @get:JvmSynthetic internal val owner: Any,
    @get:JvmSynthetic internal val receiptId: Long,
    public val format: StreamFormat,
    public val constraint: PcmChannelConstraint,
    wireToSource: List<Int>,
) {
    /** Wire lane j receives producer lane wireToSource[j]. */
    public val wireToSource: List<Int> = Collections.unmodifiableList(wireToSource.toList())

    @JvmSynthetic
    internal fun requireOwner(candidate: Any) {
        require(owner === candidate) { "layout receipt belongs to another session" }
    }

    internal companion object {
        @JvmSynthetic
        internal fun create(owner: Any, receiptId: Long, format: StreamFormat, constraint: PcmChannelConstraint, wireToSource: List<Int>): ConstrainedPcmFormat =
            ConstrainedPcmFormat(owner, receiptId, format, constraint, wireToSource)
    }
}
