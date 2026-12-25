package com.flyster67.flyplayer.data

import org.json.JSONArray
import org.json.JSONObject
import java.io.IOException
import java.net.HttpURLConnection
import java.net.URL
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicInteger
import kotlin.math.abs

/**
 * Zero-login Spotify playlist porting, same as desktop spotify_port.rs: read the public embed
 * page, then match every song on YouTube first and SoundCloud second with the same scoring.
 */
object SpotifyPort {
    const val UNSUPPORTED = "Unsupported Spotify link — paste a public Spotify playlist or album URL/URI"
    private const val PRIVATE = "Playlist or album is private or unavailable — make it public to port"
    private const val ID_LEN = 22
    private const val MIN_CONFIDENCE_SCORE = 35
    private const val CONCURRENCY = 3
    private const val MAX_EMBED_BYTES = 4 * 1024 * 1024
    private val MISMATCH_KEYWORDS = listOf("sped up", "slowed", "reverb", "nightcore", "8d", "live", "cover", "karaoke", "reaction")
    private val SPLIT = Regex("""[\s<>"'()\[\]{},;]+""")

    data class EntityRef(val kind: String, val id: String)
    data class SpotifyTrack(val title: String, val artist: String, val durationMs: Long)
    class Result(val name: String, val tracks: List<Track>, val failed: List<String>, val total: Int, val truncated: Boolean, val cancelled: Boolean)

    fun containsLink(raw: String): Boolean {
        val lower = raw.lowercase()
        return listOf("spotify.com", "spotify.link", "spoti.fi", "spotify:", "spotify%3a").any { it in lower }
    }

    private fun urls(raw: String) = raw.split(SPLIT)
        .filter { containsLink(it) }
        .mapNotNull { token ->
            val cleaned = token.trimEnd('.')
            runCatching { URL(if ("://" in cleaned) cleaned else "https://$cleaned") }.getOrNull()
        }
        .filter { it.host in setOf("open.spotify.com", "spotify.link", "spoti.fi") }

    fun shortUrl(raw: String): String? =
        urls(raw).firstOrNull { it.host != "open.spotify.com" && it.path.trim('/').isNotEmpty() }?.toString()

    fun playlistId(raw: String): String? = entityRef(raw)?.takeIf { it.kind == "playlist" }?.id

    fun entityRef(raw: String): EntityRef? {
        val lower = raw.lowercase()
        for (kind in listOf("playlist", "album")) {
            for (prefix in listOf("spotify:$kind:", "spotify%3a$kind%3a")) {
                var index = lower.indexOf(prefix)
                while (index >= 0) {
                    takeId(raw.substring(index + prefix.length))?.let { return EntityRef(kind, it) }
                    index = lower.indexOf(prefix, index + 1)
                }
            }
        }
        for (url in urls(raw).filter { it.host == "open.spotify.com" }) {
            var segments = url.path.trim('/').split('/')
            if (segments.firstOrNull()?.startsWith("intl-") == true) {
                segments = segments.drop(1)
            }
            val ref = when {
                segments.size == 2 && segments[0] in setOf("playlist", "album") -> {
                    segments[0] to segments[1]
                }
                segments.size == 4 && segments[0] == "user" && segments[2] == "playlist" -> {
                    "playlist" to segments[3]
                }
                segments.size == 3 && segments[0] == "embed" && segments[1] in setOf("playlist", "album") -> {
                    segments[1] to segments[2]
                }
                else -> {
                    continue
                }
            }
            if (ref.second.length == ID_LEN) {
                takeId(ref.second)?.let { return EntityRef(ref.first, it) }
            }
        }
        return null
    }

    private fun takeId(text: String): String? {
        if (text.length < ID_LEN) {
            return null
        }
        val candidate = text.substring(0, ID_LEN)
        if (!candidate.all { it in 'a'..'z' || it in 'A'..'Z' || it in '0'..'9' }) {
            return null
        }
        val after = text.getOrNull(ID_LEN)
        if (after != null && !after.isWhitespace() && after !in "/?#\"'<>)],.;}") {
            return null
        }
        return candidate
    }

