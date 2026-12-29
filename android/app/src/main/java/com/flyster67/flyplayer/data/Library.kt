package com.flyster67.flyplayer.data

import android.content.ContentUris
import android.content.Context
import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.media.MediaMetadataRetriever
import android.net.Uri
import android.provider.MediaStore
import android.util.AtomicFile
import androidx.documentfile.provider.DocumentFile
import androidx.media3.common.MediaItem
import androidx.media3.common.MediaMetadata
import org.json.JSONArray
import org.json.JSONObject
import java.io.File
import java.io.IOException
import java.io.FileNotFoundException
import java.nio.file.Files
import java.nio.file.LinkOption
import android.util.JsonReader
import android.util.JsonToken
import java.security.MessageDigest

/** Same fields as the desktop `Track` (types.rs) so favorites/playlists JSON stays interchangeable. */
data class Track(
    val id: String,
    val title: String,
    val artist: String,
    val url: String,
    val artUrl: String,
    val durationSec: Int,
    val source: String,
    // Not persisted: only used to match GP1 local share entries by size before fingerprinting.
    val sizeBytes: Long = 0,
    val channelId: String? = null,
    val channelUrl: String? = null,
) {
    val isLocal get() = source.equals(SOURCE_LOCAL, ignoreCase = true)

    @androidx.annotation.OptIn(androidx.media3.common.util.UnstableApi::class)
    fun toMediaItem(): MediaItem = MediaItem.Builder()
        .setMediaId(id)
        .setUri(url)
        // Media3 drops the URI when the item crosses to the service; this copy survives it.
        .setRequestMetadata(MediaItem.RequestMetadata.Builder().setMediaUri(Uri.parse(url)).build())
        .setMediaMetadata(
            MediaMetadata.Builder()
                .setTitle(title)
                .setArtist(artist)
                .setDurationMs(durationSec.takeIf { it > 0 }?.times(1000L))
                .setArtworkUri(artUrl.takeIf { it.isNotEmpty() }?.let(Uri::parse))
                .build()
        )
        .build()

    fun toJson(): JSONObject = JSONObject()
        .put("id", id)
        .put("title", title)
        .put("artist", artist)
        .put("url", url)
        .put("art_url", artUrl)
        .put("duration", durationSec)
        .put("source", source)
        .apply {
            channelId?.trim()?.takeIf { it.isNotEmpty() }?.let { put("channel_id", it) }
            channelUrl?.trim()?.takeIf { it.isNotEmpty() }?.let { put("channel_url", it) }
        }

    companion object {
        const val SOURCE_LOCAL = "Local"
        const val SOURCE_SOUNDCLOUD = "SoundCloud"
        const val SOURCE_YOUTUBE = "YouTube"

        fun local(uri: String, title: String, artist: String, durationSec: Int, sizeBytes: Long) =
            Track(uri, title, artist, uri, "", durationSec, SOURCE_LOCAL, sizeBytes)

        fun fromJson(json: JSONObject): Track {
            val url = json.optString("url")
            return Track(
                id = json.optString("id").ifEmpty { url },
                title = json.optString("title"),
                artist = json.optString("artist"),
                url = url.ifEmpty { json.optString("id") },
                artUrl = json.optString("art_url").ifEmpty { json.optString("artUrl") },
                durationSec = json.optInt("duration"),
                source = json.optString("source").ifEmpty { SOURCE_LOCAL },
                channelId = json.optString("channel_id").trim().ifEmpty { null },
                channelUrl = json.optString("channel_url").trim().ifEmpty { null },
            )
        }
    }
}

data class Playlist(val id: String, val name: String, val tracks: List<Track>)

private val AUDIO_EXTENSIONS = setOf("mp3", "m4a", "mp4", "flac", "wav", "ogg", "opus", "aac")

/** Mirrors desktop local.rs: "Artist - Title" filenames split on " - ", otherwise artist is "Local". */
private fun trackFromFileName(id: String, fileName: String, sizeBytes: Long): Track {
    val stem = fileName.substringBeforeLast('.')
    val parts = stem.split(" - ", limit = 2)
    return if (parts.size == 2) {
        Track.local(id, parts[1].trim(), parts[0].trim(), 0, sizeBytes)
    } else {
        Track.local(id, stem, "Local", 0, sizeBytes)
    }
}

