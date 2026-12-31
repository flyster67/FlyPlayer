package com.flyster67.flyplayer

import com.flyster67.flyplayer.data.ImportText
import com.flyster67.flyplayer.data.MAX_PLAYLIST_IMPORT_TRACKS
import com.flyster67.flyplayer.data.Online
import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config
import java.util.concurrent.CancellationException

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [34])
class PlaylistUrlImportUnitTest {
    @Test
    fun detectsYouTubePlaylistsAndNormalizesListParameter() {
        listOf(
            "https://youtube.com/playlist?list=PL_ab-12",
            "https://www.youtube.com/playlist?list=PL_ab-12",
            "https://m.youtube.com/playlist?list=PL_ab-12",
            "https://music.youtube.com/playlist?list=PL_ab-12",
            "https://youtu.be/video?list=PL_ab-12",
            "https://youtube.com/watch?v=video&list=PL_ab-12",
            "https://www.youtube.com/watch?v=video&list=PL_ab%2D12",
            "https://m.youtube.com/watch?v=video&list=PL_ab-12",
        ).forEach { url -> assertEquals(ImportText.YouTubePlaylist("PL_ab-12"), ImportText.classify(url)) }
        assertEquals(ImportText.YouTubePlaylist("PL_ab-12"), ImportText.classify("Listen: https://youtube.com/playlist?list=PL_ab-12"))
        listOf(
            "https://youtube.com/watch?v=video",
            "https://youtube.com/playlist?list=",
            "https://youtube.com/playlist?list=bad%20id",
            "https://youtube.com.evil.test/playlist?list=PL123",
        ).forEach { assertEquals(ImportText.Url(it), ImportText.classify(it)) }
    }

    @Test
    fun detectsSoundCloudSetsButNotTracksOrLookalikeHosts() {
        listOf(
            "https://soundcloud.com/user/sets/slug",
            "https://www.soundcloud.com/user/sets/slug/",
            "https://m.soundcloud.com/user/sets/slug",
            "https://on.soundcloud.com/token",
        ).forEach { assertEquals(ImportText.SoundCloudSet(it), ImportText.classify(it)) }
        listOf("https://soundcloud.com/user/song", "https://soundcloud.com.evil.test/user/sets/slug")
            .forEach { assertEquals(ImportText.Url(it), ImportText.classify(it)) }
    }

    @Test
    fun preservesExistingImportFormatsAndPriority() {
        assertEquals(ImportText.ShareCodeText("GP1:abc123"), ImportText.classify("GP1:abc123 https://youtube.com/playlist?list=PL123"))
        val first = "https://youtube.com/playlist?list=PL123"
        val second = "https://soundcloud.com/user/sets/set"
        assertEquals(ImportText.UrlList(listOf(first, second)), ImportText.classify("# links\n$first\n\n$second"))
        listOf("playlist", "album").forEach { kind ->
            assertTrue(ImportText.classify("https://open.spotify.com/$kind/37i9dQZF1DXcBWIGoYBM5M") is ImportText.Spotify)
        }
        val json = """{"name":"Shared","tracks":[{"title":"Song","source":"YouTube","url":"https://youtube.com/watch?v=abc"}]}"""
        val parsed = ImportText.classify("Embedded: $json") as ImportText.Json
        assertEquals("Shared", parsed.name)
        assertEquals(1, parsed.tracks.size)
        assertEquals(ImportText.Url("https://example.com/song"), ImportText.classify("https://example.com/song"))
    }

    private fun video(id: String, title: String = "Song $id"): JSONObject = JSONObject().put("playlistVideoRenderer",
        JSONObject().put("videoId", id).put("title", JSONObject().put("simpleText", title))
            .put("ownerText", JSONObject().put("runs", JSONArray().put(JSONObject().put("text", "Artist")))))

    private fun youtubePage(items: JSONArray, token: String? = null): String {
        if (token != null) items.put(JSONObject().put("continuationItemRenderer", JSONObject().put("continuationEndpoint",
            JSONObject().put("continuationCommand", JSONObject().put("token", token)))))
        return JSONObject().put("header", JSONObject().put("playlistHeaderRenderer",
            JSONObject().put("title", JSONObject().put("simpleText", "My playlist"))))
            .put("contents", items).toString()
    }

