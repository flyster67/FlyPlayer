package com.flyster67.flyplayer

import com.flyster67.flyplayer.data.ActivePlayTracker
import com.flyster67.flyplayer.data.ImportText
import com.flyster67.flyplayer.data.Lyrics
import com.flyster67.flyplayer.data.Online
import com.flyster67.flyplayer.data.Playlist
import com.flyster67.flyplayer.data.QrCodec
import com.flyster67.flyplayer.data.ShareCode
import com.flyster67.flyplayer.data.StatsStore
import com.flyster67.flyplayer.data.Track
import com.flyster67.flyplayer.data.isRtlText
import com.flyster67.flyplayer.data.isRtlTrack
import com.flyster67.flyplayer.playback.FisherYatesShuffle
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotEquals
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config
import java.util.Random

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [34])
class ParityUnitTest {
    @get:Rule
    val tempFolder = TemporaryFolder()

    @Test
    fun shareCodeAndFingerprintRoundTrip() {
        val (smallSize, smallHex) = ShareCode.fingerprintBytes("hello".toByteArray(Charsets.UTF_8))
        assertEquals(5L, smallSize)
        assertEquals("a430d84680aabd0b", smallHex)

        val large = ByteArray(250_000) { (it % 251).toByte() }
        val (largeSize, largeHex1) = ShareCode.fingerprintBytes(large)
        assertEquals(250_000L, largeSize)
        assertEquals(16, largeHex1.length)

        // Modifying a byte outside the 3 64 KiB windows (start, mid, end) must not change the hash.
        val largeGapModified = large.copyOf()
        largeGapModified[70_000] = (largeGapModified[70_000] + 1).toByte()
        assertEquals(largeHex1, ShareCode.fingerprintBytes(largeGapModified).second)

        // Modifying byte 0 must change the hash.
        val largeStartModified = large.copyOf()
        largeStartModified[0] = (largeStartModified[0] + 1).toByte()
        assertNotEquals(largeHex1, ShareCode.fingerprintBytes(largeStartModified).second)

        val localMatched = Track.local("content://local/1", "Local Song", "Local", 180, 5L)
        val localMissing = Track.local("content://local/2", "Missing Song", "Local", 200, 10L)
        val ytTrack = Track("yt1", "YT Song", "YT Artist", "https://www.youtube.com/watch?v=dQw4w9WgXcQ", "", 212, Track.SOURCE_YOUTUBE)
        val scTrack = Track("sc1", "SC Song", "SC Artist", "https://soundcloud.com/test/song", "", 190, Track.SOURCE_SOUNDCLOUD)

        val playlist = Playlist("p1", "Road Trip", listOf(localMatched, localMissing, ytTrack, scTrack))
        val code = ShareCode.encodeWithFingerprints(playlist) { track ->
            if (track.id == localMatched.id) 5L to smallHex else 10L to "0000000000000001"
        }
        assertTrue(code.startsWith("GP1:"))
        assertTrue(ImportText.classify(code.lowercase()) is ImportText.ShareCodeText)

        val imported = ShareCode.decodeWithFingerprints(code, listOf(localMatched)) { track ->
            if (track.id == localMatched.id) smallHex else ""
        }
        assertEquals("Road Trip", imported.name)
        assertEquals(listOf(localMatched.id, ytTrack.id, scTrack.id), imported.tracks.map { it.id })
        assertEquals(listOf("Missing Song"), imported.skipped)
    }

