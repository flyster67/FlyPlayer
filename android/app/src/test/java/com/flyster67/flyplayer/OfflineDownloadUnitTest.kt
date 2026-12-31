package com.flyster67.flyplayer

import androidx.media3.common.MediaItem
import com.flyster67.flyplayer.playback.directItem
import com.flyster67.flyplayer.data.OfflineDownloadManager
import com.flyster67.flyplayer.data.OfflineDownloadState
import com.flyster67.flyplayer.data.OfflineStore
import com.flyster67.flyplayer.data.Playlist
import com.flyster67.flyplayer.data.ResolvedStream
import com.flyster67.flyplayer.data.ResolutionJob
import com.flyster67.flyplayer.data.Track
import com.flyster67.flyplayer.data.offlineExtension
import com.flyster67.flyplayer.data.completeAudioResponse
import com.flyster67.flyplayer.data.stableTrackHash
import com.flyster67.flyplayer.data.trackKey
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.awaitCancellation
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeout
import org.json.JSONObject
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config
import java.io.File
import java.net.HttpURLConnection
import java.net.URL
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicInteger

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [34])
class OfflineDownloadUnitTest {
    @get:Rule val temporary = TemporaryFolder()

    private fun track(id: String) = Track(id, "Track $id", "Artist", "https://example.test/$id", "", 30, Track.SOURCE_YOUTUBE)
    private fun stream(url: String) = ResolvedStream(url, "Test Agent", null, true, "audio/mp4")

    private fun install(store: OfflineStore, playlist: String, track: Track): File {
        val part = File(store.offlineDir, "${stableTrackHash(trackKey(track))}.part")
        part.writeBytes(byteArrayOf(1, 2, 3, 4))
        store.install(playlist, trackKey(track), "m4a", part)
        return requireNotNull(store.lookupLocalFile(trackKey(track)))
    }

    private suspend fun OfflineDownloadManager.finished(id: String): OfflineDownloadState = withTimeout(10_000) {
        state.first { it.activePlaylistId == id && !it.isDownloading }
    }

    @Test
    fun canonicalIdentityAndStableFnvHashUseUtf8ByteLength() {
        assertEquals("cbf29ce484222325_0", stableTrackHash(""))
        assertEquals("a430d84680aabd0b_5", stableTrackHash("hello"))
        assertTrue(stableTrackHash("é").endsWith("_2"))
        assertEquals("https://example.test/a", trackKey(track("a").copy(url = " https://example.test/a ")))
        assertEquals("a", trackKey(track("a").copy(url = "   ")))
    }

    @Test
    fun blockedOfflinePathIsNonFatalAndDownloadReportsUnavailable() = runBlocking {
        val root = temporary.newFolder()
        val blocked = File(root, "offline").apply { writeText("not a directory") }
        val store = OfflineStore(root)
        assertFalse(store.isAvailable)
        assertNull(store.lookupLocalFile(track("a").url))
        assertEquals(0L, store.totalCacheBytes())
        assertEquals(0, store.cachedTrackCount())
        assertFalse(store.pin("A", track("a").url))
        val manager = OfflineDownloadManager(store, this,
            resolver = { error("Unavailable storage must not resolve streams") },
            downloader = { _, _, _ -> error("Unavailable storage must not download") })
        manager.download(Playlist("A", "A", listOf(track("a"))))
        val result = manager.finished("A")
        assertEquals(0, result.completed)
        assertEquals(1, result.failed)
        assertEquals("Offline storage is unavailable", result.lastMessage)
        assertEquals("not a directory", blocked.readText())
        assertFalse(OfflineStore(blocked).isAvailable)
    }

    @Test
    fun lazyLoadReconcilesOnlyUnreferencedAudioAndTemporaryFiles() {
        val root = temporary.newFolder()
        val store = OfflineStore(root)
        val track = track("a")
        val committed = install(store, "A", track)
        val orphans = listOf("m4a", "webm", "ogg", "opus", "mp3", "mp4", "MP3", "part", "tmp").map {
            File(store.offlineDir, "orphan.$it").apply { writeText("uncommitted") }
        }
        val unrelated = File(store.offlineDir, "keep.txt").apply { writeText("unrelated") }
        val directory = File(store.offlineDir, "keep.mp3").apply { mkdir() }
        val reloaded = OfflineStore(root)
        assertTrue(orphans.all { it.exists() })
        assertEquals(committed, reloaded.lookupLocalFile(track.url))
        assertTrue(reloaded.isAvailable)
        assertTrue(orphans.none { it.exists() })
        assertTrue(unrelated.isFile)
        assertTrue(directory.isDirectory)
        assertEquals(1, reloaded.cachedTrackCount())
    }

