package com.flyster67.flyplayer.data

import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.sync.Mutex
import org.json.JSONArray
import org.json.JSONObject
import java.io.File
import java.io.FileOutputStream
import java.io.IOException
import java.nio.file.Files
import java.nio.file.StandardCopyOption

fun trackKey(track: Track): String = track.url.trim().ifBlank { track.id }

fun stableTrackHash(key: String): String {
    val bytes = key.toByteArray(Charsets.UTF_8)
    var hash = 0xcbf29ce484222325UL
    for (byte in bytes) hash = (hash xor byte.toUByte().toULong()) * 0x100000001b3UL
    return "${hash.toString(16).padStart(16, '0')}_${bytes.size.toString(16)}"
}

internal fun Track.isDownloadable(): Boolean = !isLocal &&
    !url.trim().startsWith("file:", true) && !url.trim().startsWith("content:", true)

data class PlaylistOfflineStats(val total: Int, val cached: Int) {
    val isFullyOffline: Boolean get() = total > 0 && cached == total
    val isPartiallyOffline: Boolean get() = cached > 0 && cached < total
}

internal fun atomicOfflineMove(source: File, target: File) {
    if (!source.renameTo(target)) {
        Files.move(source.toPath(), target.toPath(), StandardCopyOption.ATOMIC_MOVE, StandardCopyOption.REPLACE_EXISTING)
    }
}

class OfflineStore(appFilesDir: File) {
    val offlineDir = File(appFilesDir, "offline")
    internal val downloadMutex = Mutex()
    private val indexFile = File(offlineDir, "offline_index.json")
    private data class Entry(val hash: String, val fileName: String, val ext: String, val sizeBytes: Long, val playlists: Set<String>)
    private var indexTrusted = true
    @Volatile private var snapshot: Map<String, Entry>? = null
    private val entries: Map<String, Entry> get() = snapshot ?: load()
    @Volatile var isAvailable: Boolean = try {
        offlineDir.isDirectory || (offlineDir.mkdirs() && offlineDir.isDirectory)
    } catch (_: Exception) {
        false
    }
        private set
    private val mutableRevision = MutableStateFlow(0L)
    val revision = mutableRevision.asStateFlow()

    @Synchronized
    private fun load(activePart: File? = null): Map<String, Entry> {
        snapshot?.let { return it }
        if (!isAvailable) return emptyMap<String, Entry>().also { snapshot = it }
        val loaded = try {
            readIndex()
        } catch (_: IOException) {
            isAvailable = false
            emptyMap()
        } catch (_: SecurityException) {
            isAvailable = false
            emptyMap()
        } catch (_: Exception) {
            indexTrusted = false
            emptyMap()
        }
        if (isAvailable) {
            try {
                val referenced = loaded.values.mapTo(HashSet()) { it.fileName }
                val files = offlineDir.listFiles() ?: throw IOException("Cannot read offline directory")
                files.filter { it != activePart && it.isFile && (it.name.endsWith(".tmp") || it.name.endsWith(".part") ||
                    (indexTrusted && it.extension.lowercase() in OFFLINE_EXTENSIONS && it.name !in referenced)) }
                    .forEach { if (!it.delete()) throw IOException("Cannot delete ${it.name}") }
            } catch (_: Exception) {
                isAvailable = false
            }
        }
        snapshot = loaded
        return loaded
    }

    private fun readIndex(): Map<String, Entry> {
        if (!indexFile.exists()) return emptyMap()
        val root = JSONObject(indexFile.readText())
        require(root.getInt("version") == 1)
        val items = root.getJSONObject("entries")
        return buildMap {
            for (key in items.keys()) {
                val item = items.getJSONObject(key)
                val hash = item.getString("hash")
                val ext = item.getString("ext")
                val name = item.getString("fileName")
                require(hash == stableTrackHash(key) && ext in OFFLINE_EXTENSIONS && name == "$hash.$ext")
                val refs = item.getJSONArray("playlists")
                val playlists = (0 until refs.length()).map { refs.getString(it) }.toSet()
                if (playlists.isNotEmpty()) put(key, Entry(hash, name, ext, item.getLong("sizeBytes"), playlists))
            }
        }
    }

    fun lookupLocalFile(uriOrKey: String): File? {
        val current = entries
        if (!isAvailable) return null
        val entry = current[uriOrKey] ?: current[uriOrKey.trim()] ?: return null
        return try {
            File(offlineDir, entry.fileName).takeIf { it.isFile && entry.sizeBytes > 0 && it.length() == entry.sizeBytes }
        } catch (_: SecurityException) {
            null
        }
    }