fun scanMediaStore(context: Context): List<Track> {
    val collection = MediaStore.Audio.Media.EXTERNAL_CONTENT_URI
    val projection = arrayOf(
        MediaStore.Audio.Media._ID,
        MediaStore.Audio.Media.TITLE,
        MediaStore.Audio.Media.ARTIST,
        MediaStore.Audio.Media.DURATION,
        MediaStore.Audio.Media.SIZE,
    )
    val tracks = mutableListOf<Track>()
    // Without READ_MEDIA_AUDIO / READ_EXTERNAL_STORAGE the query throws on Android 8-9; SAF folders still work.
    val cursor = try {
        context.contentResolver.query(collection, projection, "${MediaStore.Audio.Media.IS_MUSIC} != 0", null, null)
    } catch (e: SecurityException) {
        null
    }
    cursor?.use { cursor ->
        val idCol = cursor.getColumnIndexOrThrow(MediaStore.Audio.Media._ID)
        val titleCol = cursor.getColumnIndexOrThrow(MediaStore.Audio.Media.TITLE)
        val artistCol = cursor.getColumnIndexOrThrow(MediaStore.Audio.Media.ARTIST)
        val durationCol = cursor.getColumnIndexOrThrow(MediaStore.Audio.Media.DURATION)
        val sizeCol = cursor.getColumnIndexOrThrow(MediaStore.Audio.Media.SIZE)
        while (cursor.moveToNext()) {
            val uri = ContentUris.withAppendedId(collection, cursor.getLong(idCol))
            val artist = cursor.getString(artistCol)
            tracks += Track.local(
                uri = uri.toString(),
                title = cursor.getString(titleCol) ?: "Unknown",
                // MediaStore reports missing tags as "<unknown>".
                artist = if (artist.isNullOrBlank() || artist == MediaStore.UNKNOWN_STRING) "Local" else artist,
                durationSec = (cursor.getLong(durationCol) / 1000).toInt(),
                sizeBytes = cursor.getLong(sizeCol),
            )
        }
    }
    return tracks
}

/** Folders the user granted via the Storage Access Framework; covers files MediaStore skips (e.g. .mp4 audio). */
fun scanPickedFolders(context: Context): List<Track> =
    context.contentResolver.persistedUriPermissions
        .filter { it.isReadPermission }
        .flatMap { permission ->
            // ponytail: DocumentFile does one query per child → switch to DocumentsContract cursor walk if huge folders feel slow
            DocumentFile.fromTreeUri(context, permission.uri)?.let { walk(it) } ?: emptyList()
        }

private fun walk(dir: DocumentFile): List<Track> = dir.listFiles().flatMap { file ->
    val name = file.name.orEmpty()
    when {
        file.isDirectory -> {
            walk(file)
        }
        file.type?.startsWith("audio/") == true || name.substringAfterLast('.').lowercase() in AUDIO_EXTENSIONS -> {
            listOf(trackFromFileName(file.uri.toString(), name, file.length()))
        }
        else -> {
            emptyList()
        }
    }
}

/** favorites.json / playlists.json in the desktop's root-array format, written atomically (tmp + rename). */
// FileNotFoundException also covers permissions and directories. Only confirmed absence is empty.
internal fun readStoredJson(file: File): String? {
    val bytes = try {
        AtomicFile(file).openRead().use { it.readBytes() }
    } catch (e: FileNotFoundException) {
        if (Files.notExists(file.toPath(), LinkOption.NOFOLLOW_LINKS) &&
            Files.notExists(File(file.path + ".bak").toPath(), LinkOption.NOFOLLOW_LINKS)
        ) return null
        throw e
    }
    val text = bytes.decodeToString(throwOnInvalidSequence = true).trim()
    // JSONObject alone accepts a valid prefix followed by trailing garbage.
    JsonReader(text.reader()).use {
        it.skipValue()
        require(it.peek() == JsonToken.END_DOCUMENT)
    }
    return text
}

private fun storedTrack(json: JSONObject): Track {
    require(listOf("id", "url").any { (json.opt(it) as? String)?.isNotBlank() == true })
    return Track.fromJson(json)
}

