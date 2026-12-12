package com.flyster67.flyplayer.data

import android.content.ContentUris
import android.content.Context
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
) {
    val isLocal get() = source.equals(SOURCE_LOCAL, ignoreCase = true)

    fun toMediaItem(): MediaItem = MediaItem.Builder()
        .setMediaId(id)
        .setUri(url)
        // Media3 drops the URI when the item crosses to the service; this copy survives it.
        .setRequestMetadata(MediaItem.RequestMetadata.Builder().setMediaUri(Uri.parse(url)).build())
        .setMediaMetadata(
            MediaMetadata.Builder()
                .setTitle(title)
                .setArtist(artist)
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
class LibraryStore(private val dir: File) {
    private val favoritesFile = File(dir, "favorites.json")
    private val playlistsFile = File(dir, "playlists.json")
    private val recentsFile = File(dir, "recent_soundcloud.json")

    // Dedupe on load: desktop files may repeat a track, and list keys / id-based edits need unique ids.
    fun loadFavorites(): List<Track> = readArray(favoritesFile, "favorites") { Track.fromJson(it) }
        .filter { it.id.isNotEmpty() }
        .distinctBy { it.id }

    /** Desktop "recent mix": shown on the SoundCloud tab while the search box is empty. */
    fun loadRecents(): List<Track> = readArray(recentsFile, "tracks") { Track.fromJson(it) }.distinctBy { it.id }

    fun saveRecents(tracks: List<Track>) {
        write(recentsFile, JSONArray(tracks.map { it.toJson() }))
    }

    fun loadPlaylists(): List<Playlist> = readArray(playlistsFile, "playlists") { json ->
        val tracks = json.optJSONArray("tracks") ?: JSONArray()
        Playlist(
            id = json.optString("id"),
            name = json.optString("name"),
            tracks = (0 until tracks.length())
                .map { Track.fromJson(tracks.getJSONObject(it)) }
                .filter { it.id.isNotEmpty() }
                .distinctBy { it.id },
        )
    }.mapIndexed { index, playlist ->
        if (playlist.id.isEmpty()) {
            playlist.copy(id = "imported-$index")
        } else {
            playlist
        }
    }.distinctBy { it.id }

    fun saveFavorites(tracks: List<Track>) {
        write(favoritesFile, JSONArray(tracks.map { it.toJson() }))
    }

    fun savePlaylists(playlists: List<Playlist>) {
        write(playlistsFile, JSONArray(playlists.map { playlist ->
            JSONObject()
                .put("id", playlist.id)
                .put("name", playlist.name)
                .put("tracks", JSONArray(playlist.tracks.map { it.toJson() }))
        }))
    }

    /** Root array, or the older desktop shape `{"<wrapperKey>": [...]}`. */
    private fun <T> readArray(file: File, wrapperKey: String, parse: (JSONObject) -> T): List<T> {
        if (!file.exists()) {
            return emptyList()
        }
        return try {
            val text = file.readText().trim()
            val array = if (text.startsWith("{")) {
                JSONObject(text).optJSONArray(wrapperKey) ?: JSONArray()
            } else {
                JSONArray(text)
            }
            (0 until array.length()).map { parse(array.getJSONObject(it)) }
        } catch (e: Exception) {
            // Keep the unreadable file aside so the next save can't overwrite the user's data.
            file.renameTo(File(dir, "${file.name}.corrupt-${System.currentTimeMillis()}"))
            emptyList()
        }
    }

    /** AtomicFile fsyncs before the rename, so a power cut can't leave a truncated file. */
    private fun write(file: File, json: JSONArray) {
        val atomic = AtomicFile(file)
        val out = atomic.startWrite()
        try {
            out.write(json.toString(2).toByteArray())
            atomic.finishWrite(out)
        } catch (e: Exception) {
            atomic.failWrite(out)
            throw e
        }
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

    fun loadAll(): Map<String, LocalMetadataOverride> = try {
        val json = AtomicFile(overridesFile).openRead().bufferedReader().use { JSONObject(it.readText()) }
        buildMap {
            val keys = json.keys()
            while (keys.hasNext()) {
                val trackId = keys.next()
                val value = json.optJSONObject(trackId) ?: continue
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
    } catch (_: Exception) {
        emptyMap()
    }

    fun saveOverride(trackId: String, override: LocalMetadataOverride) {
        val overrides = loadAll().toMutableMap().apply { put(trackId, override) }
        writeAll(overrides)
    }

    fun clearOverride(trackId: String) {
        val overrides = loadAll().toMutableMap()
        if (overrides.remove(trackId) != null) writeAll(overrides)
    }

    fun applyTo(tracks: List<Track>): List<Track> {
        val overrides = loadAll()
        return tracks.map { track ->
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
            context.contentResolver.openInputStream(sourceUri)?.use { source ->
                val atomic = AtomicFile(destination)
                val output = atomic.startWrite()
                try {
                    source.copyTo(output)
                    atomic.finishWrite(output)
                    destination.absolutePath
                } catch (e: Exception) {
                    atomic.failWrite(output)
                    throw e
                }
            }
        } catch (_: Exception) {
            null
        }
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
        val atomic = AtomicFile(overridesFile)
        val output = atomic.startWrite()
        try {
            output.write(json.toString(2).toByteArray(Charsets.UTF_8))
            atomic.finishWrite(output)
        } catch (e: Exception) {
            atomic.failWrite(output)
            throw e
        }
    }
}
