package com.flyster67.flyplayer

import com.flyster67.flyplayer.data.DEFAULT_JAM_RELAY_URL
import com.flyster67.flyplayer.data.JAM_DRIFT_THRESHOLD_SECS
import com.flyster67.flyplayer.data.Jam
import com.flyster67.flyplayer.data.JamPayload
import com.flyster67.flyplayer.data.Lyrics
import com.flyster67.flyplayer.data.Online
import com.flyster67.flyplayer.data.SessionStore
import com.flyster67.flyplayer.data.Track
import com.flyster67.flyplayer.data.UiSettings
import com.flyster67.flyplayer.data.UiSettingsStore
import com.flyster67.flyplayer.ui.SLEEP_FADE_STEPS
import com.flyster67.flyplayer.ui.SleepTimerOption
import com.flyster67.flyplayer.ui.computeSleepFadeVolume
import com.flyster67.flyplayer.ui.extractYouTubeVideoIdForRadio
import com.flyster67.flyplayer.ui.formatSessionPosition
import com.flyster67.flyplayer.ui.formatSleepRemaining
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

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [34])
class ParityV160UnitTest {
    @get:Rule
    val tempFolder = TemporaryFolder()

    @Test
    fun jamCodeGenerationTopicAndInviteLink() {
        val code = Jam.generateRoomCode()
        assertTrue(code.startsWith("FPJAM-"))
        assertEquals(22, code.length)
        val suffix = code.removePrefix("FPJAM-")
        assertTrue(suffix.all { it in '0'..'9' || it in 'A'..'Z' })

        val topic = Jam.jamTopic(code)
        assertEquals("flyplayer-jam-${suffix.lowercase()}", topic)
        assertEquals("https://flyster67.github.io/FlyPlayer/jam#$code", Jam.jamInviteLink(code))
        assertEquals(code, Jam.parseJamCode(code))
    }

    @Test
    fun jamInviteParsingHandlesDeepLinksAndHttpsHashes() {
        assertEquals("FPJAM-ABCD1234EFGH5678", Jam.parseJamCode("fpjam-abcd1234efgh5678"))
        assertEquals("FPJAM-ABCD1234EFGH5678", Jam.parseJamCode("flyplayer://jam/abcd1234efgh5678"))
        assertEquals("FPJAM-ABCD1234EFGH5678", Jam.parseJamCode("flyplayer://jam/FPJAM-abcd1234efgh5678/"))
        assertEquals(
            "FPJAM-ABCD1234EFGH5678",
            Jam.parseJamCode("https://flyster67.github.io/FlyPlayer/jam#abcd1234efgh5678"),
        )
        assertEquals(
            "FPJAM-ABCD1234EFGH5678",
            Jam.parseJamCode("https://example.com/jam.html#FPJAM-abcd1234efgh5678"),
        )

        // Reject invalid lengths, chars, schemes, and paths
        assertNull(Jam.parseJamCode(""))
        assertNull(Jam.parseJamCode("FPJAM-SHORT"))
        assertNull(Jam.parseJamCode("FPJAM-" + "A".repeat(33)))
        assertNull(Jam.parseJamCode("FPJAM-ABCD!234"))
        assertNull(Jam.parseJamCode("flyplayer://other/ABCD1234"))
        assertNull(Jam.parseJamCode("flyplayer://jam/ABCD1234/extra"))
        assertNull(Jam.parseJamCode("https://example.com/notjam#ABCD1234"))
        assertNull(Jam.parseJamCode("https://example.com/jam"))

        assertEquals(DEFAULT_JAM_RELAY_URL, Jam.normalizeRelayUrl(""))
        assertEquals(DEFAULT_JAM_RELAY_URL, Jam.normalizeRelayUrl("   "))
        assertEquals(DEFAULT_JAM_RELAY_URL, Jam.normalizeRelayUrl("ftp://bad.host"))
        assertEquals(DEFAULT_JAM_RELAY_URL, Jam.normalizeRelayUrl("https://"))
        assertEquals(DEFAULT_JAM_RELAY_URL, Jam.normalizeRelayUrl("https://:8080"))
        assertEquals(DEFAULT_JAM_RELAY_URL, Jam.normalizeRelayUrl("https://[]"))
        assertEquals("https://relay.example.com", Jam.normalizeRelayUrl(" https://relay.example.com/// "))
    }