// Android AtomicFile can log a failed rename without throwing. Check the committed bytes too.
private fun writeJson(file: File, json: String) {
    if (file.exists() && !file.isFile) throw IOException("Invalid file: " + file.name)
    val bytes = json.toByteArray()
    val atomic = AtomicFile(file)
    val output = atomic.startWrite()
    try {
        output.write(bytes)
        output.fd.sync()
        atomic.finishWrite(output)
    } catch (e: Exception) {
        atomic.failWrite(output)
        throw e
    }
    if (!file.readBytes().contentEquals(bytes)) throw IOException("Couldn't commit " + file.name)
}

private fun checkWritable(file: File, loadFailed: Boolean) {
    if (loadFailed) throw IOException("Unreadable " + file.name + ". Repair the file and reopen FlyPlayer.")
}

class LibraryStore(private val dir: File) {
    private val failedLoads = mutableSetOf<File>()
    private val favoritesFile = File(dir, "favorites.json")
    private val playlistsFile = File(dir, "playlists.json")
    private var playlistsLoaded = false
    private val recentsFile = File(dir, "recent_soundcloud.json")

    // Dedupe on load: desktop files may repeat a track, and list keys / id-based edits need unique ids.
    fun loadFavorites(): List<Track> = readArray(favoritesFile, "favorites") { storedTrack(it) }
        .filter { it.id.isNotEmpty() }
        .distinctBy { it.id }

    /** Desktop "recent mix": shown on the SoundCloud tab while the search box is empty. */
    fun loadRecents(): List<Track> = readArray(recentsFile, "tracks") { storedTrack(it) }.distinctBy { it.id }

    fun saveRecents(tracks: List<Track>): Result<Unit> = runCatching {
        write(recentsFile, JSONArray(tracks.map { it.toJson() }))
    }

    fun loadPlaylists(): List<Playlist> = readArray(playlistsFile, "playlists") { json ->
        val tracks = json.getJSONArray("tracks")
        Playlist(
            id = json.optString("id"),
            name = json.optString("name"),
            tracks = (0 until tracks.length())
                .map { storedTrack(tracks.getJSONObject(it)) }
                .filter { it.id.isNotEmpty() }
                .distinctBy { it.id },
        )
    }.mapIndexed { index, playlist ->
        if (playlist.id.isEmpty()) {
            playlist.copy(id = "imported-$index")
        } else {
            playlist
        }
    }.distinctBy { it.id }.also { playlistsLoaded = true }

    fun saveFavorites(tracks: List<Track>): Result<Unit> = runCatching {
        write(favoritesFile, JSONArray(tracks.map { it.toJson() }))
    }

    fun savePlaylists(playlists: List<Playlist>): Result<Unit> = runCatching {
        if (!playlistsLoaded) loadPlaylists()
        write(playlistsFile, JSONArray(playlists.map { playlist ->
            JSONObject()
                .put("id", playlist.id)
                .put("name", playlist.name)
                .put("tracks", JSONArray(playlist.tracks.map { it.toJson() }))
        }))
    }

    /** Root array, or the older desktop shape `{"<wrapperKey>": [...]}`. */
    private fun <T> readArray(file: File, wrapperKey: String, parse: (JSONObject) -> T): List<T> {
        return try {
            val text = readStoredJson(file) ?: return emptyList<T>().also { failedLoads.remove(file) }
            val array = if (text.startsWith("{")) {
                val root = JSONObject(text)
                val key = if (wrapperKey == "favorites" && !root.has(wrapperKey)) "tracks" else wrapperKey
                root.getJSONArray(key)
            } else {
                JSONArray(text)
            }
            (0 until array.length()).map { parse(array.getJSONObject(it)) }.also { failedLoads.remove(file) }
        } catch (_: Exception) {
            failedLoads.add(file)
            emptyList()
        }
    }

    private fun write(file: File, json: JSONArray) {
        checkWritable(file, file in failedLoads)
        writeJson(file, json.toString(2))
    }
}

enum class PlaylistSortMode(val label: String) {
    Order("Order"),
    Title("Title"),
    Artist("Artist"),
    Duration("Time");

    fun next(): PlaylistSortMode = entries[(ordinal + 1) % entries.size]
}