    @Test
    fun parsesYouTubeTitleTracksUnavailableAndContinuation() {
        val items = JSONArray().put(video("first"))
            .put(video("private", "[Private video]"))
            .put(video("deleted", "[Deleted video]"))
            .put(JSONObject().put("playlistVideoRenderer", JSONObject().put("title", JSONObject().put("simpleText", "Missing id"))))
        val unplayable = video("disabled")
        unplayable.getJSONObject("playlistVideoRenderer").put("isPlayable", false)
        items.put(unplayable)
        val page = Online.parseInnertubePlaylistPage(youtubePage(items, "NEXT"))
        assertEquals("My playlist", page.title)
        assertEquals(listOf("first"), page.tracks.map { it.id })
        assertEquals("Artist", page.tracks.single().artist)
        assertEquals(4, page.skippedCount)
        assertEquals("NEXT", page.continuationToken)
    }

    @Test
    fun parsesAlternateYouTubeTitlesAndMusicItems() {
        listOf(
            """{"metadata":{"playlistMetadataRenderer":{"title":"Alternate"}}}""",
            """{"microformat":{"microformatDataRenderer":{"title":"Alternate"}}}""",
            """{"header":{"pageHeaderRenderer":{"pageHeaderViewModel":{"title":{"dynamicTextViewModel":{"text":{"content":"Alternate"}}}}}}}""",
        ).forEach { assertEquals("Alternate", Online.parseInnertubePlaylistPage(it).title) }
        val page = Online.parseInnertubePlaylistPage("""{"contents":[{"musicResponsiveListItemRenderer":{
            "playlistItemData":{"videoId":"musicId"},"flexColumns":[
            {"musicResponsiveListItemFlexColumnRenderer":{"text":{"runs":[{"text":"Music song"}]}}},
            {"musicResponsiveListItemFlexColumnRenderer":{"text":{"runs":[{"text":"Music artist"}]}}}]
        }}]}""")
        assertEquals("musicId", page.tracks.single().id)
        assertEquals("Music song", page.tracks.single().title)
        assertEquals("Music artist", page.tracks.single().artist)
    }

    @Test
    fun paginatesYouTubeInOrderUpToFiveHundredTracks() {
        val calls = mutableListOf<String?>()
        val progress = mutableListOf<Int>()
        val result = Online.collectInnertubePlaylist("PL123", onProgress = progress::add) { token ->
            calls += token
            val start = if (token == null) 0 else 299 // overlapping continuation
            youtubePage(JSONArray().apply { repeat(300) { put(video("id${start + it}")) } }, "NEXT")
        }
        assertEquals(listOf(null, "NEXT"), calls)
        assertEquals(MAX_PLAYLIST_IMPORT_TRACKS, result.tracks.size)
        assertEquals("id499", result.tracks.last().id)
        assertEquals(listOf(300, 500), progress)
    }

    @Test
    fun stopsYouTubeAtExhaustionRepeatedTokensAndPageLimit() {
        var calls = 0
        val repeated = Online.collectInnertubePlaylist("PL123") {
            calls++
            youtubePage(JSONArray().put(video("id$calls")), "SAME")
        }
        assertEquals(2, calls)
        assertEquals(2, repeated.tracks.size)
        calls = 0
        Online.collectInnertubePlaylist("PL123") {
            calls++
            youtubePage(JSONArray().put(video("id$calls")), "TOKEN$calls")
        }
        assertEquals(10, calls)
        val exhausted = Online.collectInnertubePlaylist("PL123") { youtubePage(JSONArray().put(video("only"))) }
        assertEquals(1, exhausted.tracks.size)
        assertNull(Online.parseInnertubePlaylistPage(youtubePage(JSONArray())).continuationToken)
    }

    @Test
    fun rejectsYouTubeErrorsEmptyMissingAndCancellation() {
        listOf(
            """{"alerts":[{"alertRenderer":{"type":"ERROR","text":{"simpleText":"Private playlist"}}}]}""",
            """{"errorMessage":"Playlist missing"}""",
            """{"error":{"code":404}}""",
        ).forEach { json -> assertThrows(IllegalArgumentException::class.java) { Online.parseInnertubePlaylistPage(json) } }
        listOf("{}", youtubePage(JSONArray())).forEach { json ->
            assertThrows(IllegalArgumentException::class.java) { Online.collectInnertubePlaylist("PL123") { json } }
        }
        assertThrows(CancellationException::class.java) {
            Online.collectInnertubePlaylist("PL123", cancelled = { true }) { error("Must not request") }
        }
        var cancelled = false
        assertThrows(CancellationException::class.java) {
            Online.collectInnertubePlaylist("PL123", cancelled = { cancelled }) {
                cancelled = true
                youtubePage(JSONArray().put(video("one")))
            }
        }
    }