    @Test
    fun innertubeSearchAndPlayerParsing() {
        assertEquals("dQw4w9WgXcQ", Online.extractYoutubeVideoId("https://www.youtube.com/watch?v=dQw4w9WgXcQ"))
        assertEquals("dQw4w9WgXcQ", Online.extractYoutubeVideoId("https://youtu.be/dQw4w9WgXcQ"))
        assertEquals("dQw4w9WgXcQ", Online.extractYoutubeVideoId("https://music.youtube.com/watch?v=dQw4w9WgXcQ"))
        assertEquals("dQw4w9WgXcQ", Online.extractYoutubeVideoId("https://www.youtube.com/shorts/dQw4w9WgXcQ"))
        assertNull(Online.extractYoutubeVideoId("https://soundcloud.com/artist/track"))

        val searchJson = """
            {
              "contents": {
                "twoColumnSearchResultsRenderer": {
                  "primaryContents": {
                    "sectionListRenderer": {
                      "contents": [
                        {
                          "itemSectionRenderer": {
                            "contents": [
                              {
                                "videoRenderer": {
                                  "videoId": "abc123XYZ01",
                                  "title": { "runs": [{ "text": "Test Track" }] },
                                  "ownerText": { "runs": [{ "text": "Test Channel" }] },
                                  "lengthText": { "simpleText": "3:35" },
                                  "thumbnail": { "thumbnails": [{ "url": "https://i.ytimg.com/vi/abc123XYZ01/hqdefault.jpg" }] }
                                }
                              }
                            ]
                          }
                        },
                        {
                          "continuationItemRenderer": {
                            "continuationEndpoint": {
                              "continuationCommand": { "token": "next-token-123" }
                            }
                          }
                        }
                      ]
                    }
                  }
                }
              }
            }
        """.trimIndent()
        val parsedSearch = Online.parseInnertubeSearchJson(searchJson, maxTracks = 20)
        assertNotNull(parsedSearch)
        assertEquals(1, parsedSearch!!.first.size)
        assertEquals("abc123XYZ01", parsedSearch.first[0].id)
        assertEquals("Test Track", parsedSearch.first[0].title)
        assertEquals("Test Channel", parsedSearch.first[0].artist)
        assertEquals(215, parsedSearch.first[0].durationSec)
        assertEquals("next-token-123", parsedSearch.second)

        val playerJson = """
            {
              "playabilityStatus": { "status": "OK" },
              "videoDetails": { "lengthSeconds": "215" },
              "streamingData": {
                "adaptiveFormats": [
                  {
                    "mimeType": "audio/webm; codecs=\"opus\"",
                    "bitrate": 160000,
                    "url": "https://rr1.googlevideo.com/webm"
                  },
                  {
                    "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
                    "bitrate": 128000,
                    "approxDurationMs": "215000",
                    "url": "https://rr1.googlevideo.com/mp4"
                  }
                ]
              }
            }
        """.trimIndent()
        val stream = Online.parseInnertubePlayerJson(playerJson, "TestUA")
        assertNotNull(stream)
        assertEquals("https://rr1.googlevideo.com/mp4", stream!!.url)
        assertEquals("TestUA", stream.userAgent)
        assertEquals("https://www.youtube.com/", stream.referer)
        assertTrue(stream.fromInnertube)
        assertEquals(215, stream.durationSec)
    }

    @Test
    fun lyricsParsingActiveLineAndCleaning() {
        val lrc = "\uFEFF[ar:Some Artist]\n[offset:500]\n[00:05.00][00:01.00]שלום\n[00:00.10][Chorus]\n"
        val lines = Lyrics.parseLrc(lrc)
        assertEquals(3, lines.size)
        assertEquals(0.60, lines[0].timeSec, 0.001)
        assertEquals("[Chorus]", lines[0].text)
        assertFalse(lines[0].isRtl)
        assertEquals(1.50, lines[1].timeSec, 0.001)
        assertEquals("שלום", lines[1].text)
        assertTrue(lines[1].isRtl)
        assertEquals(5.50, lines[2].timeSec, 0.001)

        assertEquals(-1, Lyrics.activeLineIndex(lines, 0.59))
        assertEquals(0, Lyrics.activeLineIndex(lines, 0.60))
        assertEquals(1, Lyrics.activeLineIndex(lines, 3.0))
        assertEquals(2, Lyrics.activeLineIndex(lines, 10.0))

        val plain = Lyrics.parsePlainLyrics("\uFEFF\n  Line one  \n\n  שורה שנייה  \n")
        assertEquals(2, plain.size)
        assertEquals(-1, Lyrics.activeLineIndex(plain, 2.0))

        val clamped = Lyrics.parseLrc("[offset:-5000]\n[00:01.00]Early")
        assertEquals(0.0, clamped[0].timeSec, 0.001)

        val (cleanTitle, cleanArtist) = Lyrics.cleanTrackMetadata("Artist - Song Title (Official Video) [Lyrics]", "Local")
        assertEquals("Song Title", cleanTitle)
        assertEquals("Artist", cleanArtist)
    }