fun sortTracks(tracks: List<Track>, mode: PlaylistSortMode): List<Track> = when (mode) {
    PlaylistSortMode.Order -> tracks.toList()
    PlaylistSortMode.Title -> tracks.sortedWith(compareBy(String.CASE_INSENSITIVE_ORDER) { it.title })
    PlaylistSortMode.Artist -> tracks.sortedWith(
        compareBy<Track, String>(String.CASE_INSENSITIVE_ORDER) { it.artist }
            .thenBy(String.CASE_INSENSITIVE_ORDER) { it.title }
    )
    PlaylistSortMode.Duration -> tracks.sortedWith(
        compareBy<Track> { it.durationSec }.thenBy(String.CASE_INSENSITIVE_ORDER) { it.title }
    )
}

fun moveTrack(tracks: List<Track>, fromIndex: Int, toIndex: Int): List<Track> {
    if (fromIndex !in tracks.indices || toIndex !in tracks.indices || fromIndex == toIndex) return tracks
    return tracks.toMutableList().apply { add(toIndex, removeAt(fromIndex)) }
}

fun dedupTracks(tracks: List<Track>): List<Track> = tracks.distinctBy { it.id }

fun matchesFilter(track: Track, query: String): Boolean {
    val trimmed = query.trim()
    return trimmed.isEmpty() || track.title.contains(trimmed, ignoreCase = true) ||
        track.artist.contains(trimmed, ignoreCase = true)
}

data class LocalMetadataOverride(
    val title: String,
    val artist: String,
    val album: String,
    val coverPath: String = "",
)

data class EditableLocalTags(
    val title: String,
    val artist: String,
    val album: String,
    val coverPath: String = "",
)

// ponytail: Overlay metadata avoids Scoped Storage failures across formats.
class LocalMetadataStore(private val dir: File) {
    private val overridesFile = File(dir, "local_metadata_overrides.json")
    private val coversDir = File(dir, "covers")

    fun loadAll(): Map<String, LocalMetadataOverride> = synchronized(metadataLock) {
        try { readOverrides() } catch (_: Exception) { emptyMap() }
    }

    private fun readOverrides(): Map<String, LocalMetadataOverride> {
        val json = JSONObject(readStoredJson(overridesFile) ?: return emptyMap())
        return buildMap {
            val keys = json.keys()
            while (keys.hasNext()) {
                val trackId = keys.next()
                val value = json.getJSONObject(trackId)
                require(listOf("title", "artist", "album", "coverPath").all { !value.has(it) || value.opt(it) is String })
                put(
                    trackId,
                    LocalMetadataOverride(
                        title = value.optString("title"),
                        artist = value.optString("artist"),
                        album = value.optString("album"),
                        coverPath = value.optString("coverPath"),
                    ),
                )
            }
        }
    }

    fun saveOverride(trackId: String, override: LocalMetadataOverride) = updateOverride(trackId) { override }

    fun updateOverride(trackId: String, update: (LocalMetadataOverride?) -> LocalMetadataOverride) = synchronized(metadataLock) {
        val overrides = readOverrides().toMutableMap()
        overrides[trackId] = update(overrides[trackId])
        writeAll(overrides)
    }

    fun clearOverride(trackId: String) = synchronized(metadataLock) {
        val overrides = readOverrides().toMutableMap()
        if (overrides.remove(trackId) != null) writeAll(overrides)
    }

    fun applyTo(tracks: List<Track>): List<Track> = applyTo(tracks, loadAll())

    fun applyTo(tracks: List<Track>, overrides: Map<String, LocalMetadataOverride>): List<Track> =
        tracks.map { track ->
            val override = overrides[track.id] ?: return@map track
            track.copy(
                title = override.title.takeIf { it.isNotBlank() } ?: track.title,
                artist = override.artist.takeIf { it.isNotBlank() } ?: track.artist,
                artUrl = if (override.coverPath.isNotEmpty() && File(override.coverPath).exists()) {
                    "file://${override.coverPath}"
                } else {
                    track.artUrl
                },
            )
        }