    @Test
    fun nontransferableJamTracksPublishAnEmptyPause() {
        for ((url, source) in listOf(
            "/private.mp3" to "Web", "file:///private.mp3" to "Web", "content://private" to "Web",
            "https://private" to "Local", "https://private" to "TikTok", "" to "",
        )) {
            val json = JamPayload(url, "private", "artist", source, false, 8.0, 1000L, "Host").toCompactJson()
            assertFalse(json.contains("private"))
            assertEquals(JamPayload("", "", "", "", true, 0.0, 1000L, "Host"), JamPayload.fromJson(json))
        }
    }

    @Test
    fun jamPayloadJsonRoundTripAndNtfyLineParsing() {
        val payload = JamPayload(
            trackUrl = "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            title = "Never Gonna Give You Up",
            artist = "Rick Astley",
            source = Track.SOURCE_YOUTUBE,
            paused = false,
            posSecs = 12.34,
            updatedAtMs = 1735148169000L,
            hostName = "Host",
        )
        val jsonStr = payload.toCompactJson()
        val obj = JSONObject(jsonStr)
        assertEquals(
            setOf("track_url", "title", "artist", "source", "paused", "pos_secs", "updated_at_ms", "host_name"),
            obj.keys().asSequence().toSet(),
        )
        val parsed = JamPayload.fromJson(jsonStr)
        assertNotNull(parsed)
        assertEquals(payload, parsed)

        assertNull(Jam.parseNtfyEventLine("""{"event":"open","topic":"flyplayer-jam-test"}"""))
        assertNull(Jam.parseNtfyEventLine("""{"event":"keepalive","topic":"flyplayer-jam-test"}"""))
        val ntfyMessage = JSONObject()
            .put("event", "message")
            .put("message", jsonStr)
            .toString()
        assertEquals(payload, Jam.parseNtfyEventLine(ntfyMessage))

        // Host pause/clear payload with empty track_url is accepted; unrelated JSON is rejected
        val emptyTrackPause = JamPayload.fromJson("""{"track_url":"","paused":true,"pos_secs":0.0}""")
        assertNotNull(emptyTrackPause)
        assertEquals("", emptyTrackPause!!.trackUrl)
        assertTrue(emptyTrackPause.paused)
        assertNull(JamPayload.fromJson("""{"foo":"bar"}"""))

        // Bounded NDJSON reader enforces line cap and handles CRLF/LF/EOF
        val stream = "line1\r\nline2\nlast".byteInputStream(Charsets.UTF_8)
        assertEquals("line1", Jam.readBoundedLine(stream, maxBytes = 64))
        assertEquals("line2", Jam.readBoundedLine(stream, maxBytes = 64))
        assertEquals("last", Jam.readBoundedLine(stream, maxBytes = 64))
        assertNull(Jam.readBoundedLine(stream, maxBytes = 64))

        val oversized = ("x".repeat(128)).byteInputStream(Charsets.UTF_8)
        var threw = false
        try {
            Jam.readBoundedLine(oversized, maxBytes = 32)
        } catch (_: java.io.IOException) {
            threw = true
        }
        assertTrue("Expected IOException for oversized NDJSON line", threw)
    }

    @Test
    fun jamDriftMathAndThreshold() {
        val playing = JamPayload("https://youtu.be/abc", "Song", "Artist", "YouTube", false, 10.0, 1000L, "Host")
        assertEquals(12.5, Jam.computeTargetPosition(playing, 3500L), 0.001)
        assertEquals(10.0, Jam.computeTargetPosition(playing, 500L), 0.001)

        val paused = playing.copy(paused = true)
        assertEquals(10.0, Jam.computeTargetPosition(paused, 99_000L), 0.001)

        val nanPayload = playing.copy(posSecs = Double.NaN)
        assertEquals(0.0, Jam.computeTargetPosition(nanPayload, 1000L), 0.001)

        assertEquals(1.5, JAM_DRIFT_THRESHOLD_SECS, 0.001)
        assertFalse(Jam.shouldNudgeSeek(10.0, 11.4))
        assertFalse(Jam.shouldNudgeSeek(10.0, 11.5))
        assertTrue(Jam.shouldNudgeSeek(10.0, 11.51))
        assertTrue(Jam.shouldNudgeSeek(12.0, 10.0))
        assertFalse(Jam.shouldNudgeSeek(Double.NaN, 10.0))
    }