    private fun open(url: String): HttpURLConnection = (URL(url).openConnection() as HttpURLConnection).apply {
        connectTimeout = 10_000
        readTimeout = 10_000
        setRequestProperty("User-Agent", Online.WEB_USER_AGENT)
        setRequestProperty("Accept", "text/html,application/xhtml+xml")
    }

    private fun resolveEntity(input: String): EntityRef {
        val trimmed = input.trim()
        if (trimmed.length == ID_LEN) {
            takeId(trimmed)?.let { return EntityRef("playlist", it) }
        }
        entityRef(trimmed)?.let { return it }
        val short = shortUrl(trimmed) ?: throw IOException(UNSUPPORTED)
        val connection = open(short)
        try {
            connection.responseCode
            // HttpURLConnection follows same-protocol redirects; the final URL holds the playlist/album id.
            return entityRef(connection.url.toString()) ?: throw IOException(UNSUPPORTED)
        } finally {
            connection.disconnect()
        }
    }

    fun fetch(input: String): Triple<String, List<SpotifyTrack>, Boolean> {
        val ref = resolveEntity(input)
        val connection = open("https://open.spotify.com/embed/${ref.kind}/${ref.id}")
        try {
            when (val code = connection.responseCode) {
                200 -> {
                    // Fall through to read the page.
                }
                401, 403, 404 -> {
                    throw IOException(PRIVATE)
                }
                else -> {
                    throw IOException("Spotify returned HTTP $code")
                }
            }
            val bytes = connection.inputStream.use { stream -> stream.readNBytesCompat(MAX_EMBED_BYTES) }
            return parseEmbed(String(bytes))
        } finally {
            connection.disconnect()
        }
    }

    private fun java.io.InputStream.readNBytesCompat(limit: Int): ByteArray {
        val out = java.io.ByteArrayOutputStream()
        val buffer = ByteArray(16 * 1024)
        while (out.size() < limit) {
            val read = read(buffer, 0, minOf(buffer.size, limit - out.size()))
            if (read < 0) {
                break
            }
            out.write(buffer, 0, read)
        }
        return out.toByteArray()
    }

    /** Pulls the `__NEXT_DATA__` JSON out of the embed page and finds the object with `trackList`. */
    fun parseEmbed(html: String): Triple<String, List<SpotifyTrack>, Boolean> {
        val marker = html.indexOf("__NEXT_DATA__").takeIf { it >= 0 } ?: throw IOException(PRIVATE)
        val tagEnd = html.indexOf('>', marker).takeIf { it >= 0 }?.plus(1) ?: throw IOException(PRIVATE)
        val scriptEnd = html.indexOf("</script>", tagEnd).takeIf { it >= 0 } ?: throw IOException(PRIVATE)
        val root = runCatching { JSONObject(html.substring(tagEnd, scriptEnd).trim()) }.getOrNull() ?: throw IOException(PRIVATE)
        val entity = findEntity(root) ?: throw IOException(PRIVATE)
        val name = firstString(entity, "name", "title") ?: "Spotify Playlist"
        val list = entity.getJSONArray("trackList")
        val tracks = (0 until list.length()).mapNotNull { index ->
            val item = list.optJSONObject(index) ?: return@mapNotNull null
            val title = firstString(item, "title", "name") ?: return@mapNotNull null
            val artist = firstString(item, "subtitle", "artist") ?: joinedArtists(item).orEmpty()
            SpotifyTrack(title, artist, durationMs(item))
        }
        if (tracks.isEmpty()) {
            throw IOException(PRIVATE)
        }
        val total = listOf("totalCount", "trackCount").firstNotNullOfOrNull { key -> entity.optLong(key, -1).takeIf { it >= 0 } }
        val truncated = tracks.size >= 100 || (total != null && total > tracks.size)
        return Triple(name, tracks, truncated)
    }