    private fun soundCloudTrack(id: Int): JSONObject = JSONObject().put("id", id).put("kind", "track")
        .put("title", "Song $id").put("permalink_url", "https://soundcloud.com/user/song-$id")
        .put("streamable", true).put("duration", 123000)
        .put("user", JSONObject().put("username", "Artist"))

    private fun soundCloudSet(items: JSONArray): JSONObject = JSONObject().put("kind", "playlist")
        .put("title", "My set").put("sharing", "public").put("tracks", items)

    @Test
    fun parsesSoundCloudSetAndHydratesStubsInOriginalOrder() {
        val json = soundCloudSet(JSONArray().put(JSONObject().put("id", 1)).put(soundCloudTrack(2))
            .put(JSONObject().put("id", 3).put("title", "Stub"))).toString()
        val initial = Online.parseSoundCloudSetJson(json)
        assertEquals("My set", initial.title)
        assertEquals(listOf("1", "3"), initial.stubIds)
        assertEquals(2, initial.skippedCount)
        val hydrated = Online.parseSoundCloudSetJson(json, linkedMapOf("3" to soundCloudTrack(3), "1" to soundCloudTrack(1)))
        assertEquals(listOf("Song 1", "Song 2", "Song 3"), hydrated.tracks.map { it.title })
        assertEquals(0, hydrated.skippedCount)
        assertTrue(hydrated.stubIds.isEmpty())
        assertEquals(123, hydrated.tracks.first().durationSec)
        assertEquals("Artist", hydrated.tracks.first().artist)
        val partial = Online.parseSoundCloudSetJson(json, mapOf("3" to soundCloudTrack(3)))
        assertEquals(listOf("Song 2", "Song 3"), partial.tracks.map { it.title })
        assertEquals(1, partial.skippedCount)
    }

    @Test
    fun hydrationCannotOverrideANonStreamableStub() {
        val items = JSONArray().put(JSONObject().put("id", 8).put("streamable", false))
        val page = Online.parseSoundCloudSetJson(soundCloudSet(items).toString(), mapOf("8" to soundCloudTrack(8)))
        assertEquals(1, page.skippedCount)
        assertTrue(page.tracks.isEmpty())
        assertTrue(page.stubIds.isEmpty())
    }

    @Test
    fun skipsSoundCloudUnavailableBlockedPrivateAndMalformedTracks() {
        val items = JSONArray().put(soundCloudTrack(1)).put(soundCloudTrack(2).put("policy", "BLOCK"))
            .put(soundCloudTrack(3).put("streamable", false)).put(soundCloudTrack(4).put("sharing", "private"))
            .put(soundCloudTrack(5).put("permalink_url", "")).put(soundCloudTrack(6).put("title", JSONObject.NULL))
            .put(JSONObject.NULL).put(JSONObject().put("id", 8))
        val page = Online.parseSoundCloudSetJson(soundCloudSet(items).toString())
        assertEquals(listOf("Song 1"), page.tracks.map { it.title })
        assertEquals(7, page.skippedCount)
        val missingHydration = Online.parseSoundCloudSetJson(soundCloudSet(items).toString(), mapOf("8" to JSONObject().put("id", 8)))
        assertEquals(7, missingHydration.skippedCount)
    }

    @Test
    fun capsSoundCloudTracksAndStubRequestsAtFiveHundred() {
        val full = JSONArray().apply { repeat(550) { put(soundCloudTrack(it)) } }
        val parsed = Online.parseSoundCloudSetJson(soundCloudSet(full).toString())
        assertEquals(500, parsed.tracks.size)
        assertEquals("Song 499", parsed.tracks.last().title)
        assertEquals(0, parsed.skippedCount)
        val stubs = JSONArray().apply { repeat(550) { put(JSONObject().put("id", it)) } }
        val stubPage = Online.parseSoundCloudSetJson(soundCloudSet(stubs).toString())
        assertEquals(500, stubPage.stubIds.size)
        assertFalse(stubPage.stubIds.contains("500"))
    }

    @Test
    fun rejectsPrivateAndInvalidSoundCloudSets() {
        listOf(
            "{}", """{"kind":"track"}""", """{"kind":"playlist","title":"Missing tracks"}""",
            soundCloudSet(JSONArray()).put("sharing", "private").toString(),
            soundCloudSet(JSONArray()).put("title", JSONObject.NULL).toString(),
        ).forEach { json -> assertThrows(IllegalArgumentException::class.java) { Online.parseSoundCloudSetJson(json) } }
    }
}
