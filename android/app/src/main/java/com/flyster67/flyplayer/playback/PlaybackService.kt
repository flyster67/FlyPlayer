package com.flyster67.flyplayer.playback

import android.app.PendingIntent
import android.content.Intent
import android.media.audiofx.LoudnessEnhancer
import android.net.Uri
import android.os.Bundle
import androidx.annotation.OptIn
import androidx.media3.common.AudioAttributes
import androidx.media3.common.C
import androidx.media3.common.MediaItem
import androidx.media3.common.PlaybackException
import androidx.media3.common.Player
import androidx.media3.common.Timeline
import androidx.media3.common.util.UnstableApi
import androidx.media3.datasource.DefaultDataSource
import androidx.media3.datasource.DefaultHttpDataSource
import androidx.media3.datasource.HttpDataSource
import androidx.media3.datasource.ResolvingDataSource
import androidx.media3.exoplayer.DefaultLoadControl
import androidx.media3.exoplayer.ExoPlayer
import androidx.media3.exoplayer.analytics.AnalyticsListener
import androidx.media3.exoplayer.source.DefaultMediaSourceFactory
import androidx.media3.exoplayer.source.MediaSource
import androidx.media3.session.MediaSession
import androidx.media3.session.MediaSessionService
import androidx.media3.session.SessionCommand
import androidx.media3.session.SessionResult
import com.flyster67.flyplayer.MainActivity
import com.flyster67.flyplayer.ui.SleepTimerOption
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.asStateFlow
import com.flyster67.flyplayer.data.Online
import com.flyster67.flyplayer.data.YouTubeRequests
import com.google.common.util.concurrent.Futures
import com.google.common.util.concurrent.ListenableFuture
import java.util.concurrent.Executors
import java.util.concurrent.atomic.AtomicLong

/**
 * Owns the player so audio outlives the Activity. MediaSessionService runs itself as a
 * mediaPlayback foreground service and posts the MediaStyle notification that One UI mirrors
 * on the lock screen and Quick Panel; Bluetooth media buttons reach the same session.
 */
class PlaybackService : MediaSessionService() {

    private var session: MediaSession? = null
    private var loudnessEnabled: Boolean = false
    private var loudnessEnhancer: LoudnessEnhancer? = null
    @OptIn(UnstableApi::class)
    private var currentAudioSessionId: Int = C.AUDIO_SESSION_ID_UNSET
    private var consecutiveErrors = 0
    private var activeAttempt: PlaybackAttempt? = null
    private val prewarmGeneration = AtomicLong(0L)
    private val prewarmExecutor = Executors.newSingleThreadExecutor { runnable ->
        Thread(runnable, "stream-prewarmer").apply { isDaemon = true }
    }

    @OptIn(UnstableApi::class)
    override fun onCreate() {
        super.onCreate()
        Online.initCacheDir(cacheDir)
        loudnessEnabled = getSharedPreferences(PREFS_NAME, MODE_PRIVATE).getBoolean(PREF_LOUDNESS_NORM, false)
        val defaultSources = DefaultMediaSourceFactory(this)
        // YouTube/SoundCloud items carry the page URL; the stream is looked up only when the song is about to play.
        val sources = object : MediaSource.Factory by defaultSources {
            override fun createMediaSource(mediaItem: MediaItem): MediaSource =
                if (Online.needsResolving(mediaItem.localConfiguration?.uri)) {
                    ResolvingMediaSource(mediaItem) { stream ->
                        // Keep headers with this child through cache expiry, eviction and concurrent lookups.
                        val http = ResolvingDataSource.Factory(
                            streamHttpFactory(),
                            YouTubeRequests(stream),
                        )
                        DefaultMediaSourceFactory(DefaultDataSource.Factory(this@PlaybackService, http))
                    }
                } else {
                    defaultSources.createMediaSource(mediaItem)
                }
        }
        val player = ExoPlayer.Builder(this)
            .setLoadControl(buildLoadControl())
            .setMediaSourceFactory(sources)
            .setAudioAttributes(
                AudioAttributes.Builder()
                    .setUsage(C.USAGE_MEDIA)
                    .setContentType(C.AUDIO_CONTENT_TYPE_MUSIC)
                    .build(),
                // ExoPlayer requests focus, ducks for navigation prompts and pauses for calls/other media.
                true,
            )
            // Pause when headphones unplug or Bluetooth earbuds disconnect (ACTION_AUDIO_BECOMING_NOISY).
            .setHandleAudioBecomingNoisy(true)
            // Holds a Wi-Fi lock too, so online streams keep buffering with the screen off.
            .setWakeMode(C.WAKE_MODE_NETWORK)
            .build()
        timer = SleepTimer(player, sleep)
        player.addListener(playerListener(player))
        player.addAnalyticsListener(object : AnalyticsListener {
            override fun onAudioPositionAdvancing(eventTime: AnalyticsListener.EventTime, playoutStartSystemTimeMs: Long) {
                if (eventTime.windowIndex !in 0 until eventTime.timeline.windowCount) return
                val item = eventTime.timeline.getWindow(eventTime.windowIndex, Timeline.Window()).mediaItem
                val tag = item.localConfiguration?.tag as? StreamTag ?: return
                if (tag === player.currentMediaItem?.localConfiguration?.tag) tag.attempt.audioAdvanced(tag)
            }

            override fun onAudioSessionIdChanged(eventTime: AnalyticsListener.EventTime, audioSessionId: Int) {
                currentAudioSessionId = audioSessionId
                applyLoudnessEnhancer(audioSessionId, loudnessEnabled)
            }
        })
        currentAudioSessionId = player.audioSessionId
        applyLoudnessEnhancer(currentAudioSessionId, loudnessEnabled)

        val openApp = PendingIntent.getActivity(
            this,
            0,
            Intent(this, MainActivity::class.java),
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
        )
        session = MediaSession.Builder(this, player)
            .setSessionActivity(openApp)
            .setCallback(RestoreUriCallback())
            .build()
    }

