package com.flyster67.flyplayer

import androidx.media3.common.util.UnstableApi
import androidx.media3.datasource.DataSpec
import androidx.media3.datasource.DefaultHttpDataSource
import androidx.media3.datasource.ResolvingDataSource
import com.flyster67.flyplayer.data.Online
import com.flyster67.flyplayer.data.OnlineSource
import org.junit.Assert.assertTrue
import org.junit.Assume.assumeTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

/**
 * Hits the real services: search, resolve the first hit, read the first bytes of audio the way
 * PlaybackService does. Skipped unless -Dlive=true (CI must not depend on YouTube's mood).
 */
@UnstableApi
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [34])
class OnlineLiveTest {
    private fun check(source: OnlineSource) {
        assumeTrue(System.getProperty("live") == "true")
        val hits = Online.search(source, "daft punk around the world").tracks
        println("$source: ${hits.size} hits, first = ${hits.firstOrNull()?.let { "${it.artist} - ${it.title} ${it.url}" }}")
        assertTrue(hits.isNotEmpty())
        // SoundCloud Go+ tracks are subscriber-only: the app skips them, so does this check.
        val resolved = hits.take(5).firstNotNullOf { hit ->
            runCatching { Online.resolve(hit.toMediaItem()) }
                .onFailure { println("$source: skip ${hit.title}: ${it.message}") }
                .getOrNull()
        }
        val uri = resolved.localConfiguration!!.uri
        println("$source: stream ${resolved.localConfiguration!!.mimeType} ${uri.host}")
        val http = ResolvingDataSource.Factory(
            DefaultHttpDataSource.Factory().setUserAgent(Online.WEB_USER_AGENT).setAllowCrossProtocolRedirects(true),
            com.flyster67.flyplayer.data.YouTubeRequests,
        ).createDataSource()
        http.open(DataSpec.Builder().setUri(uri).setLength(4096).build())
        val buffer = ByteArray(4096)
        val read = http.read(buffer, 0, buffer.size)
        http.close()
        println("$source: read $read bytes OK")
        assertTrue(read > 0)
    }

    @Test
    fun spotifyEmbed() {
        assumeTrue(System.getProperty("live") == "true")
        val (name, tracks, _) = com.flyster67.flyplayer.data.SpotifyPort.fetch("https://open.spotify.com/playlist/37i9dQZF1DXcBWIGoYBM5M")
        println("Spotify playlist: '$name' ${tracks.size} tracks, first = ${tracks.firstOrNull()}")
        assertTrue(tracks.isNotEmpty())
        val (albumName, albumTracks, _) = com.flyster67.flyplayer.data.SpotifyPort.fetch("https://open.spotify.com/album/4LH4d3cOWNNsVw41Gqt2kv")
        println("Spotify album: '$albumName' ${albumTracks.size} tracks, first = ${albumTracks.firstOrNull()}")
        assertTrue(albumTracks.isNotEmpty())
    }

    @Test
    fun paginationLoadMore() {
        assumeTrue(System.getProperty("live") == "true")
        for (source in listOf(OnlineSource.YouTube, OnlineSource.SoundCloud)) {
            val p1 = Online.search(source, "lofi hip hop")
            assertTrue("$source p1 empty", p1.tracks.isNotEmpty())
            assertTrue("$source p1 hasMore false", p1.hasMore)
            val p2 = Online.loadMore(source, p1)
            val (merged, added) = Online.appendUniqueTracks(p1.tracks, p2.tracks)
            println("$source Load More: p1=${p1.tracks.size}, p2=${p2.tracks.size}, unique_added=$added, merged=${merged.size}")
            assertTrue("$source p2 returned 0 distinct tracks", added > 0)
        }
    }

    @Test fun youtube() = check(OnlineSource.YouTube)
    @Test fun soundcloud() = check(OnlineSource.SoundCloud)
}
