package com.flyster67.flyplayer

import com.flyster67.flyplayer.data.ActivePlayTracker
import com.flyster67.flyplayer.data.StatsStore
import com.flyster67.flyplayer.data.Track
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config
import java.io.File

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [28], manifest = Config.NONE)
class StatsTest {
    @get:Rule
    val folder = TemporaryFolder()

    @Test
    fun countsListeningAcrossPausesSeeksFlushesAndTrackChanges() {
        val file = File(folder.root, "stats.json")
        assertEquals(0L, StatsStore.loadWrappedSummary(file).totalPlays)
        val tracker = ActivePlayTracker(file)
        val track = Track("", "Song", " Artist ", "song-url", "", 120, "Local")
        tracker.startTrack(track)
        tracker.onPosition(0.0, true)
        for (second in 1..29) tracker.onPosition(second.toDouble(), true)
        tracker.flushRemaining()
        assertFalse(file.exists())
        for (position in listOf(Double.NaN, Double.POSITIVE_INFINITY, -1.0)) {
            tracker.onPosition(position, true)
        }
        tracker.onPosition(30.0, true)
        assertEquals(1L, StatsStore.loadWrappedSummary(file).totalPlays)
        tracker.onPosition(60.0, true)
        tracker.onPosition(10.0, true)
        tracker.onPosition(80.0, false)
        tracker.onPosition(80.5, true)
        tracker.flushRemaining()
        tracker.onPosition(81.0, true)
        tracker.flushRemaining()
        val once = file.readText()
        tracker.flushRemaining()
        assertEquals(once, file.readText())
        tracker.onPosition(82.0, true)

        tracker.startTrack(track.copy(id = "short", title = "שלום", artist = "uNkNoWn ArTiSt", durationSec = -1))
        assertEquals(32L, StatsStore.loadWrappedSummary(file).topTracks.single().totalSeconds)
        tracker.setDuration(4.0)
        for (duration in listOf(Double.NaN, Double.POSITIVE_INFINITY, 0.0, -1.0)) {
            tracker.setDuration(duration)
        }
        tracker.onPosition(0.0, true)
        tracker.onPosition(2.0, true)
        tracker.onFinished()
        tracker.onFinished()
        tracker.onPosition(3.0, true)

        val summary = StatsStore.loadWrappedSummary(file)
        assertEquals(2L, summary.totalPlays)
        assertEquals(listOf("Song", "שלום"), summary.topTracks.map { it.title })
        assertTrue(summary.topTracks.last().isRtl)
        assertEquals("Artist", summary.topArtists.single().name)
        val json = JSONObject(file.readText())
        assertEquals(34.0, json.getDouble("total_seconds"), 0.0)
        assertEquals(32.0, json.getJSONObject("tracks").getJSONObject("song-url").getDouble("total_seconds"), 0.0)
    }

    @Test
    fun summaryOrdersAndLimitsResultsAndResetClearsThem() {
        val file = File(folder.root, "stats.json")
        val tracks = JSONObject()
        val artists = JSONObject()
        for (index in 0..11) {
            val name = "Name$index"
            val entry = JSONObject().put("plays", if (index == 11) 2L else 1L)
                .put("total_seconds", if (index == 10) 61.9 else 60.0)
            artists.put(name, JSONObject(entry.toString()))
            tracks.put(name, entry.put("title", name).put("artist", name).put("source", "Local"))
        }
        for (name in listOf(" ", " UnKnOwN ArTiSt ")) {
            artists.put(name, JSONObject().put("plays", 100L))
        }
        file.writeText(JSONObject().put("total_plays", 13L).put("total_seconds", 3661.9)
            .put("tracks", tracks).put("artists", artists).toString())

        val summary = StatsStore.loadWrappedSummary(file)
        val expected = listOf("Name11", "Name10", "Name0", "Name1", "Name2", "Name3", "Name4", "Name5", "Name6", "Name7")
        assertEquals(expected, summary.topTracks.map { it.title })
        assertEquals(expected, summary.topArtists.map { it.name })
        assertEquals(13L, summary.totalPlays)
        assertEquals(61L, summary.totalMinutes)
        assertEquals("1h 1m", summary.formattedTime)
        assertEquals("59m", StatsStore.formatListeningTime(3599))
        assertEquals("1h 0m", StatsStore.formatListeningTime(3600))

        StatsStore.resetStats(file)
        val empty = StatsStore.loadWrappedSummary(file)
        assertEquals(0L, empty.totalPlays)
        assertEquals(0L, empty.totalMinutes)
        assertEquals("0m", empty.formattedTime)
        assertTrue(empty.topTracks.isEmpty())
        assertTrue(empty.topArtists.isEmpty())
    }
}
