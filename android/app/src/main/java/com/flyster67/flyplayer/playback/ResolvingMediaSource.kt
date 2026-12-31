package com.flyster67.flyplayer.playback

import android.net.Uri
import androidx.media3.common.MediaItem
import com.flyster67.flyplayer.data.OfflineRegistry
import com.flyster67.flyplayer.data.OfflineStore
import androidx.media3.common.Timeline
import androidx.media3.common.util.UnstableApi
import androidx.media3.common.util.Util
import androidx.media3.datasource.TransferListener
import androidx.media3.exoplayer.source.CompositeMediaSource
import androidx.media3.exoplayer.source.MediaPeriod
import androidx.media3.exoplayer.source.MediaSource
import androidx.media3.exoplayer.upstream.Allocator
import com.flyster67.flyplayer.data.Online
import com.flyster67.flyplayer.data.ResolutionJob
import com.flyster67.flyplayer.data.ResolvedStream
import java.io.IOException
import java.util.concurrent.ArrayBlockingQueue
import java.util.concurrent.Future
import java.util.concurrent.RejectedExecutionException
import java.util.concurrent.ThreadPoolExecutor
import java.util.concurrent.TimeUnit

// Decide at lazy preparation, including re-prepare after Light Sleep.
internal fun directItem(item: MediaItem, store: OfflineStore?): MediaItem? {
    val uri = item.localConfiguration?.uri ?: return item
    val file = store?.lookupLocalFile(uri.toString())
    if (file != null) return item.buildUpon().setUri(Uri.fromFile(file)).setMimeType(null).build()
    return item.takeUnless { Online.needsResolving(uri) }
}

internal class StreamTag(val attempt: PlaybackAttempt)

// Attached to one playlist entry, including across ExoPlayer release/prepare after errors.
internal class PlaybackAttempt {
    @Volatile var resolvedPage: String? = null
        private set
    private var alternateTried = false
    @Synchronized fun claimAlternate(): Boolean {
        if (alternateTried) return false
        alternateTried = true
        return true
    }

    private var retries = 0
    private var client: Int? = null
    private var live: StreamTag? = null
    private var rejected = emptySet<Int>()

    @Synchronized fun options() = rejected to (retries > 0 && rejected.isEmpty())

    @Synchronized fun resolved(index: Int?, page: String? = null): StreamTag {
        resolvedPage = page
        client = index
        return StreamTag(this).also { live = it }
    }

    @Synchronized fun released() { live = null }

    @Synchronized fun audioAdvanced(tag: StreamTag) {
        if (live === tag) client?.let(Online::setLastWorkingYtClientIndex)
    }

    @Synchronized fun reject(): Boolean {
        live = null
        // One fallback attempt after the four direct clients, or a single retry for non-InnerTube.
        if (retries >= 4 || (client == null && retries > 0)) return false
        client?.let { rejected = rejected + it }
        client = null
        retries++
        return true
    }

    @Synchronized fun resetRetries() {
        resolvedPage = null
        alternateTried = false
        retries = 0
        rejected = emptySet()
    }
}

private val resolvers = ThreadPoolExecutor(
    3, 3, 30, TimeUnit.SECONDS, ArrayBlockingQueue(12),
    { runnable -> Thread(runnable, "stream-resolver").apply { isDaemon = true } },
).apply { allowCoreThreadTimeOut(true) }

/**
 * Resolves a page URL (e.g. soundcloud.com/...) to a stream only when ExoPlayer starts
 * buffering this item. With ExoPlayer's default lazy preparation, a 50-song queue costs one
 * lookup per song actually played, and the stream URL is fresh when playback starts.
 */
@UnstableApi
internal class ResolvingMediaSource(
    item: MediaItem,
    private val directSources: MediaSource.Factory,
    private val factory: (ResolvedStream) -> MediaSource.Factory,
) : CompositeMediaSource<Unit>() {
    private val attempt = PlaybackAttempt()
    private val mediaItem = item.buildUpon().setTag(StreamTag(attempt)).build()
    private val pageUrl = checkNotNull(item.localConfiguration).uri.toString()
    private var generation = 0L
    private var job: ResolutionJob? = null
    private var future: Future<*>? = null
    private var error: IOException? = null
    private var child: MediaSource? = null

    override fun getMediaItem(): MediaItem = mediaItem

    override fun prepareSourceInternal(mediaTransferListener: TransferListener?) {
        super.prepareSourceInternal(mediaTransferListener)
        val gen = ++generation
        directItem(mediaItem, OfflineRegistry.store)?.let { direct ->
            val source = directSources.createMediaSource(direct.buildUpon().setTag(null).build())
            child = source
            prepareChildSource(Unit, source)
            return
        }
        val handler = Util.createHandlerForCurrentLooper()
        val request = ResolutionJob().also { job = it }
        val (rejected, fallbackOnly) = attempt.options()
        try {
            future = resolvers.submit {
                var resolvedPage = attempt.resolvedPage ?: pageUrl
                val result = runCatching {
                    request.run {
                        try {
                            Online.resolveStream(resolvedPage, rejected, fallbackOnly)
                        } catch (failure: Exception) {
                            val unavailable = failure is org.schabi.newpipe.extractor.exceptions.ContentNotAvailableException ||
                                failure.message?.startsWith("No playable audio") == true
                            if (!unavailable || !attempt.claimAlternate()) throw failure
                            val metadata = mediaItem.mediaMetadata
                            resolvedPage = Online.alternateUpload(pageUrl, metadata.title?.toString().orEmpty(),
                                metadata.artist?.toString().orEmpty(), metadata.durationMs ?: 0L) ?: throw failure
                            Online.resolveStream(resolvedPage, rejected, fallbackOnly)
                        }
                    }
                }
                handler.post {
                    if (gen != generation) return@post
                    result.onSuccess { stream ->
                        val tag = attempt.resolved(stream.clientIndex, resolvedPage)
                        val resolved = Online.buildResolvedMediaItem(mediaItem, stream).buildUpon().setTag(tag).build()
                        val source = factory(stream).createMediaSource(resolved)
                        Online.cacheStream(resolvedPage, stream)
                        child = source
                        prepareChildSource(Unit, source)
                    }.onFailure { cause ->
                        error = cause as? IOException ?: IOException(cause.message ?: "Couldn't load stream", cause)
                    }
                }
            }
        } catch (e: RejectedExecutionException) {
            error = IOException("Stream resolver busy", e)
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
        generation++
        attempt.released()
        future?.cancel(true)
        future?.let { if (it is Runnable) resolvers.remove(it) }
        future = null
        job?.cancel()
        job = null
        child = null
        error = null
        super.releaseSourceInternal()
    }
}