    @Test
    fun missingIndexRemovesUncommittedAudioOnFirstLookup() {
        val root = temporary.newFolder()
        val directory = File(root, "offline").apply { mkdir() }
        val orphan = File(directory, "${stableTrackHash(track("a").url)}.m4a").apply { writeText("audio") }
        val store = OfflineStore(root)
        assertTrue(orphan.exists())
        assertNull(store.lookupLocalFile(track("a").url))
        assertFalse(orphan.exists())
        assertTrue(store.isAvailable)
    }

    @Test
    fun refCountedDedupSurvivesReloadAndPruning() {
        val root = temporary.newFolder()
        var store = OfflineStore(root)
        val track = track("shared")
        val file = install(store, "A", track)
        assertTrue(store.pin("B", trackKey(track)))
        assertTrue(store.pin("B", trackKey(track)))
        assertEquals(1, store.cachedTrackCount())
        assertEquals(4L, store.totalCacheBytes())
        store = OfflineStore(root)
        store.removePlaylist("A")
        assertTrue(file.isFile)
        assertNotNull(store.lookupLocalFile(track.url))
        assertEquals(0, store.playlistOfflineStats(Playlist("A", "A", listOf(track))).cached)
        assertTrue(store.playlistOfflineStats(Playlist("B", "B", listOf(track))).isFullyOffline)
        store.removePlaylist("B")
        assertFalse(file.exists())
        assertEquals(0, store.cachedTrackCount())
        assertEquals(0L, store.totalCacheBytes())
        install(store, "A", track)
        store.pin("B", track.url)
        store.prunePlaylistTrack("A", track.url)
        assertNotNull(store.lookupLocalFile(track.url))
        store.prunePlaylistTrack("B", track.url)
        assertNull(store.lookupLocalFile(track.url))
    }

    @Test
    fun atomicIndexSchemaCorruptRecoveryAndStartupTempCleanup() {
        val root = temporary.newFolder()
        val store = OfflineStore(root)
        val track = track("a")
        install(store, "A", track)
        val index = File(store.offlineDir, "offline_index.json")
        val json = JSONObject(index.readText())
        assertEquals(1, json.getInt("version"))
        val entry = json.getJSONObject("entries").getJSONObject(track.url)
        assertEquals(stableTrackHash(track.url), entry.getString("hash"))
        assertEquals("${stableTrackHash(track.url)}.m4a", entry.getString("fileName"))
        assertEquals("m4a", entry.getString("ext"))
        assertEquals(4L, entry.getLong("sizeBytes"))
        assertEquals("A", entry.getJSONArray("playlists").getString(0))
        assertFalse(File(store.offlineDir, "offline_index.json.tmp").exists())
        for (invalid in listOf("{\"version\":1,\"entries\":", "not json", "{}", "{\"version\":2,\"entries\":{}}")) {
            index.writeText(invalid)
            val orphan = File(store.offlineDir, "${stableTrackHash(track.url)}.m4a").apply { writeText("orphan audio") }
            val part = File(store.offlineDir, "orphan.part").apply { writeText("unfinished") }
            val temp = File(store.offlineDir, "offline_index.json.tmp").apply { writeText("unfinished") }
            val recovered = OfflineStore(root)
            assertEquals(0, recovered.cachedTrackCount())
            assertNull(recovered.lookupLocalFile(track.url))
            assertFalse(part.exists())
            assertFalse(temp.exists())
            assertTrue(orphan.exists())
            assertTrue(runCatching { recovered.removePlaylist("A") }.isFailure)
            assertEquals(invalid, index.readText())
            recovered.clearAll()
            assertFalse(orphan.exists())
            assertEquals(0, JSONObject(index.readText()).getJSONObject("entries").length())
        }
    }

    @Test
    fun localFirstLookupRejectsMissingAndEmptyFilesAndStatsIgnoreLocalTracks() {
        val store = OfflineStore(temporary.newFolder())
        val track = track("a")
        assertNull(store.lookupLocalFile(track.url))
        val file = install(store, "A", track)
        assertEquals(file, store.lookupLocalFile(track.url))
        assertNull(store.lookupLocalFile("https://example.test/miss"))
        val playlist = Playlist("A", "A", listOf(track, track("b"), track.copy(source = "local"), track.copy(url = "file:///a"), track.copy(url = "content://a")))
        val stats = store.playlistOfflineStats(playlist)
        assertEquals(2, stats.total)
        assertEquals(1, stats.cached)
        assertTrue(stats.isPartiallyOffline)
        assertFalse(stats.isFullyOffline)
        assertTrue(store.playlistOfflineStats(playlist.copy(tracks = listOf(track))).isFullyOffline)
        file.writeBytes(byteArrayOf(1))
        assertNull(store.lookupLocalFile(track.url))
        assertEquals(0L, store.totalCacheBytes())
        assertNull(OfflineStore(store.offlineDir.parentFile!!).lookupLocalFile(track.url))
        file.writeBytes(byteArrayOf())
        assertNull(store.lookupLocalFile(track.url))
        file.delete()
        assertNull(store.lookupLocalFile(track.url))
        assertFalse(store.pin("B", track.url))
    }

