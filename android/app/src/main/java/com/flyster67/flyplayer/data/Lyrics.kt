package com.flyster67.flyplayer.data

import org.json.JSONArray
import org.json.JSONObject
import org.json.JSONTokener
import java.io.ByteArrayOutputStream
import java.net.HttpURLConnection
import java.net.URL
import java.net.URLEncoder
import kotlin.math.abs

data class LyricLine(val timeSec: Double, val text: String, val isRtl: Boolean)

data class LyricsResult(val synced: Boolean, val lines: List<LyricLine>)

object Lyrics {
    private const val LRCLIB_URL = "https://lrclib.net/api"
    private const val USER_AGENT = "FlyPlayer/1.2.0"
    private const val MAX_RESPONSE_BYTES = 256 * 1024
    private const val TIMEOUT_MS = 5_000

    private val PRESENTATION_MARKERS = setOf(
        "official", "video", "audio", "lyrics", "lyric", "hd", "hq", "4k", "8k",
        "720p", "1080p", "1440p", "2160p", "visualizer", "visualiser", "mv",
    )
    private val PRESENTATION_FILLERS = setOf("music", "with", "full", "version")
    private val TRAILING_SEPARATORS = listOf(" | ", " - ", " – ", " — ")
    private val BARE_SEPARATORS = setOf("|", "-", "–", "—")

    fun parseLrc(raw: String): List<LyricLine> {
        val out = mutableListOf<LyricLine>()
        var offsetMs = 0L
        for (rawLine in raw.trimStart('\uFEFF').lines()) {
            var rest = rawLine.trim()
            val timestamps = mutableListOf<Double>()
            while (rest.startsWith('[')) {
                val close = rest.indexOf(']')
                if (close < 0) break
                val tag = rest.substring(1, close)
                val time = parseTimestamp(tag)
                if (time != null) {
                    timestamps += time
                } else {
                    val colon = tag.indexOf(':')
                    if (colon >= 0) {
                        val key = tag.substring(0, colon)
                        val value = tag.substring(colon + 1)
                        if (key.equals("offset", ignoreCase = true)) {
                            value.trim().toLongOrNull()?.let { offsetMs = it }
                        } else if (key.isEmpty() || !key.all { it in 'a'..'z' || it in 'A'..'Z' }) {
                            break
                        }
                    } else {
                        // Preserve bracketed lyric text such as [Chorus].
                        break
                    }
                }
                rest = rest.substring(close + 1).trimStart()
            }
            val text = rest.trim()
            val rtl = isRtlText(text)
            for (t in timestamps) {
                out += LyricLine(t, text, rtl)
            }
        }
        val offsetSec = offsetMs / 1000.0
        return out
            .map { it.copy(timeSec = (it.timeSec + offsetSec).coerceAtLeast(0.0)) }
            .sortedBy { it.timeSec }
    }

    private fun parseTimestamp(tag: String): Double? {
        val colon = tag.indexOf(':')
        if (colon <= 0) return null
        val minStr = tag.substring(0, colon)
        val secStr = tag.substring(colon + 1)
        if (!minStr.all { it in '0'..'9' }) return null
        val dot = secStr.indexOf('.')
        val whole = if (dot >= 0) secStr.substring(0, dot) else secStr
        val frac = if (dot >= 0) secStr.substring(dot + 1) else null
        if (whole.length != 2 || !whole.all { it in '0'..'9' }) return null
        if (frac != null && (frac.length !in 1..3 || !frac.all { it in '0'..'9' })) return null
        val minutes = minStr.toLongOrNull() ?: return null
        val seconds = secStr.toDoubleOrNull() ?: return null
        return if (seconds < 60.0) minutes * 60.0 + seconds else null
    }

    fun parsePlainLyrics(raw: String): List<LyricLine> =
        raw.trimStart('\uFEFF')
            .lines()
            .map { it.trim() }
            .filter { it.isNotEmpty() }
            .map { LyricLine(-1.0, it, isRtlText(it)) }

    fun activeLineIndex(lines: List<LyricLine>, positionSec: Double): Int {
        if (lines.isEmpty() || lines.first().timeSec < 0.0 || positionSec < lines.first().timeSec) {
            return -1
        }
        var lo = 0
        var hi = lines.size
        while (lo < hi) {
            val mid = (lo + hi) ushr 1
            if (lines[mid].timeSec <= positionSec) lo = mid + 1 else hi = mid
        }
        return lo - 1
    }

    fun cleanTrackMetadata(title: String, artist: String): Pair<String, String> {
        var cleanTitle = cleanField(title)
        var cleanArtist = cleanField(artist)
        if (cleanArtist.isEmpty() ||
            cleanArtist.equals("Local", ignoreCase = true) ||
            cleanArtist.equals("Unknown Artist", ignoreCase = true)
        ) {
            cleanArtist = ""
            val sep = cleanTitle.indexOf(" - ")
            if (sep >= 0) {
                val prefix = cleanTitle.substring(0, sep).trim()
                val suffix = cleanTitle.substring(sep + 3).trim()
                if (prefix.isNotEmpty() && suffix.isNotEmpty()) {
                    cleanArtist = prefix
                    cleanTitle = suffix
                }
            }
        }
        return cleanTitle to cleanArtist
    }

    private fun isPresentationTag(tag: String): Boolean {
        var hasMarker = false
        for (word in tag.split(Regex("[^\\p{Alnum}]+"))) {
            if (word.isEmpty()) continue
            val lower = word.lowercase()
            when {
                lower in PRESENTATION_MARKERS -> hasMarker = true
                lower in PRESENTATION_FILLERS -> {}
                else -> return false
            }
        }
        return hasMarker
    }