    private fun releaseLoudnessEnhancer() {
        try {
            loudnessEnhancer?.release()
        } catch (_: Throwable) {
            // The audio session may already be gone.
        }
        loudnessEnhancer = null
    }

    @OptIn(UnstableApi::class)
    private fun applyLoudnessEnhancer(sessionId: Int, enabled: Boolean) {
        releaseLoudnessEnhancer()
        if (!enabled || sessionId == C.AUDIO_SESSION_ID_UNSET || sessionId <= 0) return
        try {
            val enhancer = LoudnessEnhancer(sessionId)
            loudnessEnhancer = enhancer
            enhancer.setTargetGain(LOUDNESS_TARGET_GAIN_MB)
            enhancer.setEnabled(true)
        } catch (_: Throwable) {
            releaseLoudnessEnhancer()
        }
    }

    /** Handles 403 stream recovery, skipping broken tracks, and next-track pre-warming. */
    @OptIn(UnstableApi::class)
    private fun playerListener(player: Player) = object : Player.Listener {
        override fun onPlayerError(error: PlaybackException) {
            val currentItem = player.currentMediaItem
            val attempt = (currentItem?.localConfiguration?.tag as? StreamTag)?.attempt
            if (currentItem != null && attempt != null && isHttp403(error)) {
                val page = attempt.resolvedPage ?: currentItem.requestMetadata.mediaUri?.toString()
                page?.let(Online::invalidateStream)
                if (attempt.reject()) {
                    val position = player.currentPosition.coerceAtLeast(0L)
                    val resume = player.playWhenReady
                    player.seekTo(player.currentMediaItemIndex, position)
                    player.prepare()
                    player.playWhenReady = resume
                    return
                }
            }

            // Skip broken tracks; give up after every item failed once.
            consecutiveErrors++
            if (consecutiveErrors < player.mediaItemCount && player.hasNextMediaItem()) {
                player.seekToNextMediaItem()
                player.prepare()
            }
        }

        override fun onMediaItemTransition(mediaItem: MediaItem?, reason: Int) {
            if (reason == Player.MEDIA_ITEM_TRANSITION_REASON_AUTO || reason == Player.MEDIA_ITEM_TRANSITION_REASON_REPEAT) {
                timer?.onTrackEnd()
            }
            if (reason == Player.MEDIA_ITEM_TRANSITION_REASON_PLAYLIST_CHANGED) {
                consecutiveErrors = 0
            }
            val next = (mediaItem?.localConfiguration?.tag as? StreamTag)?.attempt
            if (next !== activeAttempt || reason == Player.MEDIA_ITEM_TRANSITION_REASON_REPEAT) {
                activeAttempt?.resetRetries()
                activeAttempt = next
            }
            scheduleNextPrewarm(player)
        }

        override fun onPlaybackStateChanged(playbackState: Int) {
            if (playbackState == Player.STATE_ENDED) timer?.onTrackEnd()
        }

        override fun onPlayWhenReadyChanged(playWhenReady: Boolean, reason: Int) {
            timer?.onPlayWhenReadyChanged(playWhenReady)
        }

        override fun onIsPlayingChanged(isPlaying: Boolean) {
            if (isPlaying) {
                consecutiveErrors = 0
                scheduleNextPrewarm(player)
            }
        }
    }

    @OptIn(UnstableApi::class)
    private fun isHttp403(error: Throwable?): Boolean {
        var cause: Throwable? = error
        while (cause != null) {
            if (cause is HttpDataSource.InvalidResponseCodeException && cause.responseCode == 403) {
                return true
            }
            cause = cause.cause
        }
        return false
    }