    fun readLazyEditableTags(context: Context, track: Track): EditableLocalTags {
        val override = loadAll()[track.id]
        var title = override?.title.orEmpty()
        var artist = override?.artist.orEmpty()
        var album = override?.album.orEmpty()

        if (title.isBlank() || artist.isBlank() || album.isBlank()) {
            val retriever = MediaMetadataRetriever()
            try {
                retriever.setDataSource(context, Uri.parse(track.url))
                if (title.isBlank()) title = retriever.extractMetadata(MediaMetadataRetriever.METADATA_KEY_TITLE).orEmpty()
                if (artist.isBlank()) artist = retriever.extractMetadata(MediaMetadataRetriever.METADATA_KEY_ARTIST).orEmpty()
                if (album.isBlank()) album = retriever.extractMetadata(MediaMetadataRetriever.METADATA_KEY_ALBUM).orEmpty()
            } catch (_: Exception) {
                // Some content URIs are not accessible through Scoped Storage.
            } finally {
                retriever.release()
            }
        }

        return EditableLocalTags(
            title = title.ifBlank { track.title },
            artist = artist.ifBlank { track.artist },
            album = album.ifBlank { "" },
            coverPath = override?.coverPath.orEmpty(),
        )
    }

    fun importCoverImage(context: Context, trackId: String, sourceUri: Uri): String? {
        return try {
            if (!coversDir.exists() && !coversDir.mkdirs()) return null
            val fileName = MessageDigest.getInstance("SHA-256")
                .digest(trackId.toByteArray(Charsets.UTF_8))
                .joinToString("") { it.toUByte().toString(16).padStart(2, '0') } + ".img"
            val destination = File(coversDir, fileName)
            val decoded = decodeDownsampledCover(context, sourceUri)
            if (decoded != null) {
                val atomic = AtomicFile(destination)
                val output = atomic.startWrite()
                try {
                    val format = if (decoded.hasAlpha()) Bitmap.CompressFormat.PNG else Bitmap.CompressFormat.JPEG
                    if (!decoded.compress(format, 92, output)) {
                        throw IOException("Failed to encode cover image")
                    }
                    atomic.finishWrite(output)
                    destination.absolutePath
                } catch (e: Exception) {
                    atomic.failWrite(output)
                    throw e
                } finally {
                    decoded.recycle()
                }
            } else {
                context.contentResolver.openInputStream(sourceUri)?.use { source ->
                    val atomic = AtomicFile(destination)
                    val output = atomic.startWrite()
                    try {
                        val buffer = ByteArray(8192)
                        var total = 0L
                        while (true) {
                            val read = source.read(buffer)
                            if (read <= 0) break
                            total += read
                            if (total > MAX_FALLBACK_COVER_BYTES) {
                                atomic.failWrite(output)
                                return null
                            }
                            output.write(buffer, 0, read)
                        }
                        atomic.finishWrite(output)
                        destination.absolutePath
                    } catch (e: Exception) {
                        atomic.failWrite(output)
                        throw e
                    }
                }
            }
        } catch (_: Exception) {
            null
        }
    }

    private fun decodeDownsampledCover(context: Context, sourceUri: Uri): Bitmap? {
        val bounds = BitmapFactory.Options().apply { inJustDecodeBounds = true }
        context.contentResolver.openInputStream(sourceUri)?.use { stream ->
            BitmapFactory.decodeStream(stream, null, bounds)
        } ?: return null
        if (bounds.outWidth <= 0 || bounds.outHeight <= 0) return null
        var sample = 1
        while (maxOf(bounds.outWidth, bounds.outHeight) / sample > MAX_IMPORTED_COVER_PX) {
            sample *= 2
        }
        return context.contentResolver.openInputStream(sourceUri)?.use { stream ->
            BitmapFactory.decodeStream(stream, null, BitmapFactory.Options().apply { inSampleSize = sample })
        }
    }

    private companion object {
        val metadataLock = Any()
        const val MAX_IMPORTED_COVER_PX = 512
        const val MAX_FALLBACK_COVER_BYTES = 15L * 1024 * 1024
    }

    private fun writeAll(overrides: Map<String, LocalMetadataOverride>) {
        dir.mkdirs()
        val json = JSONObject().apply {
            overrides.forEach { (trackId, override) ->
                put(
                    trackId,
                    JSONObject()
                        .put("title", override.title)
                        .put("artist", override.artist)
                        .put("album", override.album)
                        .put("coverPath", override.coverPath),
                )
            }
        }
        writeJson(overridesFile, json.toString(2))
    }
}

enum class FontChoice(val label: String) {
    System("System"), Sans("Sans"), Serif("Serif"), Mono("Mono")
}

