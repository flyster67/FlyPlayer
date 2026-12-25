package com.flyster67.flyplayer.data

import android.content.Context
import android.net.Uri
import org.json.JSONArray
import java.io.FileInputStream
import java.nio.ByteBuffer
import java.util.Base64
import java.util.Locale

/**
 * Desktop-compatible `GP1:` playlist share codes (playlist_share.rs): base64url without padding
 * of `[name, [entry...]]`. Local songs travel as size + FNV-1a fingerprint, never as a path.
 */
object ShareCode {
    private const val PREFIX = "GP1:"
    private const val MAX_CODE_BYTES = 256 * 1024
    private const val MAX_DECODED_BYTES = 512 * 1024

    class Imported(val name: String, val tracks: List<Track>, val skipped: List<String>)

    /** Exports online track URLs as a plain newline-separated list (local tracks are omitted). */
    fun exportPlainUrls(playlist: Playlist): String = playlist.tracks
        .asSequence()
        .filter { track ->
            !track.isLocal && (
                track.url.startsWith("http://", ignoreCase = true) ||
                    track.url.startsWith("https://", ignoreCase = true)
                )
        }
        .map { it.url.trim() }
        .distinct()
        .joinToString("\n")

    fun encode(context: Context, playlist: Playlist): String =
        encodeWithFingerprints(playlist) { fingerprint(context, Uri.parse(it.url)) }

    fun encodeWithFingerprints(playlist: Playlist, fingerprinter: (Track) -> Pair<Long, String>): String {
        val entries = JSONArray()
        playlist.tracks.forEach { track ->
            if (track.isLocal) {
                val (size, fingerprint) = runCatching { fingerprinter(track) }.getOrDefault(0L to "")
                entries.put(JSONArray(listOf("", track.title, "", "", "", track.durationSec, "local", size, fingerprint)))
            } else {
                val source = if (track.source.equals(Track.SOURCE_SOUNDCLOUD, ignoreCase = true)) "soundcloud" else "ytmusic"
                entries.put(JSONArray(listOf(track.id, track.title, track.artist, track.url, track.artUrl, track.durationSec, source)))
            }
        }
        val json = JSONArray().put(playlist.name).put(entries).toString()
        return PREFIX + Base64.getUrlEncoder().withoutPadding().encodeToString(json.toByteArray(Charsets.UTF_8))
    }

    /** Throws IllegalArgumentException with a user-facing message when the text isn't a valid code. */
    fun decode(context: Context, text: String, library: List<Track>): Imported =
        decodeWithFingerprints(text, library) { fingerprint(context, Uri.parse(it.url)).second }

    fun decodeWithFingerprints(text: String, library: List<Track>, fingerprinter: (Track) -> String): Imported {
        val compact = text.filterNot { it.isWhitespace() || it == '=' }
        require(compact.startsWith(PREFIX, ignoreCase = true)) { "Paste a GP1: share code" }
        require(compact.length <= MAX_CODE_BYTES) { "Share code is too large" }
        val bytes = try {
            Base64.getUrlDecoder().decode(compact.substring(PREFIX.length))
        } catch (e: IllegalArgumentException) {
            throw IllegalArgumentException("Share code is damaged")
        }
        require(bytes.size <= MAX_DECODED_BYTES) { "Share code is too large" }
        val root = try {
            JSONArray(String(bytes, Charsets.UTF_8))
        } catch (e: Exception) {
            throw IllegalArgumentException("Share code is damaged")
        }

        val name = root.optString(0).trim().ifEmpty { "Imported Playlist" }
        val entries = root.optJSONArray(1) ?: JSONArray()
        val tracks = mutableListOf<Track>()
        val skipped = mutableListOf<String>()
        val fingerprints = mutableMapOf<String, String>()
        for (i in 0 until entries.length()) {
            val entry = entries.optJSONArray(i) ?: continue
            require(entry.length() >= 7) { "Share code entry ${i + 1} is incomplete" }
            val title = entry.optString(1)
            val duration = entry.optInt(5)
            when (entry.optString(6).lowercase()) {
                "local" -> {
                    val size = entry.optLong(7)
                    val wanted = entry.optString(8)
                    // Cheap size filter first; fingerprint only the few files that match it.
                    val match = library.firstOrNull { candidate ->
                        size > 0 && candidate.sizeBytes == size && wanted.isNotEmpty() &&
                            fingerprints.getOrPut(candidate.url) {
                                runCatching { fingerprinter(candidate) }.getOrDefault("")
                            } == wanted
                    }
                    if (match != null) {
                        tracks += match
                    } else {
                        skipped += title.filterNot { it.isISOControl() }
                    }
                }
                "soundcloud", "ytmusic", "youtube" -> {
                    val url = entry.optString(3)
                    require(url.startsWith("http://") || url.startsWith("https://")) { "Share code has an invalid link" }
                    val isSoundCloud = entry.optString(6).equals("soundcloud", ignoreCase = true)
                    tracks += Track(
                        id = entry.optString(0).ifEmpty { url },
                        title = title,
                        artist = entry.optString(2),
                        url = url,
                        artUrl = entry.optString(4),
                        durationSec = duration,
                        source = if (isSoundCloud) Track.SOURCE_SOUNDCLOUD else "YouTube",
                    )
                }
                else -> {
                    throw IllegalArgumentException("Share code has an unknown source")
                }
            }
        }
        return Imported(name, tracks.distinctBy { it.id }, skipped)
    }

