package org.schabi.newpipe.player.helper;

import android.content.Context;
import android.os.Handler;

import com.google.android.exoplayer2.DefaultRenderersFactory;
import com.google.android.exoplayer2.Renderer;
import com.google.android.exoplayer2.audio.AudioSink;
import com.google.android.exoplayer2.mediacodec.MediaCodecSelector;
import com.google.android.exoplayer2.video.VideoRendererEventListener;

import org.schabi.newpipe.player.usb.UsbDacAudioSink;
import org.schabi.newpipe.player.usb.UsbDacManager;

import java.util.ArrayList;

/**
 * A {@link DefaultRenderersFactory} which outputs all audio to a USB DAC through
 * {@link UsbDacAudioSink} instead of Android's {@code AudioTrack}, and optionally only uses
 * {@link CustomMediaCodecVideoRenderer} as an implementation of video codec renders.
 *
 * <p>
 * As no ExoPlayer extension is currently used, the reflection code used by ExoPlayer to try to
 * load video extension libraries is not needed in our case and has been removed. This should be
 * changed in the case an extension is shipped with the app, such as the AV1 one.
 * </p>
 */
public class CustomRenderersFactory extends DefaultRenderersFactory {

    private final boolean useCustomVideoRenderer;

    public CustomRenderersFactory(final Context context, final boolean useCustomVideoRenderer) {
        super(context);
        this.useCustomVideoRenderer = useCustomVideoRenderer;
    }

    @Override
    protected AudioSink buildAudioSink(final Context context,
                                       final boolean enableFloatOutput,
                                       final boolean enableAudioTrackPlaybackParams,
                                       final boolean enableOffload) {
        // Float output is never requested, the sink only takes 16/24/32 bit integer PCM
        return new UsbDacAudioSink(UsbDacManager.get(context));
    }

    @SuppressWarnings("checkstyle:ParameterNumber")
    @Override
    protected void buildVideoRenderers(final Context context,
                                       @ExtensionRendererMode final int extensionRendererMode,
                                       final MediaCodecSelector mediaCodecSelector,
                                       final boolean enableDecoderFallback,
                                       final Handler eventHandler,
                                       final VideoRendererEventListener eventListener,
                                       final long allowedVideoJoiningTimeMs,
                                       final ArrayList<Renderer> out) {
        if (!useCustomVideoRenderer) {
            super.buildVideoRenderers(context, extensionRendererMode, mediaCodecSelector,
                    enableDecoderFallback, eventHandler, eventListener,
                    allowedVideoJoiningTimeMs, out);
            return;
        }
        out.add(new CustomMediaCodecVideoRenderer(context, getCodecAdapterFactory(),
                mediaCodecSelector, allowedVideoJoiningTimeMs, enableDecoderFallback, eventHandler,
                eventListener, MAX_DROPPED_VIDEO_FRAME_COUNT_TO_NOTIFY));
    }
}
