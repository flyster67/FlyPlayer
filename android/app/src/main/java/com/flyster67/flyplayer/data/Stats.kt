package com.flyster67.flyplayer.data

import android.util.AtomicFile
import org.json.JSONObject
import java.io.File

data class WrappedTrack(
    val title: String,
    val artist: String,
    val source: String,
    val plays: Long,
    val totalSeconds: Long,
    val isRtl: Boolean,
)

data class WrappedArtist(
    val name: String,
    val plays: Long,
    val totalSeconds: Long,
    val isRtl: Boolean,
)

data class WrappedSummary(
    val totalPlays: Long,
    val totalMinutes: Long,
    val formattedTime: String,
    val topTracks: List<WrappedTrack>,
    val topArtists: List<WrappedArtist>,
)

class ActivePlayTracker(private val statsFile: File) {
    private var trackKey = ""
    private var title = ""
    private var artist = ""
    private var source = ""
    private var durationSecs = 0.0
    private var lastPos: Double? = null
    private var accumulatedSecs = 0.0
    private var flushedSecs = 0.0
    private var counted = false

    fun startTrack(track: Track) {
        flushRemaining()
        resetTrack()
        trackKey = track.id.ifEmpty { track.url }
        title = track.title
        artist = track.artist
        source = track.source
        durationSecs = track.durationSec.coerceAtLeast(0).toDouble()
    }

    fun setDuration(durationSec: Double) {
        if (durationSec.isFinite() && durationSec > 0.0) {
            durationSecs = durationSec
        }
    }

    fun onPosition(positionSec: Double, isPlaying: Boolean) {
        if (trackKey.isEmpty() || !positionSec.isFinite() || positionSec < 0.0) return
        if (!isPlaying) {
            lastPos = positionSec
            return
        }
        lastPos?.let { previous ->
            val dt = positionSec - previous
            if (dt > 0.0 && dt <= 2.5) accumulatedSecs += dt
        }
        lastPos = positionSec
        if (!counted && accumulatedSecs >= 30.0 && persist(countPlay = true)) {
            counted = true
            flushedSecs = accumulatedSecs
        }
    }

    fun onFinished() {
        if (trackKey.isEmpty()) return
        if (!counted && durationSecs > 0.0 && accumulatedSecs >= durationSecs * 0.5 && persist(countPlay = true)) {
            counted = true
            flushedSecs = accumulatedSecs
        } else {
            flushRemaining()
        }
        resetTrack()
    }

    fun flushRemaining() {
        if (counted && accumulatedSecs > flushedSecs && persist(countPlay = false)) {
            flushedSecs = accumulatedSecs
        }
    }

    private fun resetTrack() {
        trackKey = ""
        title = ""
        artist = ""
        source = ""
        durationSecs = 0.0
        lastPos = null
        accumulatedSecs = 0.0
        flushedSecs = 0.0
        counted = false
    }

    private fun persist(countPlay: Boolean) = synchronized(statsLock) {
        val stats = readStats(statsFile) ?: return@synchronized false
        val plays = if (countPlay) 1L else 0L
        val seconds = accumulatedSecs - flushedSecs
        stats.put("total_plays", stats.optLong("total_plays") + plays)
        stats.put("total_seconds", stats.optDouble("total_seconds", 0.0) + seconds)

        val tracks = stats.optJSONObject("tracks") ?: JSONObject().also { stats.put("tracks", it) }
        val track = tracks.optJSONObject(trackKey) ?: JSONObject().also { tracks.put(trackKey, it) }
        track.put("title", title)
        track.put("artist", artist)
        track.put("source", source)
        track.put("plays", track.optLong("plays") + plays)
        track.put("total_seconds", track.optDouble("total_seconds", 0.0) + seconds)

        val artists = stats.optJSONObject("artists") ?: JSONObject().also { stats.put("artists", it) }
        val name = artist.trim()
        if (isKnownArtist(name)) {
            val entry = artists.optJSONObject(name) ?: JSONObject().also { artists.put(name, it) }
            entry.put("plays", entry.optLong("plays") + plays)
            entry.put("total_seconds", entry.optDouble("total_seconds", 0.0) + seconds)
        }
        try {
            writeStats(statsFile, stats)
            true
        } catch (_: Exception) {
            false
        }
    }
}