enum class FontScale(val label: String, val multiplier: Float) {
    Compact("Compact", 0.90f), Normal("Normal", 1.0f), Large("Large", 1.12f)
}

enum class UiDensity(val label: String) {
    Compact("Compact"), Normal("Normal")
}

enum class GlassThemePreset(
    val label: String,
    val accentHex: String,
    val bgHex: String,
    val cardHex: String,
    val borderHex: String = "#FFFFFF",
) {
    Ice("Ice", "#38BDF8", "#0E111A", "#161B28", "#FFFFFF"),
    Violet("Violet", "#A78BFA", "#120F1F", "#1C1730", "#EDE9FE"),
    Emerald("Emerald", "#34D399", "#0B1715", "#122622", "#D1FAE5"),
    Amber("Amber", "#FBBF24", "#19130B", "#261D11", "#FEF3C7"),
    Rose("Rose", "#FB7185", "#1B0F15", "#2A1620", "#FFE4E6"),
    Crimson("Crimson", "#EF4444", "#1A0C0E", "#291316", "#FEE2E2")
}

fun normalizeHexColor(input: String, fallback: String): String {
    val hex = input.trim().removePrefix("#")
    if (hex.length != 3 && hex.length != 6) return fallback
    if (hex.any { it !in '0'..'9' && it !in 'a'..'f' && it !in 'A'..'F' }) return fallback
    val expanded = if (hex.length == 3) hex.toList().joinToString("") { "$it$it" } else hex
    return "#${expanded.uppercase()}"
}

data class SavedSession(val track: Track, val positionSec: Double)

class SessionStore(private val file: File) {
    private var loadFailed = false
    fun load(): SavedSession? {
        return try {
            val text = readStoredJson(file) ?: run { loadFailed = false; return null }
            val json = JSONObject(text)
            val track = storedTrack(json.getJSONObject("track"))
            if (track.id.isBlank() && track.url.isBlank()) return null
            val rawPos = if (json.has("position_secs")) {
                json.optDouble("position_secs", 0.0)
            } else {
                json.optDouble("positionSec", 0.0)
            }
            val pos = if (rawPos.isFinite()) rawPos.coerceAtLeast(0.0) else 0.0
            loadFailed = false
            SavedSession(track = track, positionSec = pos)
        } catch (_: Exception) {
            loadFailed = true
            null
        }
    }

    fun save(track: Track, positionSec: Double): Result<Unit> = runCatching {
        checkWritable(file, loadFailed)
        val safePos = if (positionSec.isFinite()) positionSec.coerceAtLeast(0.0) else 0.0
        val json = JSONObject()
            .put("track", track.toJson())
            .put("position_secs", safePos)
        writeJson(file, json.toString(2))
    }

    fun clear() {
        AtomicFile(file).delete()
    }
}

data class UiSettings(
    val fontChoice: FontChoice = FontChoice.System,
    val fontScale: FontScale = FontScale.Normal,
    val uiDensity: UiDensity = UiDensity.Normal,
    val themePreset: GlassThemePreset = GlassThemePreset.Ice,
    val customAccentHex: String = "",
    val startOnHome: Boolean = true,
    val displayName: String = "",
    val loudnessNorm: Boolean = false,
    val radioAutoplay: Boolean = false,
    val jamRelayUrl: String = "",
    val autoSleep: Boolean = true,
    val eqEnabled: Boolean = false,
    val eqPreset: String = "Flat",
    val eqBands: List<Float> = listOf(0f, 0f, 0f, 0f, 0f),
    val bassBoostEnabled: Boolean = false,
    val bassBoostAmount: Int = 0,
) {
    fun toEqConfig() = com.flyster67.flyplayer.playback.EqConfig(
        eqEnabled, eqPreset, eqBands, bassBoostEnabled, bassBoostAmount,
    ).clamped()

    fun effectiveAccentHex(): String = if (customAccentHex.isNotBlank()) {
        normalizeHexColor(customAccentHex, themePreset.accentHex)
    } else {
        themePreset.accentHex
    }
}