    @Test
    fun queuedSuccessorRechecksCacheAtPrepareAndAfterClear() {
        val store = OfflineStore(temporary.newFolder())
        val track = track("a").copy(url = "https://music.youtube.com/watch?v=test")
        val queued = MediaItem.Builder().setUri(track.url).setMediaId(track.id).build()
        assertNull(directItem(queued, store))
        val file = install(store, "A", track)
        val local = directItem(queued, store)!!
        assertEquals(track.id, local.mediaId)
        assertEquals(file.path, local.localConfiguration!!.uri.path)
        store.clearAll()
        assertNull(directItem(queued, store))
        assertEquals(track.url, queued.localConfiguration!!.uri.toString())
    }

    @Test
    fun partialAndNonAudioResponsesCannotBeInstalled() {
        assertTrue(completeAudioResponse(200, null, "audio/mpeg"))
        assertFalse(completeAudioResponse(206, "bytes 0-2/9", "audio/mpeg"))
        assertFalse(completeAudioResponse(200, "bytes 0-2/9", "audio/mpeg"))
        for (mime in listOf("text/html", "application/json", "application/dash+xml", "application/x-mpegURL")) {
            assertFalse(completeAudioResponse(200, null, mime))
        }
    }

    @Test
    fun sequentialWorkerDedupSkipsNetworkAndClearAllDeletesFiles() = runBlocking {
        val store = OfflineStore(temporary.newFolder())
        val shared = track("shared")
        install(store, "A", shared)
        val resolved = mutableListOf<String>()
        val downloaded = mutableListOf<String>()
        val concurrent = AtomicInteger()
        val maximum = AtomicInteger()
        val manager = OfflineDownloadManager(store, this, resolver = {
            resolved += it
            stream(it)
        }, downloader = { stream, part, _ ->
            val active = concurrent.incrementAndGet()
            maximum.updateAndGet { maxOf(it, active) }
            try {
                downloaded += stream.url
                part.writeBytes(byteArrayOf(5, 6))
                delay(10)
            } finally {
                concurrent.decrementAndGet()
            }
        })
        val tracks = listOf(shared, track("b"), track("c"), shared.copy(source = "local"), shared.copy(url = "content://a"), shared.copy(url = "file:///a"))
        manager.download(Playlist("B", "B", tracks))
        val result = manager.finished("B")
        assertEquals(3, result.completed)
        assertEquals(3, result.total)
        assertEquals(0, result.failed)
        assertEquals(listOf(track("b").url, track("c").url), resolved)
        assertEquals(resolved, downloaded)
        assertEquals(1, maximum.get())
        store.removePlaylist("A")
        assertNotNull(store.lookupLocalFile(shared.url))
        manager.download(Playlist("C", "C", tracks))
        manager.finished("C")
        assertEquals(2, resolved.size)
        File(store.offlineDir, "orphan.part").writeText("partial")
        manager.editCache { store.clearAll() }
        assertEquals(0L, store.totalCacheBytes())
        assertEquals(0, store.cachedTrackCount())
        assertEquals(listOf("offline_index.json"), store.offlineDir.listFiles()!!.map { it.name })
    }

    @Test
    fun cancellationDisconnectsAndDeletesPartialFileBeforeReplacement() = runBlocking {
        val store = OfflineStore(temporary.newFolder())
        val started = CompletableDeferred<File>()
        val disconnected = AtomicInteger()
        val concurrent = AtomicInteger()
        val maximum = AtomicInteger()
        val manager = OfflineDownloadManager(store, this, resolver = ::stream, downloader = { stream, part, attach ->
            val active = concurrent.incrementAndGet()
            maximum.updateAndGet { maxOf(it, active) }
            try {
                part.writeText("partial")
                if (stream.url.endsWith("a")) {
                    attach(object : HttpURLConnection(URL(stream.url)) {
                        override fun disconnect() { disconnected.incrementAndGet() }
                        override fun connect() = Unit
                        override fun usingProxy() = false
                    })
                    started.complete(part)
                    awaitCancellation()
                }
            } finally {
                concurrent.decrementAndGet()
            }
        })
        manager.download(Playlist("A", "A", listOf(track("a"))))
        val part = withTimeout(10_000) { started.await() }
        assertTrue(part.isFile)
        manager.cancel()
        manager.finished("A")
        assertFalse(part.exists())
        assertTrue(disconnected.get() > 0)
        assertEquals(0, store.cachedTrackCount())
        manager.download(Playlist("B", "B", listOf(track("b"))))
        assertEquals(1, manager.finished("B").completed)
        assertEquals(1, maximum.get())
        assertFalse(store.offlineDir.listFiles()!!.any { it.extension == "part" })
    }

