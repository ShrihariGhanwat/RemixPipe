package dev.passage.profiles

import androidx.annotation.RestrictTo
import java.nio.ByteBuffer

/** Player-owned profile ingestion is distinct from physical output acceptance. */
@RestrictTo(RestrictTo.Scope.LIBRARY_GROUP)
public interface PlayerPcmProfileStage {
    public fun processOwned(input: ByteBuffer): PlayerPcmProfileResult
    public fun pumpOwned(maxFrames: Int)
    public fun profileProgress(): PlayerPcmProfileProgress
    public fun cancelOwned(epoch: Long)
}

@RestrictTo(RestrictTo.Scope.LIBRARY_GROUP)
public data class PlayerPcmProfileProgress(val epoch: Long, val operationSequence: Long,
    val ingestedFrames: Long, val generatedFrames: Long, val pendingFrames: Int,
    val physicallyAcceptedFrames: Long?, val processingGeneration: Long, val certain: Boolean)

@RestrictTo(RestrictTo.Scope.LIBRARY_GROUP)
public data class PlayerPcmProfileResult(val consumedBytes: Int, val progress: PlayerPcmProfileProgress, val failure: Throwable?)
