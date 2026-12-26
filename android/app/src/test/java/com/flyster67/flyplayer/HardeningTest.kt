package com.flyster67.flyplayer

import androidx.media3.common.util.UnstableApi
import androidx.media3.datasource.DataSpec
import com.flyster67.flyplayer.data.ActivePlayTracker
import com.flyster67.flyplayer.data.LibraryStore
import com.flyster67.flyplayer.data.LocalMetadataOverride
import com.flyster67.flyplayer.data.LocalMetadataStore
import com.flyster67.flyplayer.data.Online
import com.flyster67.flyplayer.data.ResolutionJob
import com.flyster67.flyplayer.data.ResolvedStream
import com.flyster67.flyplayer.data.Track
import com.flyster67.flyplayer.data.YouTubeRequests
import com.flyster67.flyplayer.playback.PlaybackAttempt
import java.io.File
import java.net.HttpURLConnection
import java.net.URL
import java.util.concurrent.Executors
import org.junit.Assert.*
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

@UnstableApi
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [34], manifest = Config.NONE)
class HardeningTest {
    @get:Rule val folder = TemporaryFolder()

    @Test fun alternateLookupIsLimitedToOnePerAttempt() {
        val attempt = PlaybackAttempt()
        assertTrue(attempt.claimAlternate())
        attempt.released()
        assertFalse(attempt.claimAlternate())
        attempt.resetRetries()
        assertTrue(attempt.claimAlternate())
    }

    @Test fun onlyProgressPromotesAndRetriesSurviveReleaseAndPlayback() {
        val attempt = PlaybackAttempt()
        Online.setLastWorkingYtClientIndex(0)
        try {
            val stale = attempt.resolved(3)
            assertEquals(0, Online.lastWorkingYtClientIndex())
            attempt.released()
            attempt.audioAdvanced(stale)
            assertEquals(0, Online.lastWorkingYtClientIndex())
            for (index in 3 downTo 0) {
                val tag = attempt.resolved(index)
                val before = Online.lastWorkingYtClientIndex()
                attempt.audioAdvanced(stale)
                assertEquals(before, Online.lastWorkingYtClientIndex())
                attempt.audioAdvanced(tag)
                assertEquals(index, Online.lastWorkingYtClientIndex())
                attempt.released()
                assertTrue(attempt.reject())
                assertEquals((index..3).toSet(), attempt.options().first)
            }
            attempt.resolved(null)
            assertFalse(attempt.reject())
            attempt.resetRetries()
            assertEquals(emptySet<Int>() to false, attempt.options())
        } finally {
            Online.setLastWorkingYtClientIndex(0)
        }
    }

    @Test fun signedExpiryAndHeadersRemainIndependent() {
        val url = "https://a.googlevideo.com/videoplayback"
        for (suffix in listOf("?expire=1120&x=1", "?x=2&expire=1120", "/expire/1120/file")) {
            assertEquals(1_000_000L, Online.effectiveExpiryMs(url + suffix, 2_000_000L))
        }
        assertEquals(90L, Online.effectiveExpiryMs("$url?expire=12x#&expire=1", 90))
        assertEquals(90L, Online.effectiveExpiryMs("$url?expire=9999999999", 90))
        val stream = ResolvedStream(url, "client", "https://www.youtube.com/", true)
        val requests = YouTubeRequests(stream)
        Online.cacheStream("page", stream)
        Online.invalidateStream("page")
        Online.cacheStream("page", stream.copy(userAgent = "other"))
        val spec = requests.resolveDataSpec(DataSpec.Builder().setUri(url).build())
        assertEquals("client", spec.httpRequestHeaders["User-Agent"])
        assertEquals(stream.referer, spec.httpRequestHeaders["Referer"])
        assertEquals(DataSpec.HTTP_METHOD_GET, spec.httpMethod)
        Online.invalidateStream("page")
    }

    @Test fun cancellationDisconnectsAndPreventsLaterRequests() {
        val job = ResolutionJob()
        var disconnected = false
        val connection = object : HttpURLConnection(URL("https://example.com")) {
            override fun disconnect() { disconnected = true }
            override fun usingProxy() = false
            override fun connect() = Unit
        }
        job.run {
            ResolutionJob.attach(connection)
            job.cancel()
            assertTrue(disconnected)
            assertTrue(runCatching { ResolutionJob.attach(connection) }.isFailure)
        }
    }

    @Test fun malformedFilesSurviveEdits() {
        val dir = folder.root
        val library = LibraryStore(dir)
        val favorites = File(dir, "favorites.json")
        val playlists = File(dir, "playlists.json")
        val badFavorites = """[{"id":"ok"},{}]"""
        val badPlaylists = """{"playlists":[{"name":"x","tracks":false}]}"""
        favorites.writeText(badFavorites)
        playlists.writeText(badPlaylists)
        library.loadFavorites()
        library.loadPlaylists()
        library.saveFavorites(emptyList())
        library.savePlaylists(emptyList())
        assertEquals(badFavorites, favorites.readText())
        assertEquals(badPlaylists, playlists.readText())
        favorites.writeText("""{"tracks":[{"id":"ok"}]}""")
        assertEquals("ok", library.loadFavorites().single().id)
        val metadata = LocalMetadataStore(dir)
        val overrides = File(dir, "local_metadata_overrides.json").apply { writeText("{}truncated") }
        assertTrue(runCatching { metadata.saveOverride("x", LocalMetadataOverride("", "", "")) }.isFailure)
        assertEquals("{}truncated", overrides.readText())
        val stats = File(dir, "stats.json")
        for (invalid in listOf("", "{", """{"total_plays":1,"tracks":false}""")) {
            stats.writeText(invalid)
            val tracker = ActivePlayTracker(stats)
            tracker.startTrack(Track.local("x", "t", "a", 2, 0))
            tracker.onPosition(0.0, true)
            tracker.onPosition(2.0, true)
            tracker.onFinished()
            assertEquals(invalid, stats.readText())
        }
    }

    @Test fun concurrentMetadataEditsAreSerializedAcrossStores() {
        val pool = Executors.newFixedThreadPool(3)
        try {
            (1..12).map { id -> pool.submit {
                LocalMetadataStore(folder.root).saveOverride("$id", LocalMetadataOverride("$id", "", ""))
            } }.forEach { it.get() }
            assertEquals(12, LocalMetadataStore(folder.root).loadAll().size)
        } finally {
            pool.shutdownNow()
        }
    }
}
