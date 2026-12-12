package com.flyster67.flyplayer.data

import org.json.JSONArray
import org.json.JSONObject
import org.json.JSONTokener

/** What the Import box holds, in desktop `extract_from_text` priority order. */
sealed interface ImportText {
    data class ShareCodeText(val code: String) : ImportText
    data class Spotify(val input: String) : ImportText
    data class Url(val url: String) : ImportText
    data class Json(val name: String, val tracks: List<Track>, val skipped: List<String>) : ImportText

    companion object {
        private val SHARE_CODE = Regex("GP1:[A-Za-z0-9_=-]+", RegexOption.IGNORE_CASE)
        private val URL = Regex("""https?://[^\s<>"']+""")

        /** Throws IllegalArgumentException with the desktop's message when nothing usable is found. */
        fun classify(raw: String): ImportText {
            SHARE_CODE.find(raw)?.let { return ShareCodeText(it.value) }
            if (SpotifyPort.playlistId(raw) != null || SpotifyPort.shortUrl(raw) != null) {
                return Spotify(raw)
            }
            require(!SpotifyPort.containsLink(raw)) { SpotifyPort.UNSUPPORTED }

            val json = findJson(raw)
            val url = URL.findAll(raw)
                // A link inside pasted JSON belongs to a track, not to a playlist to import.
                .firstOrNull { json == null || it.range.first < json.first }
                ?.value?.trimEnd(')', ',', '.', ';', ']', '}', '>', '"', '\'')
            if (url != null) {
                return Url(url)
            }
            json?.second?.let { return it }
            throw IllegalArgumentException("no share code, URL, or playlist JSON found")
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