    fun fingerprintBytes(bytes: ByteArray): Pair<Long, String> {
        val size = bytes.size
        var hash = -0x340d631b7bdddcdbL // 0xcbf29ce484222325
        fun mix(byte: Int) {
            hash = (hash xor (byte.toLong() and 0xff)) * 0x100000001b3L
        }
        fun hashRange(offset: Int, length: Int) {
            for (i in offset until offset + length) {
                mix(bytes[i].toInt())
            }
        }
        if (size <= 196_608) {
            hashRange(0, size)
        } else {
            hashRange(0, 65_536)
            hashRange(size / 2 - 32_768, 65_536)
            hashRange(size - 65_536, 65_536)
            for (shift in 0 until 64 step 8) {
                mix((size.toLong() ushr shift).toInt())
            }
        }
        return size.toLong() to "%016x".format(Locale.US, hash)
    }

    /**
     * Desktop local.rs `compute_file_fingerprint`: FNV-1a 64 over the whole file up to 192 KiB,
     * else over three 64 KiB windows (start, middle, end) followed by the size as u64 LE.
     */
    fun fingerprint(context: Context, uri: Uri): Pair<Long, String> {
        val descriptor = context.contentResolver.openFileDescriptor(uri, "r") ?: throw IllegalStateException("Can't open $uri")
        descriptor.use { fd ->
            FileInputStream(fd.fileDescriptor).channel.use { channel ->
                val size = channel.size()
                var hash = -0x340d631b7bdddcdbL // 0xcbf29ce484222325
                fun mix(byte: Int) {
                    hash = (hash xor (byte.toLong() and 0xff)) * 0x100000001b3L
                }
                fun hashRange(offset: Long, length: Int, buffer: ByteBuffer) {
                    buffer.clear()
                    buffer.limit(length)
                    channel.position(offset)
                    while (buffer.hasRemaining() && channel.read(buffer) > 0) {
                        // Keep reading: one read() may return fewer bytes than asked.
                    }
                    buffer.flip()
                    while (buffer.hasRemaining()) {
                        mix(buffer.get().toInt())
                    }
                }
                if (size <= 196_608) {
                    val length = size.toInt()
                    hashRange(0, length, ByteBuffer.allocate(length))
                } else {
                    val buffer = ByteBuffer.allocate(65_536)
                    hashRange(0, 65_536, buffer)
                    hashRange(size / 2 - 32_768, 65_536, buffer)
                    hashRange(size - 65_536, 65_536, buffer)
                    for (shift in 0 until 64 step 8) {
                        mix((size ushr shift).toInt())
                    }
                }
                return size to "%016x".format(Locale.US, hash)
            }
        }
    }
}