    private fun scheduleNextPrewarm(player: Player) {
        val generation = prewarmGeneration.incrementAndGet()
        val nextIndex = player.nextMediaItemIndex
        if (nextIndex == C.INDEX_UNSET || nextIndex !in 0 until player.mediaItemCount) return
        val nextItem = player.getMediaItemAt(nextIndex)
        val nextUri = nextItem.requestMetadata.mediaUri ?: nextItem.localConfiguration?.uri
        if (!Online.needsResolving(nextUri)) return
        val pageUrl = nextUri.toString()
        prewarmExecutor.execute {
            if (prewarmGeneration.get() == generation) {
                Online.prewarm(pageUrl) { prewarmGeneration.get() == generation }
            }
        }
    }

    override fun onGetSession(controllerInfo: MediaSession.ControllerInfo): MediaSession? = session

    override fun onTaskRemoved(rootIntent: Intent?) {
        val player = session?.player
        if (player == null || !player.playWhenReady || player.mediaItemCount == 0 ||
            player.playbackState == Player.STATE_ENDED || player.playbackState == Player.STATE_IDLE
        ) {
            // Nothing playing: don't linger as a service after the user swipes the app away.
            stopSelf()
        }
    }

    override fun onDestroy() {
        timer?.set(SleepTimerOption.Off)
        timer = null
        releaseLoudnessEnhancer()
        prewarmGeneration.incrementAndGet()
        prewarmExecutor.shutdownNow()
        session?.run {
            player.release()
            release()
        }
        session = null
        super.onDestroy()
    }

    /** Media3 strips MediaItem URIs crossing the controller boundary; Track.toMediaItem keeps a copy in requestMetadata. */
    private inner class RestoreUriCallback : MediaSession.Callback {
        @OptIn(UnstableApi::class)
        override fun onConnect(
            session: MediaSession,
            controller: MediaSession.ControllerInfo,
        ): MediaSession.ConnectionResult {
            val commands = super.onConnect(session, controller).availableSessionCommands.buildUpon()
                .add(SessionCommand(ACTION_SET_LOUDNESS_NORM, Bundle.EMPTY))
                .build()
            return MediaSession.ConnectionResult.AcceptedResultBuilder(session)
                .setAvailableSessionCommands(commands)
                .build()
        }

        override fun onCustomCommand(
            session: MediaSession,
            controller: MediaSession.ControllerInfo,
            customCommand: SessionCommand,
            args: Bundle,
        ): ListenableFuture<SessionResult> {
            if (customCommand.customAction != ACTION_SET_LOUDNESS_NORM) {
                return super.onCustomCommand(session, controller, customCommand, args)
            }
            loudnessEnabled = args.getBoolean(EXTRA_LOUDNESS_ENABLED, false)
            getSharedPreferences(PREFS_NAME, MODE_PRIVATE).edit()
                .putBoolean(PREF_LOUDNESS_NORM, loudnessEnabled).apply()
            applyLoudnessEnhancer(currentAudioSessionId, loudnessEnabled)
            return Futures.immediateFuture(SessionResult(SessionResult.RESULT_SUCCESS))
        }

        override fun onAddMediaItems(
            mediaSession: MediaSession,
            controller: MediaSession.ControllerInfo,
            mediaItems: MutableList<MediaItem>,
        ): ListenableFuture<MutableList<MediaItem>> = Futures.immediateFuture(
            mediaItems.map { it.buildUpon().setUri(it.requestMetadata.mediaUri ?: Uri.parse(it.mediaId)).build() }.toMutableList()
        )
    }

    companion object {
        private val sleep = MutableStateFlow(SleepState())
        internal val sleepState = sleep.asStateFlow()
        internal var timer: SleepTimer? = null
            private set

        @OptIn(UnstableApi::class)
        internal fun streamHttpFactory() = DefaultHttpDataSource.Factory()
            .setDefaultRequestProperties(mapOf("User-Agent" to Online.WEB_USER_AGENT))
            .setAllowCrossProtocolRedirects(true)

        const val ACTION_SET_LOUDNESS_NORM = "flyplayer.SET_LOUDNESS_NORM"
        const val EXTRA_LOUDNESS_ENABLED = "enabled"
        const val PREFS_NAME = "flyplayer"
        const val PREF_LOUDNESS_NORM = "loudness_norm"
        const val LOUDNESS_TARGET_GAIN_MB = 600

        const val MIN_BUFFER_MS = 15_000
        const val MAX_BUFFER_MS = 30_000
        const val BUFFER_FOR_PLAYBACK_MS = 500
        const val BUFFER_FOR_PLAYBACK_AFTER_REBUFFER_MS = 1_000

        @OptIn(UnstableApi::class)
        fun buildLoadControl(): DefaultLoadControl =
            DefaultLoadControl.Builder()
                .setBufferDurationsMs(
                    MIN_BUFFER_MS,
                    MAX_BUFFER_MS,
                    BUFFER_FOR_PLAYBACK_MS,
                    BUFFER_FOR_PLAYBACK_AFTER_REBUFFER_MS,
                )
                .build()
    }
}