class UiSettingsStore(private val file: File) {
    private var loadFailed = false
    fun load(): UiSettings = try {
        val json = JSONObject(readStoredJson(file) ?: "{}")
        val defaults = UiSettings()
        UiSettings(
            fontChoice = FontChoice.valueOf(json.optString("fontChoice", defaults.fontChoice.name)),
            fontScale = FontScale.valueOf(json.optString("fontScale", defaults.fontScale.name)),
            uiDensity = UiDensity.valueOf(json.optString("uiDensity", defaults.uiDensity.name)),
            themePreset = GlassThemePreset.valueOf(json.optString("themePreset", defaults.themePreset.name)),
            customAccentHex = json.optString("customAccentHex"),
            startOnHome = json.optBoolean("startOnHome", defaults.startOnHome),
            displayName = json.optString("displayName", defaults.displayName),
            loudnessNorm = json.optBoolean("loudnessNorm", defaults.loudnessNorm),
            radioAutoplay = json.optBoolean("radioAutoplay", defaults.radioAutoplay),
            jamRelayUrl = json.optString("jamRelayUrl", defaults.jamRelayUrl).trim(),
            autoSleep = json.optBoolean("autoSleep", true),
            eqEnabled = json.optBoolean("eqEnabled", false),
            eqPreset = json.optString("eqPreset", "Flat"),
            eqBands = List(5) { index ->
                (json.optJSONArray("eqBands")?.optDouble(index, 0.0) ?: 0.0).toFloat()
                    .let { if (it.isFinite()) it.coerceIn(-12f, 12f) else 0f }
            },
            bassBoostEnabled = json.optBoolean("bassBoostEnabled", false),
            bassBoostAmount = json.optInt("bassBoostAmount", 0).coerceIn(0, 100),
        ).also { loadFailed = false }
    } catch (_: Exception) {
        loadFailed = true
        UiSettings()
    }

    fun save(settings: UiSettings): Result<Unit> = runCatching {
        checkWritable(file, loadFailed)
        val json = JSONObject()
            .put("fontChoice", settings.fontChoice.name)
            .put("fontScale", settings.fontScale.name)
            .put("uiDensity", settings.uiDensity.name)
            .put("themePreset", settings.themePreset.name)
            .put("customAccentHex", settings.customAccentHex)
            .put("startOnHome", settings.startOnHome)
            .put("displayName", settings.displayName)
            .put("loudnessNorm", settings.loudnessNorm)
            .put("radioAutoplay", settings.radioAutoplay)
            .put("jamRelayUrl", settings.jamRelayUrl.trim())
            .put("autoSleep", settings.autoSleep)
            .put("eqEnabled", settings.eqEnabled)
            .put("eqPreset", settings.eqPreset)
            .put("eqBands", JSONArray(settings.toEqConfig().bands))
            .put("bassBoostEnabled", settings.bassBoostEnabled)
            .put("bassBoostAmount", settings.toEqConfig().bassBoostAmount)
        writeJson(file, json.toString(2))
    }
}

data class HomeTopSong(val wrapped: WrappedTrack, val track: Track?, val isRtl: Boolean)

data class HomeSummary(
    val greeting: String,
    val statsPill: String,
    val topSongs: List<HomeTopSong>,
    val jumpBackIn: List<Track>,
)

fun buildHomeSummary(
    hourOfDay: Int,
    wrapped: WrappedSummary,
    recents: List<Track>,
    library: List<Track>,
    favorites: List<Track>,
    playlists: List<Playlist>,
    displayName: String = "",
): HomeSummary {
    val candidates = sequenceOf(recents, favorites, library).flatten() + playlists.asSequence().flatMap { it.tracks }
    val greeting = when (hourOfDay) {
        in 0..11 -> "Good morning"
        in 12..17 -> "Good afternoon"
        else -> "Good evening"
    }
    val name = displayName.trim()
    return HomeSummary(
        greeting = if (name.isEmpty()) greeting else "$greeting, $name",
        statsPill = if (wrapped.totalPlays <= 0L) "No plays yet" else "${wrapped.totalPlays} plays · ${wrapped.formattedTime}",
        topSongs = wrapped.topTracks.take(6).map { song ->
            val track = candidates.firstOrNull {
                it.title.equals(song.title, ignoreCase = true) &&
                    (song.artist.isBlank() || it.artist.equals(song.artist, ignoreCase = true))
            }
            HomeTopSong(song, track, song.isRtl || isRtlTrack(song.title, song.artist))
        },
        jumpBackIn = recents.distinctBy { it.id.ifEmpty { it.url } }.take(4),
    )
}