    private fun findEntity(value: Any?): JSONObject? = when (value) {
        is JSONObject -> {
            if (value.optJSONArray("trackList") != null) {
                value
            } else {
                value.keys().asSequence().firstNotNullOfOrNull { findEntity(value.opt(it)) }
            }
        }
        is JSONArray -> {
            (0 until value.length()).firstNotNullOfOrNull { findEntity(value.opt(it)) }
        }
        else -> {
            null
        }
    }

    private fun firstString(json: JSONObject, vararg keys: String): String? =
        keys.firstNotNullOfOrNull { key ->
            (json.opt(key) as? String)?.replace('\u00a0', ' ')?.trim()?.takeIf { it.isNotEmpty() }
        }

    private fun joinedArtists(item: JSONObject): String? {
        val artists = item.optJSONArray("artists") ?: return null
        val names = (0 until artists.length()).mapNotNull { index ->
            when (val artist = artists.opt(index)) {
                is String -> {
                    artist
                }
                is JSONObject -> {
                    artist.optString("name")
                }
                else -> {
                    null
                }
            }?.replace('\u00a0', ' ')?.trim()?.takeIf { it.isNotEmpty() }
        }
        return names.takeIf { it.isNotEmpty() }?.joinToString(", ")
    }

    private fun durationMs(item: JSONObject): Long {
        for (key in listOf("duration_ms", "duration")) {
            when (val value = item.opt(key)) {
                is Number -> {
                    return value.toLong().coerceAtLeast(0)
                }
                is String -> {
                    value.trim().toLongOrNull()?.let { return it }
                    val parts = value.trim().split(':')
                    if (parts.size >= 2) {
                        val minutes = parts[0].toLongOrNull()
                        val seconds = parts[1].toLongOrNull()
                        if (minutes != null && seconds != null) {
                            return (minutes * 60 + seconds) * 1000
                        }
                    }
                }
            }
        }
        return 0
    }

    /** Desktop `score_candidate`, unchanged. Higher is better. */
    fun score(target: SpotifyTrack, candidate: Track): Int {
        if (candidate.durationSec in 1..34 && target.durationMs >= 45_000) {
            return -1000
        }
        val targetTitle = normalize(target.title)
        val targetArtist = normalize(target.artist)
        val candTitle = normalize(candidate.title)
        // NewPipe gives the uploader as the artist, which desktop scored as artist + uploader.
        val uploader = normalize(candidate.artist)
        var score = 0

        val targetTitleTokens = targetTitle.tokens()
        val candTitleTokens = candTitle.tokens()
        if (targetTitleTokens.isNotEmpty()) {
            val common = targetTitleTokens.count { it in candTitleTokens }
            score += minOf(common * 10, 30)
            if (targetTitleTokens.all { it in candTitleTokens }) {
                score += 15
            }
        }
        if (targetArtist.isNotEmpty()) {
            val haystack = "$uploader $uploader"
            val haystackTokens = haystack.tokens()
            val common = targetArtist.tokens().count { it in haystackTokens }
            score += minOf(common * 8, 16)
            if (haystack.contains(targetArtist)) {
                score += 10
            }
        }
        if (target.durationMs > 0 && candidate.durationSec > 0) {
            val diff = abs(candidate.durationSec * 1000L - target.durationMs)
            score += when {
                diff <= 8_000 -> {
                    25
                }
                diff <= 15_000 -> {
                    12
                }
                diff > 45_000 -> {
                    -20
                }
                else -> {
                    0
                }
            }
        }
        val candText = "${candidate.title} ${candidate.artist}"
        val targetText = target.title.lowercase()
        for (keyword in MISMATCH_KEYWORDS) {
            if (hasKeyword(candText, keyword) && !hasKeyword(targetText, keyword)) {
                score -= 50
            }
        }
        val uploaderLower = candidate.artist.lowercase()
        val titleLower = candidate.title.lowercase()
        if ("topic" in uploaderLower || "official audio" in titleLower || "official audio" in uploaderLower) {
            score += 8
        }
        return score
    }