    @Test
    fun lyricsCleanerHandlesFeaturedTagsTopicVevoAndGenericChannels() {
        val (t1, a1) = Lyrics.cleanTrackMetadata("Song (Official Music Video) (feat. Guest)", "Artist - Topic")
        assertEquals("Song", t1)
        assertEquals("Artist", a1)

        val (t2, a2) = Lyrics.cleanTrackMetadata("My Track [Lyrics] (4K) (Visualizer)", "SingerVEVO")
        assertEquals("My Track", t2)
        assertEquals("Singer", a2)

        val (t3, a3) = Lyrics.cleanTrackMetadata("Cool Artist — Great Song [ft. Buddy] (Official Audio)", "Top Lyrics Channel")
        assertEquals("Great Song", t3)
        assertEquals("Cool Artist", a3)

        val (t4, a4) = Lyrics.cleanTrackMetadata("Artist Name - Track Name feat. Someone (HD) (HQ)", "Various Artists")
        assertEquals("Track Name", t4)
        assertEquals("Artist Name", a4)

        val (t5, a5) = Lyrics.cleanTrackMetadata("Track – Part 2 (Lyric Video)", "Unknown Artist")
        assertEquals("Part 2", t5)
        assertEquals("Track", a5)
    }

    @Test
    fun lyricsDurationScoringAndOvhFallbackParsing() {
        val candidates = """
            [
              {"duration": 240, "syncedLyrics": "[00:01.00]Wrong length synced"},
              {"duration": 182, "plainLyrics": "Right length plain"},
              {"duration": 180, "syncedLyrics": "[00:01.00]Right length synced"},
              {"duration": 181, "instrumental": true, "plainLyrics": "Ignore"}
            ]
        """.trimIndent()
        val best = Lyrics.selectBestLrclibMatch(candidates, durationSec = 180)
        assertNotNull(best)
        assertTrue(best!!.synced)
        assertEquals("Right length synced", best.lines.first().text)

        val plainPreferredOverFarSynced = """
            [
              {"duration": 250, "syncedLyrics": "[00:01.00]Far synced"},
              {"duration": 185, "plainLyrics": "Near plain"}
            ]
        """.trimIndent()
        val nearPlain = Lyrics.selectBestLrclibMatch(plainPreferredOverFarSynced, durationSec = 180)
        assertNotNull(nearPlain)
        assertFalse(nearPlain!!.synced)
        assertEquals("Near plain", nearPlain.lines.first().text)

        val ovh = Lyrics.parseLyricsOvhResponse("""{"lyrics":"Line one\n\nLine two"}""")
        assertNotNull(ovh)
        assertFalse(ovh!!.synced)
        assertEquals(2, ovh.lines.size)
        assertEquals("Line one", ovh.lines[0].text)
        assertEquals("Line two", ovh.lines[1].text)
        assertNull(Lyrics.parseLyricsOvhResponse("""{"error":"No lyrics found"}"""))
    }

    @Test
    fun innertubeClientOrderAndSoundCloudDiskCache() {
        assertEquals(listOf(0, 1, 2, 3), Online.ytPlayerClientOrder(0))
        assertEquals(listOf(1, 2, 3, 0), Online.ytPlayerClientOrder(1))
        assertEquals(listOf(2, 3, 0, 1), Online.ytPlayerClientOrder(2))
        assertEquals(listOf(0, 1, 2, 3), Online.ytPlayerClientOrder(99))

        Online.setLastWorkingYtClientIndex(2)
        val ordered = Online.innertubePlayerClientsOrdered()
        assertEquals("VISIONOS", ordered[0].clientName)
        Online.setLastWorkingYtClientIndex(0)

        val cacheDir = tempFolder.newFolder("sc-cache")
        val cacheFile = File(cacheDir, "sc_client_id")
        val validId = "AbCdEfGhIjKlMnOpQrStUvWxYz123456"
        assertFalse(Online.saveSoundCloudClientIdToDisk(cacheFile, "short"))
        assertTrue(Online.saveSoundCloudClientIdToDisk(cacheFile, validId))
        assertEquals(validId, Online.loadSoundCloudClientIdFromDisk(cacheFile))

        Online.initCacheDir(cacheDir)
        Online.clearSoundCloudClientId()
        assertNull(Online.loadSoundCloudClientIdFromDisk(cacheFile))
    }