object StatsStore {
    fun loadWrappedSummary(statsFile: File): WrappedSummary = synchronized(statsLock) {
        val stats = readStats(statsFile) ?: emptyStats()
        val tracks = stats.optJSONObject("tracks") ?: JSONObject()
        val topTracks = tracks.keys().asSequence().mapNotNull { key ->
            val track = tracks.optJSONObject(key) ?: return@mapNotNull null
            val title = track.optString("title")
            WrappedTrack(
                title = title,
                artist = track.optString("artist"),
                source = track.optString("source"),
                plays = track.optLong("plays"),
                totalSeconds = track.optLong("total_seconds"),
                isRtl = isRtlText(title),
            )
        }.sortedWith(compareByDescending<WrappedTrack> { it.plays }
            .thenByDescending { it.totalSeconds }.thenBy { it.title })
            .take(10).toList()

        val artists = stats.optJSONObject("artists") ?: JSONObject()
        val topArtists = artists.keys().asSequence().filter(::isKnownArtist).mapNotNull { name ->
            val artist = artists.optJSONObject(name) ?: return@mapNotNull null
            WrappedArtist(
                name = name,
                plays = artist.optLong("plays"),
                totalSeconds = artist.optLong("total_seconds"),
                isRtl = isRtlText(name),
            )
        }.sortedWith(compareByDescending<WrappedArtist> { it.plays }
            .thenByDescending { it.totalSeconds }.thenBy { it.name })
            .take(10).toList()

        val totalSeconds = stats.optLong("total_seconds")
        WrappedSummary(
            totalPlays = stats.optLong("total_plays"),
            totalMinutes = totalSeconds / 60,
            formattedTime = formatListeningTime(totalSeconds),
            topTracks = topTracks,
            topArtists = topArtists,
        )
    }

    fun resetStats(statsFile: File) = synchronized(statsLock) {
        writeStats(statsFile, emptyStats())
    }

    fun formatListeningTime(totalSeconds: Long): String {
        val minutes = totalSeconds / 60
        return if (minutes < 60) "${minutes}m" else "${minutes / 60}h ${minutes % 60}m"
    }
}

// ponytail: one lock for all stats files; use per-file locks if writes contend.
private val statsLock = Any()

private fun isKnownArtist(name: String): Boolean =
    name.isNotBlank() && !name.trim().equals("Unknown Artist", ignoreCase = true)

private fun emptyStats(): JSONObject = JSONObject()
    .put("total_plays", 0L)
    .put("total_seconds", 0.0)
    .put("tracks", JSONObject())
    .put("artists", JSONObject())

private fun readStats(file: File): JSONObject? = try {
    val stats = readStoredJson(file)?.let(::JSONObject) ?: emptyStats()
    require(stats.opt("total_plays") is Number && stats.opt("total_seconds") is Number)
    for (key in listOf("tracks", "artists")) {
        val entries = stats.getJSONObject(key)
        for (id in entries.keys()) {
            val entry = entries.getJSONObject(id)
            require(entry.opt("plays") is Number && (!entry.has("total_seconds") || entry.opt("total_seconds") is Number))
        }
    }
    stats
} catch (_: Exception) {
    null
}

private fun writeStats(file: File, stats: JSONObject) {
    val atomic = AtomicFile(file)
    val out = atomic.startWrite()
    try {
        out.write(stats.toString().toByteArray(Charsets.UTF_8))
        atomic.finishWrite(out)
    } catch (e: Exception) {
        atomic.failWrite(out)
        throw e
    }
}