    private fun cleanField(raw: String): String {
        val sb = StringBuilder(raw.length)
        var rest = raw.trim()
        while (true) {
            val idxParen = rest.indexOf('(')
            val idxBracket = rest.indexOf('[')
            val start = when {
                idxParen < 0 -> idxBracket
                idxBracket < 0 -> idxParen
                else -> minOf(idxParen, idxBracket)
            }
            if (start < 0) break
            sb.append(rest, 0, start)
            val tail = rest.substring(start)
            val open = tail[0]
            val close = if (open == '(') ')' else ']'
            var depth = 0
            var end = -1
            for (i in tail.indices) {
                when (tail[i]) {
                    open -> depth++
                    close -> {
                        depth--
                        if (depth == 0) {
                            end = i
                            break
                        }
                    }
                }
            }
            if (end < 0) {
                rest = tail
                break
            }
            if (isPresentationTag(tail.substring(1, end))) {
                sb.append(' ')
            } else {
                sb.append(tail, 0, end + 1)
            }
            rest = tail.substring(end + 1)
        }
        sb.append(rest)
        var cleaned = sb.toString().trim().replace(Regex("\\s+"), " ")
        while (true) {
            val trimmedHead = TRAILING_SEPARATORS.firstNotNullOfOrNull { sep ->
                val idx = cleaned.lastIndexOf(sep)
                if (idx >= 0 && isPresentationTag(cleaned.substring(idx + sep.length))) {
                    cleaned.substring(0, idx).trimEnd()
                } else {
                    null
                }
            }
            if (trimmedHead != null) {
                cleaned = trimmedHead
                continue
            }
            val spaceIdx = cleaned.lastIndexOf(' ')
            if (spaceIdx >= 0 && cleaned.substring(spaceIdx + 1) in BARE_SEPARATORS) {
                cleaned = cleaned.substring(0, spaceIdx)
            } else {
                break
            }
        }
        return cleaned
    }

    fun fetch(title: String, artist: String, durationSec: Int): LyricsResult? {
        val (cleanTitle, cleanArtist) = cleanTrackMetadata(title, artist)
        if (cleanTitle.isEmpty()) return null

        val enc = { s: String -> URLEncoder.encode(s, Charsets.UTF_8.name()) }
        val getParams = buildString {
            append("track_name=").append(enc(cleanTitle))
            if (cleanArtist.isNotEmpty()) append("&artist_name=").append(enc(cleanArtist))
            if (durationSec > 0) append("&duration=").append(durationSec)
        }
        request("$LRCLIB_URL/get?$getParams", durationSec)?.let { return it }

        val searchParams = buildString {
            append("track_name=").append(enc(cleanTitle))
            if (cleanArtist.isNotEmpty()) append("&artist_name=").append(enc(cleanArtist))
        }
        return request("$LRCLIB_URL/search?$searchParams", durationSec)
    }

    private fun request(urlString: String, durationSec: Int): LyricsResult? = runCatching {
        val conn = (URL(urlString).openConnection() as HttpURLConnection).apply {
            requestMethod = "GET"
            connectTimeout = TIMEOUT_MS
            readTimeout = TIMEOUT_MS
            setRequestProperty("User-Agent", USER_AGENT)
            setRequestProperty("Accept", "application/json")
        }
        try {
            if (conn.responseCode !in 200..299) return@runCatching null
            val contentLength = conn.contentLengthLong
            if (contentLength > MAX_RESPONSE_BYTES) return@runCatching null
            val bytes = conn.inputStream.use { input ->
                val out = ByteArrayOutputStream()
                val buf = ByteArray(8192)
                var total = 0
                while (true) {
                    val read = input.read(buf)
                    if (read <= 0) break
                    total += read
                    if (total > MAX_RESPONSE_BYTES) return@runCatching null
                    out.write(buf, 0, read)
                }
                out.toByteArray()
            }
            parseResponse(String(bytes, Charsets.UTF_8), durationSec)
        } finally {
            conn.disconnect()
        }
    }.getOrNull()

    private fun parseRecord(record: JSONObject): LyricsResult? {
        if (record.optBoolean("instrumental", false)) return null
        val synced = record.optString("syncedLyrics", "")
        if (synced.isNotEmpty()) {
            val lines = parseLrc(synced)
            if (lines.any { it.text.isNotEmpty() }) return LyricsResult(true, lines)
        }
        val plain = record.optString("plainLyrics", "")
        if (plain.isNotEmpty()) {
            val lines = parsePlainLyrics(plain)
            if (lines.isNotEmpty()) return LyricsResult(false, lines)
        }
        return null
    }

    private fun parseResponse(body: String, durationSec: Int): LyricsResult? {
        val value = runCatching { JSONTokener(body).nextValue() }.getOrNull() ?: return null
        return when (value) {
            is JSONObject -> parseRecord(value)
            is JSONArray -> {
                var best: LyricsResult? = null
                var bestDist = Double.POSITIVE_INFINITY
                for (i in 0 until value.length()) {
                    val record = value.optJSONObject(i) ?: continue
                    val parsed = parseRecord(record) ?: continue
                    val rawDuration = record.optDouble("duration", Double.NaN)
                    val dist = if (durationSec > 0 && !rawDuration.isNaN() && rawDuration >= 0.0) {
                        abs(rawDuration - durationSec.toDouble())
                    } else {
                        Double.POSITIVE_INFINITY
                    }
                    val better = best == null ||
                        (parsed.synced && !best.synced) ||
                        (parsed.synced == best.synced && dist < bestDist)
                    if (better) {
                        best = parsed
                        bestDist = dist
                    }
                }
                best
            }
            else -> null
        }
    }
}