    @Test
    fun replacingDownloadWaitsForCancelledBlockingResolver() = runBlocking {
        val store = OfflineStore(temporary.newFolder())
        val started = CompletableDeferred<Unit>()
        val release = CountDownLatch(1)
        val secondCalls = AtomicInteger()
        val manager = OfflineDownloadManager(store, this, resolver = { url ->
            if (url.endsWith("a")) {
                started.complete(Unit)
                check(release.await(10, TimeUnit.SECONDS))
            } else secondCalls.incrementAndGet()
            stream(url)
        }, downloader = { _, part, _ -> part.writeText("complete") })
        try {
            manager.download(Playlist("A", "A", listOf(track("a"))))
            withTimeout(10_000) { started.await() }
            manager.download(Playlist("B", "B", listOf(track("b"))))
            delay(50)
            assertEquals(0, secondCalls.get())
            release.countDown()
            assertEquals(1, manager.finished("B").completed)
            assertEquals(1, secondCalls.get())
            assertNull(store.lookupLocalFile(track("a").url))
        } finally {
            release.countDown()
            manager.cancel()
        }
    }

    @Test
    fun cancellationDisconnectsBlockingResolutionAndAllowsNextDownload() = runBlocking {
        val store = OfflineStore(temporary.newFolder())
        val started = CompletableDeferred<Unit>()
        val released = CountDownLatch(1)
        val disconnected = AtomicInteger()
        val downloads = AtomicInteger()
        val manager = OfflineDownloadManager(store, this, resolver = { url ->
            if (url.endsWith("a")) {
                val connection = object : HttpURLConnection(URL(url)) {
                    override fun disconnect() {
                        disconnected.incrementAndGet()
                        released.countDown()
                    }
                    override fun connect() = Unit
                    override fun usingProxy() = false
                }
                try {
                    ResolutionJob.attach(connection)
                    started.complete(Unit)
                    check(released.await(10, TimeUnit.SECONDS))
                } finally {
                    ResolutionJob.detach(connection)
                }
            }
            stream(url)
        }, downloader = { _, part, _ ->
            downloads.incrementAndGet()
            part.writeText("audio")
        })
        try {
            manager.download(Playlist("A", "A", listOf(track("a"))))
            withTimeout(10_000) { started.await() }
            manager.cancel()
            assertTrue(disconnected.get() > 0)
            assertEquals("Offline download cancelled", manager.finished("A").lastMessage)
            assertEquals(0, downloads.get())
            assertNull(store.lookupLocalFile(track("a").url))
            manager.download(Playlist("B", "B", listOf(track("b"))))
            assertEquals(1, manager.finished("B").completed)
            assertEquals(1, downloads.get())
        } finally {
            released.countDown()
            manager.cancel()
        }
    }

    @Test
    fun failedTrackDoesNotPreventNextDownloadAndExtensionsAreSafe() = runBlocking {
        val store = OfflineStore(temporary.newFolder())
        val manager = OfflineDownloadManager(store, this, resolver = ::stream, downloader = { stream, part, _ ->
            part.writeText("partial")
            if (stream.url.endsWith("a")) error("Network failed")
        })
        manager.download(Playlist("A", "A", listOf(track("a"), track("b"))))
        val result = manager.finished("A")
        assertEquals(1, result.completed)
        assertEquals(1, result.failed)
        assertNull(store.lookupLocalFile(track("a").url))
        assertNotNull(store.lookupLocalFile(track("b").url))
        assertFalse(store.offlineDir.listFiles()!!.any { it.extension == "part" })
        assertEquals("webm", offlineExtension(stream("https://example.test/a").copy(mimeType = "audio/webm; codecs=opus")))
        assertEquals("opus", offlineExtension(stream("https://example.test/a.opus?q=1").copy(mimeType = null)))
        assertEquals("m4a", offlineExtension(stream("https://example.test/a.exe").copy(mimeType = null)))
    }
}