    @Test
    fun rtlTextAndTrackDetection() {
        assertTrue(isRtlText("שלום"))
        assertTrue(isRtlText("مرحبا"))
        assertTrue(isRtlText("123 שלום"))
        assertFalse(isRtlText("Hello"))
        assertFalse(isRtlText("12345"))

        assertTrue(isRtlTrack("שיר", "Artist"))
        assertTrue(isRtlTrack("123", "אייל גולן"))
        assertFalse(isRtlTrack("Hello", "אייל גולן"))
        assertFalse(isRtlTrack("Hello", "World"))
    }

    @Test
    fun activePlayTrackerAndStatsStore() {
        val statsFile = tempFolder.root.resolve("stats.json")
        val tracker = ActivePlayTracker(statsFile)

        // 30s threshold with seek ignoring
        val longTrack = Track("t1", "Long Song", "Artist A", "https://example.com/1", "", 180, Track.SOURCE_YOUTUBE)
        tracker.startTrack(longTrack)
        var pos = 0.0
        tracker.onPosition(pos, true)
        repeat(15) {
            pos += 2.0
            tracker.onPosition(pos, true)
        }
        // Seek jump > 2.5s should be ignored
        tracker.onPosition(100.0, true)
        // Backward seek should be ignored
        tracker.onPosition(50.0, true)
        tracker.flushRemaining()

        var summary = StatsStore.loadWrappedSummary(statsFile)
        assertEquals(1L, summary.totalPlays)
        assertEquals(1, summary.topTracks.size)
        assertEquals("Long Song", summary.topTracks[0].title)

        // 50% threshold on short track
        val shortTrack = Track("t2", "Short Song", "Unknown Artist", "https://example.com/2", "", 20, Track.SOURCE_YOUTUBE)
        tracker.startTrack(shortTrack)
        tracker.onPosition(0.0, true)
        repeat(6) { i -> tracker.onPosition((i + 1) * 2.0, true) } // 12s >= 10s (50% of 20s)
        tracker.onFinished()

        // < 50% should not count
        val skippedTrack = Track("t3", "Skipped", "Artist B", "https://example.com/3", "", 40, Track.SOURCE_YOUTUBE)
        tracker.startTrack(skippedTrack)
        tracker.onPosition(0.0, true)
        tracker.onPosition(2.0, true)
        tracker.onFinished()

        summary = StatsStore.loadWrappedSummary(statsFile)
        assertEquals(2L, summary.totalPlays)
        assertEquals(1, summary.topArtists.size) // Unknown Artist excluded
        assertEquals("Artist A", summary.topArtists[0].name)

        assertEquals("45m", StatsStore.formatListeningTime(45 * 60))
        assertEquals("1h 1m", StatsStore.formatListeningTime(3660))

        StatsStore.resetStats(statsFile)
        val reset = StatsStore.loadWrappedSummary(statsFile)
        assertEquals(0L, reset.totalPlays)
        assertTrue(reset.topTracks.isEmpty())
    }

    @Test
    fun qrCodecRoundTrip() {
        val payload = "GP1:test-payload-123"
        val encoded = QrCodec.encodeQrMatrix(payload, 128)
        assertNotNull(encoded)
        val (w, matrix) = encoded!!
        val pixels = IntArray(matrix.size) { if (matrix[it]) 0xFF000000.toInt() else 0xFFFFFFFF.toInt() }
        assertEquals(payload, QrCodec.decodeQrFromRgb(pixels, w, w))

        assertNull(QrCodec.encodeQrMatrix("", 128))
        assertNull(QrCodec.encodeQrMatrix("a".repeat(QrCodec.MAX_QR_CHARS + 1), 128))
    }

    @Test
    fun fisherYatesShuffle() {
        val order = FisherYatesShuffle.shuffledOrder(10, anchorIndex = 4, random = Random(42))
        assertEquals(10, order.size)
        assertEquals(4, order[0])
        assertEquals((0..9).toSet(), order.toSet())
    }
}
