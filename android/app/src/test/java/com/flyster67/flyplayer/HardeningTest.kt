package com.flyster67.flyplayer

import android.app.Application
import android.content.ComponentName
import android.os.Looper
import androidx.test.core.app.ApplicationProvider
import com.flyster67.flyplayer.ui.PlayerViewModel
import android.os.SystemClock
import androidx.media3.common.MediaItem
import androidx.media3.common.Player
import com.flyster67.flyplayer.data.JamClient
import com.flyster67.flyplayer.data.JamEvent
import com.flyster67.flyplayer.data.JamInbox
import com.flyster67.flyplayer.data.JamPayload
import com.flyster67.flyplayer.data.SessionStore
import com.flyster67.flyplayer.data.SpotifyPort
import com.flyster67.flyplayer.data.UiSettings
import com.flyster67.flyplayer.data.UiSettingsStore
import com.flyster67.flyplayer.playback.PlaybackService
import com.flyster67.flyplayer.playback.SleepState
import com.flyster67.flyplayer.playback.SleepTimer
import com.flyster67.flyplayer.playback.perceptualVolumeGain
import com.flyster67.flyplayer.ui.SleepTimerOption
import com.flyster67.flyplayer.ui.shouldPause
import java.lang.reflect.Proxy
import java.net.InetAddress
import java.net.ServerSocket
import java.util.concurrent.TimeUnit
import kotlinx.coroutines.flow.MutableStateFlow
import org.robolectric.Shadows.shadowOf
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

    @Test fun viewModelPublishesOnlyCommittedEditsAndContinuesAfterFailure() {
        val app = ApplicationProvider.getApplicationContext<Application>()
        shadowOf(app).declareComponentUnbindable(ComponentName(app, PlaybackService::class.java))
        val file = File(app.filesDir, "playlists.json")
        file.writeText("broken")
        val vm = PlayerViewModel(app)
        fun await(condition: () -> Boolean) {
            val until = System.nanoTime() + TimeUnit.SECONDS.toNanos(5)
            while (!condition() && System.nanoTime() < until) {
                shadowOf(Looper.getMainLooper()).idle()
                Thread.sleep(5)
            }
            assertTrue(condition())
        }
        vm.createPlaylist("unsafe")
        await { vm.saveError?.contains("playlists.json") == true }
        assertTrue(vm.playlists.isEmpty())
        assertEquals("broken", file.readText())
        vm.dismissSaveError()
        val first = Track.local("file:///one", "One", "Band", 180, 0)
        val second = first.copy(id = "file:///two")
        vm.toggleFavorite(first)
        vm.toggleFavorite(second)
        await { vm.favorites.size == 2 }
        val blocked = File(app.filesDir, "favorites.json.new")
        assertTrue(blocked.mkdir())
        vm.toggleFavorite(first)
        await { vm.saveError != null }
        assertEquals(listOf(first, second), vm.favorites.toList())
        assertTrue(blocked.delete())
        vm.toggleFavorite(first)
        await { vm.favorites.size == 1 }
        assertEquals(second, vm.favorites.single())
    }

    @Test fun failedStartWriteReturnsFailureAndAllowsRetry() {
        val blocked = folder.newFile("blocked")
        val library = LibraryStore(blocked)
        val track = Track.local("file:///song", "Song", "Band", 180, 0)
        val settings = UiSettingsStore(File(blocked, "settings.json"))
        val session = SessionStore(File(blocked, "session.json"))
        assertTrue(library.savePlaylists(emptyList()).isFailure)
        assertTrue(library.saveFavorites(listOf(track)).isFailure)
        assertTrue(library.saveRecents(listOf(track)).isFailure)
        assertTrue(settings.save(UiSettings()).isFailure)
        assertTrue(session.save(track, 42.0).isFailure)
        assertTrue(blocked.delete() && blocked.mkdir())
        assertTrue(session.save(track, 42.0).isSuccess)
        assertEquals(42.0, session.load()!!.positionSec, 0.0)
        val file = File(blocked, "session.json")
        val before = file.readBytes()
        assertTrue(File(blocked, "session.json.new").mkdir())
        assertTrue(session.save(track, 62.0).isFailure)
        assertArrayEquals(before, file.readBytes())
    }

    @Test fun completeHlsBeatsBothKindsOfProgressivePreview() {
        val data = """{"media":{"transcodings":[
            {"url":"https://sc/preview/abc","format":{"protocol":"progressive","mime_type":"audio/mpeg"}},
            {"url":"https://sc/clip","snipped":true,"format":{"protocol":"progressive"}},
            {"url":"https://sc/full","format":{"protocol":"hls"}}
        ]}}"""
        assertEquals("https://sc/full", Online.selectSoundCloudTranscoding(data)?.url)
    }

    @Test fun alternateUsesOriginalDurationArtistAndRetryBudget() {
        val original = Track.local("file:///song", "One Two Three", "Band", 180, 0)
        val item = original.toMediaItem()
        val target = SpotifyPort.SpotifyTrack(original.title, original.artist, item.mediaMetadata.durationMs!!)
        assertEquals(180_000L, target.durationMs)
        assertNull(Online.alternateScore(target, original.copy(durationSec = 30)))
        assertNull(Online.alternateScore(target, original.copy(durationSec = 0)))
        assertNull(Online.alternateScore(target, original.copy(artist = "Other Bandits")))
        assertNull(Online.alternateScore(target.copy(artist = "One"), original.copy(artist = "Other")))
        assertNotNull(Online.alternateScore(target, original.copy(artist = "Uploader", title = "Band - One Two Three")))
        assertNotNull(Online.alternateScore(target, original.copy(artist = "Band - Topic")))
        val attempt = PlaybackAttempt()
        attempt.resolved(1, "original")
        assertTrue(attempt.reject())
        assertTrue(attempt.claimAlternate())
        attempt.resolved(2, "alternate")
        attempt.released()
        assertTrue(attempt.reject())
        assertEquals("alternate", attempt.resolvedPage)
        assertEquals(setOf(1, 2), attempt.options().first)
        assertFalse(attempt.claimAlternate())
        attempt.resetRetries()
        assertNull(attempt.resolvedPage)
    }

    @Test fun streamHeadersReachTheHttpConnection() {
        val pool = Executors.newSingleThreadExecutor()
        try {
            ServerSocket(0, 1, InetAddress.getByName("127.0.0.1")).use { server ->
                server.soTimeout = 5000
                val factory = PlaybackService.streamHttpFactory()
                for (client in Online.innertubePlayerClients()) {
                    val userAgent = pool.submit<String> {
                        server.accept().use { socket ->
                            socket.soTimeout = 5000
                            val headers = socket.getInputStream().bufferedReader().lineSequence().takeWhile { it.isNotEmpty() }.toList()
                            socket.getOutputStream().write("HTTP/1.1 200 OK\r\nContent-Length: 1\r\nConnection: close\r\n\r\nx".toByteArray())
                            headers.single { it.startsWith("User-Agent:", true) }.substringAfter(":").trim()
                        }
                    }
                    val url = "https://a.googlevideo.com/videoplayback"
                    val request = YouTubeRequests(ResolvedStream(url, client.userAgent, null, true))
                        .resolveDataSpec(DataSpec.Builder().setUri(url).build())
                    val source = factory.createDataSource()
                    try {
                        source.open(request.buildUpon().setUri("http://127.0.0.1:" + server.localPort).build())
                        assertEquals(client.userAgent, userAgent.get(5, TimeUnit.SECONDS))
                    } finally { source.close() }
                }
            }
        } finally { pool.shutdownNow() }
    }

    @Test fun jamBacklogDeliversLatestFrameAndRejectsOldRooms() {
        val client = JamClient()
        val queue = mutableListOf<() -> Unit>()
        val received = mutableListOf<String>()
        val inbox = JamInbox({ queue.add(it) }) { source, event ->
            if (client.isCurrent(source) && event is JamEvent.State) received += event.payload.title
        }
        client.host("", inbox)
        fun frame(title: String, time: Long = 2L) = JamEvent.State(JamPayload("", title, "", "", true, 0.0, time, ""))
        inbox(frame("first"))
        inbox(frame("last"))
        inbox(frame("late older update", 1L))
        assertEquals(3, queue.size) // Connected, Status and one coalesced playback update.
        queue.forEach { it() }
        queue.clear()
        inbox(frame("stale"))
        client.leave()
        queue.forEach { it() }
        assertEquals(listOf("last"), received)
    }

    private var volume = 0.8f
    private var ready = true
    private var playback = Player.STATE_BUFFERING
    private fun player() = Proxy.newProxyInstance(Player::class.java.classLoader, arrayOf(Player::class.java)) { _, method, args ->
        when (method.name) {
            "getVolume" -> volume
            "setVolume" -> { volume = args[0] as Float; null }
            "getPlayWhenReady" -> ready
            "pause" -> { ready = false; null }
            "getCurrentMediaItem" -> MediaItem.EMPTY
            "getPlaybackState" -> playback
            else -> error(method.name)
        }
    } as Player

    @Test fun bufferingPauseFollowsPlayIntentUntilEnded() {
        val player = player()
        assertTrue(player.shouldPause())
        player.pause()
        assertFalse(player.shouldPause())
        ready = true
        playback = Player.STATE_ENDED
        assertFalse(player.shouldPause())
    }

    @Test fun sleepCancellationRestoresVolumeAndRemovesDeadline() {
        val state = MutableStateFlow(SleepState())
        val timer = SleepTimer(player(), state)
        timer.set(SleepTimerOption.Min15)
        val looper = shadowOf(Looper.getMainLooper())
        looper.idleFor(899, TimeUnit.SECONDS)
        timer.changeVolume(0.4f)
        timer.set(SleepTimerOption.Off)
        looper.idleFor(2, TimeUnit.SECONDS)
        assertEquals(perceptualVolumeGain(0.4f), volume, 0f)
        assertTrue(ready)
        assertEquals(SleepState(), state.value)
    }

    @Test fun monotonicExpiryFadesRestoresAndBlocksIdleRadio() {
        val state = MutableStateFlow(SleepState())
        val timer = SleepTimer(player(), state)
        timer.changeVolume(0.8f)
        val looper = shadowOf(Looper.getMainLooper())
        timer.set(SleepTimerOption.Min15)
        looper.idleFor(899, TimeUnit.SECONDS)
        assertTrue(volume > 0f && volume < perceptualVolumeGain(0.8f))
        playback = Player.STATE_ENDED
        ready = false
        looper.idleFor(1, TimeUnit.SECONDS)
        assertEquals(perceptualVolumeGain(0.8f), volume, 0f)
        assertEquals(1L, state.value.expirations)
        assertTrue(state.value.blocksRadio(SystemClock.elapsedRealtime()))
        ready = true
        timer.onPlayWhenReadyChanged(true)
        assertFalse(state.value.blocksRadio(SystemClock.elapsedRealtime()))
        timer.set(SleepTimerOption.EndOfTrack)
        timer.onTrackEnd()
        assertFalse(ready)
        assertEquals(2L, state.value.expirations)
    }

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
        assertTrue(LibraryStore(dir).savePlaylists(emptyList()).isFailure)
        library.loadPlaylists()
        assertTrue(library.saveFavorites(emptyList()).isFailure)
        val failure = library.savePlaylists(emptyList()).exceptionOrNull()
        assertTrue(failure?.message.orEmpty().contains("playlists.json"))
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