    internal fun requireAvailable(clearing: Boolean = false) {
        entries
        if (!isAvailable) throw IOException("Offline storage is unavailable")
        if (!indexTrusted && !clearing) throw IOException("Unreadable offline index. Restore it or clear the offline cache first.")
    }

    @Synchronized
    fun pin(playlistId: String, key: String): Boolean {
        val entry = entries[key] ?: return false
        if (lookupLocalFile(key) == null) return false
        if (playlistId !in entry.playlists) commit(entries + (key to entry.copy(playlists = entry.playlists + playlistId)))
        return true
    }

    @Synchronized
    internal fun install(playlistId: String, key: String, ext: String, part: File) {
        if (snapshot == null) load(part)
        requireAvailable()
        require(ext in OFFLINE_EXTENSIONS && part.parentFile == offlineDir && part.length() > 0L)
        val hash = stableTrackHash(key)
        val target = File(offlineDir, "$hash.$ext")
        atomicOfflineMove(part, target)
        val old = entries[key]
        commit(entries + (key to Entry(hash, target.name, ext, target.length(), old?.playlists.orEmpty() + playlistId)))
        if (old != null && old.fileName != target.name) File(offlineDir, old.fileName).delete()
    }

    @Synchronized
    fun removePlaylist(playlistId: String) = removeReferences(playlistId, null)

    @Synchronized
    fun prunePlaylistTrack(playlistId: String, trackKey: String) = removeReferences(playlistId, trackKey)

    private fun removeReferences(playlistId: String, key: String?) {
        requireAvailable()
        val next = entries.mapValues { (entryKey, entry) ->
            if (key == null || entryKey == key) entry.copy(playlists = entry.playlists - playlistId) else entry
        }.filterValues { it.playlists.isNotEmpty() }
        val removed = entries.filterKeys { it !in next }.values
        commit(next)
        removed.forEach { File(offlineDir, it.fileName).delete() }
    }

    @Synchronized
    fun clearAll() {
        commit(emptyMap(), clearing = true)
        offlineDir.listFiles()?.filter { it != indexFile }?.forEach {
            if (it.isFile && !it.delete()) throw IOException("Cannot delete ${it.name}")
        }
    }

    @Synchronized
    fun totalCacheBytes(): Long = entries.keys.sumOf { lookupLocalFile(it)?.length() ?: 0L }

    @Synchronized
    fun cachedTrackCount(): Int = entries.keys.count { lookupLocalFile(it) != null }

    @Synchronized
    fun playlistOfflineStats(playlist: Playlist): PlaylistOfflineStats {
        val tracks = playlist.tracks.filter { it.isDownloadable() }
        return PlaylistOfflineStats(tracks.size, tracks.count {
            val key = trackKey(it)
            playlist.id in entries[key]?.playlists.orEmpty() && lookupLocalFile(key) != null
        })
    }

    private fun commit(next: Map<String, Entry>, clearing: Boolean = false) {
        requireAvailable(clearing)
        val items = JSONObject()
        next.forEach { (key, entry) ->
            items.put(key, JSONObject().put("hash", entry.hash).put("fileName", entry.fileName)
                .put("ext", entry.ext).put("sizeBytes", entry.sizeBytes).put("playlists", JSONArray(entry.playlists.toList())))
        }
        val temp = File(offlineDir, "offline_index.json.tmp")
        try {
            FileOutputStream(temp).use { output ->
                output.write(JSONObject().put("version", 1).put("entries", items).toString().toByteArray(Charsets.UTF_8))
                output.fd.sync()
            }
            atomicOfflineMove(temp, indexFile)
        } finally {
            temp.delete()
        }
        indexTrusted = true
        snapshot = next
        mutableRevision.value++
    }
}

internal val OFFLINE_EXTENSIONS = setOf("m4a", "webm", "ogg", "opus", "mp3", "mp4")

object OfflineRegistry {
    @Volatile var store: OfflineStore? = null
        private set

    @Synchronized
    fun initialize(appFilesDir: File): OfflineStore = store ?: OfflineStore(appFilesDir).also { store = it }

    fun lookupLocalFile(uriOrKey: String): File? = store?.lookupLocalFile(uriOrKey)
}