    @Test
    fun youtubeRadioNextParsingAndDedup() {
        val nextJson = """
            {
              "contents": {
                "twoColumnWatchNextResults": {
                  "playlist": {
                    "playlist": {
                      "contents": [
                        {
                          "playlistPanelVideoRenderer": {
                            "videoId": "currVid0001",
                            "title": { "simpleText": "Current Song" },
                            "shortBylineText": { "runs": [{ "text": "Artist" }] },
                            "lengthText": { "simpleText": "3:00" }
                          }
                        },
                        {
                          "playlistPanelVideoRenderer": {
                            "videoId": "played00002",
                            "title": { "simpleText": "Already Played" },
                            "shortBylineText": { "runs": [{ "text": "Artist" }] },
                            "lengthText": { "simpleText": "3:10" }
                          }
                        },
                        {
                          "playlistPanelVideoRenderer": {
                            "videoId": "radio000003",
                            "title": { "simpleText": "Fresh Track 1" },
                            "shortBylineText": { "runs": [{ "text": "Artist A" }] },
                            "lengthText": { "simpleText": "2:50" }
                          }
                        }
                      ]
                    }
                  },
                  "secondaryResults": {
                    "secondaryResults": {
                      "results": [
                        {
                          "compactVideoRenderer": {
                            "videoId": "radio000003",
                            "title": { "simpleText": "Duplicate Track 1" },
                            "lengthText": { "simpleText": "2:50" }
                          }
                        },
                        {
                          "compactVideoRenderer": {
                            "videoId": "radio000004",
                            "title": { "simpleText": "Fresh Track 2" },
                            "longBylineText": { "runs": [{ "text": "Artist B" }] },
                            "lengthText": { "simpleText": "4:05" }
                          }
                        }
                      ]
                    }
                  }
                }
              }
            }
        """.trimIndent()

        val tracks = Online.parseInnertubeNextJson(
            json = nextJson,
            currentVideoId = "currVid0001",
            playedIds = setOf("played00002"),
        )
        assertEquals(listOf("radio000003", "radio000004"), tracks.map { it.id })
        assertEquals("Fresh Track 1", tracks[0].title)
        assertEquals(170, tracks[0].durationSec)
        assertEquals("Fresh Track 2", tracks[1].title)
        assertEquals(245, tracks[1].durationSec)

        assertEquals("dQw4w9WgXcQ", extractYouTubeVideoIdForRadio(tracks[0].copy(id = "dQw4w9WgXcQ")))
    }

    @Test
    fun sessionStoreRoundTripAndSettingsPersistence() {
        val sessionFile = File(tempFolder.root, "session.json")
        val store = SessionStore(sessionFile)
        assertNull(store.load())

        val track = Track(
            id = "dQw4w9WgXcQ",
            title = "Test Track",
            artist = "Test Artist",
            url = "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            artUrl = "",
            durationSec = 200,
            source = Track.SOURCE_YOUTUBE,
        )
        store.save(track, 42.75)
        val loaded = store.load()
        assertNotNull(loaded)
        assertEquals(track, loaded!!.track)
        assertEquals(42.75, loaded.positionSec, 0.001)

        store.save(track, Double.NaN)
        assertEquals(0.0, store.load()!!.positionSec, 0.001)

        store.clear()
        assertNull(store.load())

        val settingsFile = File(tempFolder.root, "ui_settings.json")
        val settingsStore = UiSettingsStore(settingsFile)
        val custom = UiSettings(loudnessNorm = true, radioAutoplay = true, jamRelayUrl = " https://ntfy.example.org ")
        settingsStore.save(custom)
        val reloaded = settingsStore.load()
        assertTrue(reloaded.loudnessNorm)
        assertTrue(reloaded.radioAutoplay)
        assertEquals("https://ntfy.example.org", reloaded.jamRelayUrl)
    }

    @Test
    fun sleepTimerFadeAndFormatting() {
        assertEquals(1.0f, computeSleepFadeVolume(1.0f, 0, SLEEP_FADE_STEPS), 0.001f)
        assertEquals(0.0f, computeSleepFadeVolume(1.0f, SLEEP_FADE_STEPS, SLEEP_FADE_STEPS), 0.001f)
        assertEquals(0.4f, computeSleepFadeVolume(0.8f, SLEEP_FADE_STEPS / 2, SLEEP_FADE_STEPS), 0.06f)
        assertEquals("1:05", formatSleepRemaining(65))
        assertEquals("3s", formatSleepRemaining(3))
        assertEquals("2:05", formatSessionPosition(125.9))
        assertEquals(
            listOf("Off", "15m", "30m", "60m", "End of Track"),
            SleepTimerOption.entries.map { it.label },
        )
    }
}
