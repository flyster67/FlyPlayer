package com.flyster67.flyplayer

import androidx.media3.common.MimeTypes
import androidx.media3.common.Player
import com.flyster67.flyplayer.data.Online
import com.flyster67.flyplayer.data.Track
import com.flyster67.flyplayer.playback.PlaybackService
import com.flyster67.flyplayer.ui.SPECULATIVE_PREWARM_LIMIT
import com.flyster67.flyplayer.ui.computeBufferingState
import com.flyster67.flyplayer.ui.runSpeculativePrewarm
import com.flyster67.flyplayer.ui.selectSpeculativePrewarmUrls
import org.json.JSONObject
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [34])
class ParityV140UnitTest {

    @Test
    fun innertubePlayerClientsOrderAndBodies() {
        val clients = Online.innertubePlayerClients()
        assertEquals(
            listOf("ANDROID_VR", "IOS", "VISIONOS", "WEB_EMBEDDED_PLAYER"),
            clients.map { it.clientName },
        )

        val vrBody = JSONObject(Online.buildInnertubePlayerBody(clients[0], "dQw4w9WgXcQ"))
        assertEquals("ANDROID_VR", vrBody.getJSONObject("context").getJSONObject("client").getString("clientName"))
        assertEquals("dQw4w9WgXcQ", vrBody.getString("videoId"))
        assertFalse(vrBody.getJSONObject("context").has("thirdParty"))

        val iosBody = JSONObject(Online.buildInnertubePlayerBody(clients[1], "dQw4w9WgXcQ"))
        assertEquals("IOS", iosBody.getJSONObject("context").getJSONObject("client").getString("clientName"))
        assertFalse(iosBody.getJSONObject("context").has("thirdParty"))

        val web = JSONObject(Online.buildInnertubePlayerBody(clients[3], "video")).getJSONObject("context")
        assertEquals("EMBED", web.getJSONObject("client").getString("clientScreen"))
        assertEquals("https://www.youtube.com/", web.getJSONObject("thirdParty").getString("embedUrl"))
    }

    @Test fun visionUsesAnonymousPageContext() {
        val client = Online.innertubePlayerClients()[2]
        val body = JSONObject(Online.buildInnertubePlayerBody(client, "nOpZj9AdAoQ"))
        assertTrue(body.getBoolean("contentCheckOk"))
        assertTrue(body.getBoolean("racyCheckOk"))
        val context = body.getJSONObject("context")
        assertFalse(context.has("thirdParty"))
        assertEquals("1.02", context.getJSONObject("client").getString("clientVersion"))
        assertEquals(client.userAgent, context.getJSONObject("client").getString("userAgent"))
        assertEquals("abc%3D", Online.watchVisitor("""cfg({"VISITOR_DATA":"abc%3D"})"""))
        assertEquals(null, Online.watchVisitor("""{"VISITOR_DATA":"a\nb"}"""))
    }

    @Test
    fun soundCloudTrackUrlValidation() {
        assertTrue(Online.isSoundCloudTrackUrl("https://soundcloud.com/artist/song-name"))
        assertTrue(Online.isSoundCloudTrackUrl("https://www.soundcloud.com/artist/song-name/"))
        assertTrue(Online.isSoundCloudTrackUrl("https://m.soundcloud.com/artist/song-name?in=artist/sets/mix"))

        assertFalse(Online.isSoundCloudTrackUrl("https://soundcloud.com/artist/sets/my-playlist"))
        assertFalse(Online.isSoundCloudTrackUrl("https://soundcloud.com/artist/sets"))
        assertFalse(Online.isSoundCloudTrackUrl("https://soundcloud.com/artist/likes"))
        assertFalse(Online.isSoundCloudTrackUrl("https://soundcloud.com/artist/reposts"))
        assertFalse(Online.isSoundCloudTrackUrl("https://soundcloud.com/search"))
        assertFalse(Online.isSoundCloudTrackUrl("https://soundcloud.com/search/tracks"))
        assertFalse(Online.isSoundCloudTrackUrl("https://soundcloud.com/artist"))
        assertFalse(Online.isSoundCloudTrackUrl("https://on.soundcloud.com/abcde"))
        assertFalse(Online.isSoundCloudTrackUrl("https://api-v2.soundcloud.com/tracks/12345"))
        assertFalse(Online.isSoundCloudTrackUrl("https://www.youtube.com/watch?v=dQw4w9WgXcQ"))
        assertFalse(Online.isSoundCloudTrackUrl(""))
    }