    private fun String.tokens() = split(' ').filter { it.isNotEmpty() }

    /** Lowercase alphanumerics, drop anything in () or [], collapse whitespace. */
    private fun normalize(input: String): String {
        val out = StringBuilder()
        var depth = 0
        for (ch in input) {
            when {
                ch == '(' || ch == '[' -> {
                    depth++
                }
                ch == ')' || ch == ']' -> {
                    depth = maxOf(0, depth - 1)
                }
                depth > 0 -> {
                    // Inside brackets: "(Remastered 2011)" etc. is ignored.
                }
                ch.isLetterOrDigit() -> {
                    out.append(ch.lowercaseChar())
                }
                else -> {
                    out.append(' ')
                }
            }
        }
        return out.toString().tokens().joinToString(" ")
    }

    private fun hasKeyword(text: String, keyword: String): Boolean {
        val normalized = text.map { if (it.isLetterOrDigit()) it.lowercaseChar() else ' ' }.joinToString("")
        return " ${normalized.tokens().joinToString(" ")} ".contains(" $keyword ")
    }

    private fun bestMatch(target: SpotifyTrack, candidates: List<Track>): Track? =
        candidates.map { it to score(target, it) }
            .filter { it.second >= MIN_CONFIDENCE_SCORE }
            .maxByOrNull { it.second }
            ?.first

    /** YouTube first ("artist title audio"), then SoundCloud ("artist title"); top 4 results each, like desktop. */
    private fun match(target: SpotifyTrack): Track? {
        val base = listOf(target.artist.trim(), target.title.trim()).filter { it.isNotEmpty() }.joinToString(" ")
        val youtube = runCatching { Online.search(OnlineSource.YouTube, "$base audio").tracks.take(4) }.getOrDefault(emptyList())
        bestMatch(target, youtube)?.let { return it }
        val soundcloud = runCatching { Online.search(OnlineSource.SoundCloud, base).tracks.take(4) }.getOrDefault(emptyList())
        return bestMatch(target, soundcloud)
    }

    /** Ports the playlist with 3 workers (desktop CONCURRENCY), keeping Spotify's song order. */
    fun port(input: String, cancel: AtomicBoolean, onProgress: (name: String, done: Int, total: Int) -> Unit): Result {
        val (name, targets, truncated) = fetch(input)
        val total = targets.size
        onProgress(name, 0, total)
        val matched = arrayOfNulls<Track>(total)
        val failed = arrayOfNulls<String>(total)
        val done = AtomicInteger()
        val pool = Executors.newFixedThreadPool(CONCURRENCY)
        try {
            targets.forEachIndexed { index, target ->
                pool.execute {
                    if (cancel.get()) {
                        return@execute
                    }
                    val track = match(target)
                    if (track != null) {
                        matched[index] = track
                    } else {
                        failed[index] = "${target.artist} — ${target.title}"
                    }
                    onProgress(name, done.incrementAndGet(), total)
                }
            }
            pool.shutdown()
            while (!pool.awaitTermination(200, TimeUnit.MILLISECONDS)) {
                if (cancel.get()) {
                    pool.shutdownNow()
                }
            }
        } finally {
            pool.shutdownNow()
        }
        return Result(name, matched.filterNotNull().distinctBy { it.id }, failed.filterNotNull(), total, truncated, cancel.get())
    }

    /** Desktop `unique_playlist_name`: "Name", "Name (2)", "Name (3)"... */
    fun uniqueName(base: String, existing: List<String>): String {
        val name = base.trim().ifEmpty { "Spotify Playlist" }
        if (name !in existing) {
            return name
        }
        var suffix = 2
        while ("$name ($suffix)" in existing) {
            suffix++
        }
        return "$name ($suffix)"
    }
}
