package org.schabi.newpipe.player.helper;

import android.content.Context;
import android.content.Intent;
import android.media.AudioManager;
import android.media.audiofx.AudioEffect;

import androidx.annotation.NonNull;
import androidx.core.content.ContextCompat;
import androidx.media.AudioManagerCompat;

import com.google.android.exoplayer2.ExoPlayer;
import com.google.android.exoplayer2.analytics.AnalyticsListener;

import org.schabi.newpipe.player.usb.UsbDacManager;

public class AudioReactor implements AnalyticsListener {

    private static final int STREAM_TYPE = AudioManager.STREAM_MUSIC;

    private final ExoPlayer player;
    private final Context context;
    private final AudioManager audioManager;
    private final UsbDacManager usbDacManager;

    public AudioReactor(@NonNull final Context context,
                        @NonNull final ExoPlayer player) {
        this.player = player;
        this.context = context;
        this.audioManager = ContextCompat.getSystemService(context, AudioManager.class);
        this.usbDacManager = UsbDacManager.get(context);
        player.addAnalyticsListener(this);
    }

    public void dispose() {
        player.removeAnalyticsListener(this);
        notifyAudioSessionUpdate(false, player.getAudioSessionId());
    }

    /*//////////////////////////////////////////////////////////////////////////
    // Volume: the USB DAC's hardware volume (percent) when available, else the system volume
    //////////////////////////////////////////////////////////////////////////*/

    public int getVolume() {
        final int dacVolume = usbDacManager.hardwareVolumePercent();
        return dacVolume >= 0 ? dacVolume : audioManager.getStreamVolume(STREAM_TYPE);
    }

    public void setVolume(final int volume) {
        if (!usbDacManager.setHardwareVolumePercent(volume)) {
            audioManager.setStreamVolume(STREAM_TYPE, volume, 0);
        }
    }

    public int getMaxVolume() {
        return usbDacManager.hardwareVolumePercent() >= 0
                ? 100 : AudioManagerCompat.getStreamMaxVolume(audioManager, STREAM_TYPE);
    }

    /*//////////////////////////////////////////////////////////////////////////
    // Audio Processing
    //////////////////////////////////////////////////////////////////////////*/

    @Override
    public void onAudioSessionIdChanged(@NonNull final EventTime eventTime,
                                        final int audioSessionId) {
        notifyAudioSessionUpdate(true, audioSessionId);
    }
    private void notifyAudioSessionUpdate(final boolean active, final int audioSessionId) {
        final Intent intent = new Intent(active
                ? AudioEffect.ACTION_OPEN_AUDIO_EFFECT_CONTROL_SESSION
                : AudioEffect.ACTION_CLOSE_AUDIO_EFFECT_CONTROL_SESSION);
        intent.putExtra(AudioEffect.EXTRA_AUDIO_SESSION, audioSessionId);
        intent.putExtra(AudioEffect.EXTRA_PACKAGE_NAME, context.getPackageName());
        context.sendBroadcast(intent);
    }
}