    @Test
    fun soundCloudScriptAndClientIdParsing() {
        val html = """
            <html>
              <script src="https://a-v2.sndcdn.com/assets/0-first.js"></script>
              <script src="https://other.example.com/assets/ignored.js"></script>
              <script src="https://a-v2.sndcdn.com/assets/1-second.js"></script>
              <script src='https://a-v2.sndcdn.com/assets/2-third.js?v=1'></script>
              <script src="https://a-v2.sndcdn.com/assets/2-third.js?v=1"></script>
              <script src="https://a-v2.sndcdn.com/assets/3-fourth.js"></script>
              <script src="https://a-v2.sndcdn.com/assets/4-fifth.js"></script>
              <script src="http://a-v2.sndcdn.com/assets/insecure.js"></script>
              <script src="https://a-v2.sndcdn.com/assets/notjs.css"></script>
            </html>
        """.trimIndent()
        val scripts = Online.extractSoundCloudScriptUrls(html)
        assertEquals(4, scripts.size)
        assertEquals(
            listOf(
                "https://a-v2.sndcdn.com/assets/1-second.js",
                "https://a-v2.sndcdn.com/assets/2-third.js?v=1",
                "https://a-v2.sndcdn.com/assets/3-fourth.js",
                "https://a-v2.sndcdn.com/assets/4-fifth.js",
            ),
            scripts,
        )

        val validId = "a1B2c3D4e5F6g7H8i9J0k1L2m3N4o5P6"
        assertEquals(validId, Online.extractSoundCloudClientId("""var x={client_id:"$validId"};"""))
        assertEquals(validId, Online.extractSoundCloudClientId("""const c = { client_id: '$validId' }"""))
        assertEquals(validId, Online.extractSoundCloudClientId("""url + "?client_id=$validId&foo=1""""))
        assertNull(Online.extractSoundCloudClientId("""client_id:"short""""))
        assertNull(Online.extractSoundCloudClientId("no client id here"))
    }

    @Test
    fun soundCloudTranscodingAndStreamUrlParsing() {
        val progressiveAndHls = """
            {
              "duration": 215400,
              "media": {
                "transcodings": [
                  {
                    "url": "https://api-v2.soundcloud.com/media/sc/hls-ogg",
                    "format": { "protocol": "hls", "mime_type": "audio/ogg; codecs=\"opus\"" }
                  },
                  {
                    "url": "https://api-v2.soundcloud.com/media/sc/hls-mp3",
                    "format": { "protocol": "hls", "mime_type": "audio/mpeg" }
                  },
                  {
                    "url": "https://api-v2.soundcloud.com/media/sc/prog-mp3",
                    "format": { "protocol": "progressive", "mime_type": "audio/mpeg" }
                  }
                ]
              }
            }
        """.trimIndent()
        val chosen = Online.selectSoundCloudTranscoding(progressiveAndHls)
        assertNotNull(chosen)
        assertEquals("https://api-v2.soundcloud.com/media/sc/prog-mp3", chosen!!.url)
        assertFalse(chosen.isHls)
        assertEquals("audio/mpeg", chosen.mimeType)
        assertEquals(215, chosen.durationSec)

        val hlsOnly = """
            {
              "full_duration": 180000,
              "media": {
                "transcodings": [
                  {
                    "url": "https://api-v2.soundcloud.com/media/sc/hls-ogg",
                    "format": { "protocol": "hls", "mime_type": "audio/ogg; codecs=\"opus\"" }
                  },
                  {
                    "url": "https://api-v2.soundcloud.com/media/sc/hls-mp3",
                    "format": { "protocol": "hls", "mime_type": "audio/mpeg" }
                  }
                ]
              }
            }
        """.trimIndent()
        val hlsChosen = Online.selectSoundCloudTranscoding(hlsOnly)
        assertNotNull(hlsChosen)
        assertEquals("https://api-v2.soundcloud.com/media/sc/hls-mp3", hlsChosen!!.url)
        assertTrue(hlsChosen.isHls)
        assertEquals(MimeTypes.APPLICATION_M3U8, hlsChosen.mimeType)
        assertEquals(180, hlsChosen.durationSec)

        assertNull(Online.selectSoundCloudTranscoding("""{"media":{"transcodings":[]}}"""))

        assertEquals(
            "https://cf-media.sndcdn.com/stream.mp3",
            Online.parseSoundCloudStreamUrlJson("""{"url":"  https://cf-media.sndcdn.com/stream.mp3  "}"""),
        )
        assertNull(Online.parseSoundCloudStreamUrlJson("""{"url":""}"""))
        assertNull(Online.parseSoundCloudStreamUrlJson("""{"error":"nope"}"""))
    }

    @Test
    fun speculativePrewarmCapGenerationGuardAndFastOnlySkip() {
        assertEquals(5, SPECULATIVE_PREWARM_LIMIT)
        val local = Track.local("content://local/1", "Local", "Artist", 120, 10L)
        val r1 = Track("1", "One", "A", "https://www.youtube.com/watch?v=11111111111", "", 120, Track.SOURCE_YOUTUBE)
        val r1Dup = r1.copy(id = "1b")
        val r2 = Track("2", "Two", "A", "https://soundcloud.com/u/two", "", 120, Track.SOURCE_SOUNDCLOUD)
        val r3 = Track("3", "Three", "A", "https://www.youtube.com/watch?v=33333333333", "", 120, Track.SOURCE_YOUTUBE)
        val r4 = Track("4", "Four", "A", "https://www.youtube.com/watch?v=44444444444", "", 120, Track.SOURCE_YOUTUBE)
        val r5 = Track("5", "Five", "A", "https://www.youtube.com/watch?v=55555555555", "", 120, Track.SOURCE_YOUTUBE)
        val r6 = Track("6", "Six", "A", "https://www.youtube.com/watch?v=66666666666", "", 120, Track.SOURCE_YOUTUBE)
        val blank = Track("7", "Blank", "A", "", "", 120, Track.SOURCE_YOUTUBE)

        val selected = selectSpeculativePrewarmUrls(listOf(local, blank, r1, r1Dup, r2, r3, r4, r5, r6))
        assertEquals(listOf(r1.url, r2.url, r3.url, r4.url, r5.url), selected)

        var gen = 1L
        val seen = mutableListOf<String>()
        val count = runSpeculativePrewarm(
            urls = selected,
            expectedGeneration = 1L,
            currentGeneration = { gen },
            prewarmOne = { url ->
                seen += url
                gen = 2L // Simulate a new search cancelling the old batch after the first item.
                true
            },
        )
        assertEquals(1, count)
        assertEquals(listOf(r1.url), seen)

        val skippedCount = runSpeculativePrewarm(
            urls = selected,
            expectedGeneration = 1L,
            currentGeneration = { 99L },
            prewarmOne = { error("should not run when generation is stale") },
        )
        assertEquals(0, skippedCount)

        // Unsupported URL returns false immediately without hitting NewPipeExtractor.
        assertFalse(Online.prewarmFastOnly("https://example.com/not-supported"))
    }

    @Test
    fun exoPlayerLoadControlConstantsAndInvariant() {
        assertEquals(500, PlaybackService.BUFFER_FOR_PLAYBACK_MS)
        assertEquals(1_000, PlaybackService.BUFFER_FOR_PLAYBACK_AFTER_REBUFFER_MS)
        assertEquals(15_000, PlaybackService.MIN_BUFFER_MS)
        assertEquals(30_000, PlaybackService.MAX_BUFFER_MS)
        assertTrue(PlaybackService.MAX_BUFFER_MS >= PlaybackService.MIN_BUFFER_MS)
        assertTrue(PlaybackService.MIN_BUFFER_MS >= PlaybackService.BUFFER_FOR_PLAYBACK_AFTER_REBUFFER_MS)
        assertTrue(PlaybackService.BUFFER_FOR_PLAYBACK_AFTER_REBUFFER_MS >= PlaybackService.BUFFER_FOR_PLAYBACK_MS)
        assertNotNull(PlaybackService.buildLoadControl())
    }

    @Test
    fun bufferingStateTransitions() {
        val bufferingRemote = computeBufferingState(
            currentId = "yt1",
            currentTitle = "Song",
            playbackState = Player.STATE_BUFFERING,
            isPlaying = false,
            pendingTrackId = "yt1",
            isLocal = false,
        )
        assertTrue(bufferingRemote.isBuffering)
        assertEquals("yt1", bufferingRemote.pendingTrackId)
        assertEquals("Buffering: Song", bufferingRemote.statusText)

        val bufferingLocal = computeBufferingState(
            currentId = "loc1",
            currentTitle = "Local",
            playbackState = Player.STATE_BUFFERING,
            isPlaying = false,
            pendingTrackId = null,
            isLocal = true,
        )
        assertFalse(bufferingLocal.isBuffering)
        assertNull(bufferingLocal.statusText)

        val readyPlaying = computeBufferingState(
            currentId = "yt1",
            currentTitle = "Song",
            playbackState = Player.STATE_READY,
            isPlaying = true,
            pendingTrackId = "yt1",
        )
        assertFalse(readyPlaying.isBuffering)
        assertNull(readyPlaying.pendingTrackId)
        assertEquals("Playing: Song", readyPlaying.statusText)

        val readyPaused = computeBufferingState(
            currentId = "yt1",
            currentTitle = "Song",
            playbackState = Player.STATE_READY,
            isPlaying = false,
            pendingTrackId = "yt1",
            playWhenReady = false,
        )
        assertFalse(readyPaused.isBuffering)
        assertNull(readyPaused.pendingTrackId)
        assertEquals("Paused: Song", readyPaused.statusText)

        val bufferingPaused = computeBufferingState(
            currentId = "yt1",
            currentTitle = "Song",
            playbackState = Player.STATE_BUFFERING,
            isPlaying = false,
            pendingTrackId = "yt1",
            playWhenReady = false,
        )
        assertFalse(bufferingPaused.isBuffering)
        assertNull(bufferingPaused.pendingTrackId)
        assertEquals("Paused: Song", bufferingPaused.statusText)

        val ended = computeBufferingState("yt1", "Song", Player.STATE_ENDED, false, "yt1")
        assertFalse(ended.isBuffering)
        assertNull(ended.pendingTrackId)
        assertNull(ended.statusText)

        val idle = computeBufferingState("yt1", "Song", Player.STATE_IDLE, false, "yt1")
        assertFalse(idle.isBuffering)
        assertNull(idle.pendingTrackId)
        assertNull(idle.statusText)

        val errored = computeBufferingState("yt1", "Song", Player.STATE_BUFFERING, false, "yt1", hasError = true)
        assertFalse(errored.isBuffering)
        assertNull(errored.pendingTrackId)
        assertNull(errored.statusText)
    }
}
