package com.flyster67.flyplayer.playback

import androidx.media3.common.MediaItem
import androidx.media3.common.Timeline
import androidx.media3.common.util.UnstableApi
import androidx.media3.common.util.Util
import androidx.media3.datasource.TransferListener
import androidx.media3.exoplayer.source.CompositeMediaSource
import androidx.media3.exoplayer.source.MediaPeriod
import androidx.media3.exoplayer.source.MediaSource
import androidx.media3.exoplayer.upstream.Allocator
import java.io.IOException
import kotlin.concurrent.thread

/**
 * Resolves a page URL (e.g. soundcloud.com/...) to a stream only when ExoPlayer starts
 * buffering this item. With ExoPlayer's default lazy preparation, a 50-song queue costs one
 * lookup per song actually played, and the stream URL is fresh when playback starts.
 */
@UnstableApi
class ResolvingMediaSource(
    private val mediaItem: MediaItem,
    private val factory: MediaSource.Factory,
    private val resolve: (MediaItem) -> MediaItem,
) : CompositeMediaSource<Unit>() {

    @Volatile
    private var released = false
    @Volatile
    private var generation = 0
    private var error: IOException? = null
    private var child: MediaSource? = null

    override fun getMediaItem(): MediaItem = mediaItem

    override fun prepareSourceInternal(mediaTransferListener: TransferListener?) {
        super.prepareSourceInternal(mediaTransferListener)
        released = false
        val gen = ++generation
        val handler = Util.createHandlerForCurrentLooper()
        // Network lookup must not run on the playback thread.
        thread(name = "stream-resolver", isDaemon = true) {
            val result = runCatching { resolve(mediaItem) }
            handler.post {
                if (released || gen != generation) {
                    return@post
                }
                result.onSuccess { resolved ->
                    val source = factory.createMediaSource(resolved)
                    child = source
                    prepareChildSource(Unit, source)
                }.onFailure { cause ->
                    // Surfaced via maybeThrowSourceInfoRefreshError so the service's skip logic sees it.
                    error = cause as? IOException ?: IOException(cause.message ?: "Couldn't load stream", cause)
                }
            }
        }
    }

    override fun maybeThrowSourceInfoRefreshError() {
        error?.let { throw it }
        super.maybeThrowSourceInfoRefreshError()
    }

    override fun onChildSourceInfoRefreshed(childSourceId: Unit, mediaSource: MediaSource, newTimeline: Timeline) {
        refreshSourceInfo(newTimeline)
    }

    override fun createPeriod(id: MediaSource.MediaPeriodId, allocator: Allocator, startPositionUs: Long): MediaPeriod =
        checkNotNull(child) { "createPeriod before the stream was resolved" }.createPeriod(id, allocator, startPositionUs)

    override fun releasePeriod(mediaPeriod: MediaPeriod) {
        child?.releasePeriod(mediaPeriod)
    }

    override fun releaseSourceInternal() {
        released = true
        generation++
        child = null
        error = null
        super.releaseSourceInternal()
    }
}
