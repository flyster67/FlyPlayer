package com.flyster67.flyplayer.data

import org.json.JSONArray
import org.json.JSONObject
import org.json.JSONTokener
import java.net.URI
import java.net.URLDecoder

/** What the Import box holds, in desktop `extract_from_text` priority order plus plain URL-per-line lists. */
sealed interface ImportText {
    data class ShareCodeText(val code: String) : ImportText
    data class Spotify(val input: String) : ImportText
    data class YouTubePlaylist(val playlistId: String) : ImportText
    data class SoundCloudSet(val url: String) : ImportText
    data class Url(val url: String) : ImportText
    data class UrlList(val urls: List<String>) : ImportText
    data class Json(val name: String, val tracks: List<Track>, val skipped: List<String>) : ImportText

    companion object {
        const val MAX_IMPORT_BYTES = 256 * 1024
        const val MAX_URL_LINES = 500
        private val SHARE_CODE = Regex("GP1:[A-Za-z0-9_=-]+", RegexOption.IGNORE_CASE)
        private val URL = Regex("""https?://[^\s<>"']+""")

        /**
         * Parses a plain newline-separated list of http(s) URLs, ignoring blank lines and `#` comments.
         * Returns null when any non-comment line isn't a standalone URL.
         */
        fun parseUrlLines(raw: String): List<String>? {
            if (raw.toByteArray(Charsets.UTF_8).size > MAX_IMPORT_BYTES) {
                throw IllegalArgumentException("Import text is too large (max 256 KB)")
            }
            val urls = LinkedHashSet<String>()
            var nonCommentCount = 0
            for (line in raw.lineSequence()) {
                val trimmed = line.trim()
                if (trimmed.isEmpty() || trimmed.startsWith("#")) {
                    continue
                }
                nonCommentCount++
                if (nonCommentCount > MAX_URL_LINES) {
                    throw IllegalArgumentException("Too many links (max $MAX_URL_LINES)")
                }
                if (!(trimmed.startsWith("http://", ignoreCase = true) || trimmed.startsWith("https://", ignoreCase = true))) {
                    return null
                }
                if (trimmed.any { it.isWhitespace() }) {
                    return null
                }
                val cleaned = trimmed.trimEnd(')', ',', '.', ';', ']', '}', '>', '"', '\'')
                if (cleaned.length <= "https://".length) {
                    return null
                }
                urls.add(cleaned)
            }
            return urls.takeIf { it.isNotEmpty() }?.toList()
        }

        /** Throws IllegalArgumentException with a user-facing message when nothing usable is found. */
        fun classify(raw: String): ImportText {
            if (raw.toByteArray(Charsets.UTF_8).size > MAX_IMPORT_BYTES) {
                throw IllegalArgumentException("Import text is too large (max 256 KB)")
            }
            SHARE_CODE.find(raw)?.let { return ShareCodeText(it.value) }
            val lines = parseUrlLines(raw)
            if (lines != null && lines.size >= 2) {
                return UrlList(lines)
            }
            if (SpotifyPort.entityRef(raw) != null || SpotifyPort.shortUrl(raw) != null) {
                return Spotify(raw)
            }
            require(!SpotifyPort.containsLink(raw)) { SpotifyPort.UNSUPPORTED }
            if (lines != null && lines.size == 1) {
                return classifyUrl(lines[0])
            }

            val json = findJson(raw)
            val url = URL.findAll(raw)
                // A link inside pasted JSON belongs to a track, not to a playlist to import.
                .firstOrNull { json == null || it.range.first < json.first }
                ?.value?.trimEnd(')', ',', '.', ';', ']', '}', '>', '"', '\'')
            if (url != null) {
                return classifyUrl(url)
            }
            json?.second?.let { return it }
            throw IllegalArgumentException("Paste a YouTube, SoundCloud or Spotify playlist, GP1: code, or links (one per line)")
        }

        private fun classifyUrl(url: String): ImportText {
            val uri = runCatching { URI(url) }.getOrNull() ?: return Url(url)
            val host = uri.host?.lowercase()?.removePrefix("www.")?.removePrefix("m.")
            if ((host in setOf("youtube.com", "music.youtube.com") && uri.path in setOf("/playlist", "/watch")) || host == "youtu.be") {
                val id = uri.rawQuery.orEmpty().split('&').firstNotNullOfOrNull { part ->
                    val pair = part.split('=', limit = 2)
                    if (pair.size != 2 || pair[0] != "list") null else
                        runCatching { URLDecoder.decode(pair[1], "UTF-8") }.getOrNull()
                            ?.takeIf { it.matches(Regex("[A-Za-z0-9_-]+")) }
                }
                if (id != null) return YouTubePlaylist(id)
            }
            if ((host == "soundcloud.com" && uri.path.orEmpty().matches(Regex("/[^/]+/sets/[^/]+/?"))) ||
                (host == "on.soundcloud.com" && uri.path.orEmpty().matches(Regex("/[^/]+/?")))) {
                return SoundCloudSet(url)
            }
            return Url(url)
        }

        /** First `{...}` with "tracks" or `[...]` of tracks; returns its start index and parsed result. */
        private fun findJson(raw: String): Pair<Int, Json>? {
            raw.forEachIndexed { index, ch ->
                if (ch != '{' && ch != '[') {
                    return@forEachIndexed
                }
                val value = runCatching { JSONTokener(raw.substring(index)).nextValue() }.getOrNull()
                val parsed = when {
                    value is JSONObject && value.has("tracks") -> {
                        tracksFrom(value.optString("name").trim().ifEmpty { "Imported Playlist" }, value.optJSONArray("tracks") ?: JSONArray(), keepLocalNames = true)
                    }
                    value is JSONArray -> {
                        tracksFrom("Imported Playlist", value, keepLocalNames = false)
                    }
                    else -> {
                        null
                    }
                }
                if (parsed != null) {
                    return index to parsed
                }
            }
            return null
        }

        /** Desktop sanitize: only local/soundcloud/youtube sources, remote links must be http(s). */
        private fun tracksFrom(name: String, array: JSONArray, keepLocalNames: Boolean): Json? {
            val tracks = mutableListOf<Track>()
            val skipped = mutableListOf<String>()
            for (index in 0 until array.length()) {
                val json = array.optJSONObject(index) ?: return null
                val track = Track.fromJson(json)
                when (track.source.lowercase()) {
                    "local" -> {
                        // Paths from another computer can't be matched; desktop reports them as not transferred.
                        if (keepLocalNames) {
                            skipped += track.title.filterNot { it.isISOControl() }
                        }
                    }
                    "soundcloud", "youtube", "ytmusic" -> {
                        if (!track.url.startsWith("http://") && !track.url.startsWith("https://")) {
                            return null
                        }
                        val source = if (track.source.equals("soundcloud", ignoreCase = true)) Track.SOURCE_SOUNDCLOUD else Track.SOURCE_YOUTUBE
                        tracks += track.copy(source = source)
                    }
                    else -> {
                        return null
                    }
                }
            }
            return Json(name, tracks.distinctBy { it.id }, skipped)
        }
    }
}
