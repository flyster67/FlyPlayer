package com.flyster67.flyplayer.data

import android.net.Uri
import androidx.annotation.OptIn
import androidx.media3.common.util.UnstableApi
import androidx.media3.datasource.DataSpec
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext
import java.io.File
import java.io.FileOutputStream
import java.io.IOException
import java.net.HttpURLConnection
import java.net.URI
import java.net.URL

data class OfflineDownloadState(
    val activePlaylistId: String? = null,
    val completed: Int = 0,
    val total: Int = 0,
    val failed: Int = 0,
    val currentTitle: String = "",
    val isDownloading: Boolean = false,
    val lastMessage: String = "",
)

class OfflineDownloadManager(
    private val store: OfflineStore,
    private val scope: CoroutineScope,
    private val resolver: (String) -> ResolvedStream = { Online.resolveStream(it) },
    private val downloader: suspend (ResolvedStream, File, (HttpURLConnection?) -> Unit) -> Unit = ::downloadOfflineStream,
) {
    private val worker = store.downloadMutex
    private val mutableState = MutableStateFlow(OfflineDownloadState())
    val state = mutableState.asStateFlow()
    private var job: Job? = null
    private var connection: HttpURLConnection? = null
    private var resolution: ResolutionJob? = null

    @Synchronized
    fun download(playlist: Playlist) {
        cancel()
        job = scope.launch(Dispatchers.IO) {
            worker.withLock {
                currentCoroutineContext().ensureActive()
                val tracks = playlist.tracks.filter { it.isDownloadable() }
                mutableState.value = OfflineDownloadState(activePlaylistId = playlist.id, total = tracks.size, isDownloading = true)
                try {
                    store.requireAvailable()
                    for (track in tracks) {
                        currentCoroutineContext().ensureActive()
                        mutableState.value = mutableState.value.copy(currentTitle = track.title)
                        var part: File? = null
                        try {
                            val key = trackKey(track)
                            if (!store.pin(playlist.id, key)) {
                                val resolutionJob = ResolutionJob()
                                val context = currentCoroutineContext()
                                attachResolution(resolutionJob)
                                val stream = try {
                                    resolutionJob.run {
                                        context.ensureActive()
                                        resolver(track.url)
                                    }
                                } finally {
                                    attachResolution(null)
                                }
                                currentCoroutineContext().ensureActive()
                                val ext = offlineExtension(stream)
                                part = File(store.offlineDir, "${stableTrackHash(key)}.part")
                                downloader(stream, part) { http -> attach(http) }
                                currentCoroutineContext().ensureActive()
                                FileOutputStream(part, true).use { it.fd.sync() }
                                currentCoroutineContext().ensureActive()
                                store.install(playlist.id, key, ext, part)
                            }
                            mutableState.value = mutableState.value.copy(completed = mutableState.value.completed + 1)
                        } catch (cancelled: CancellationException) {
                            throw cancelled
                        } catch (failure: Exception) {
                            currentCoroutineContext().ensureActive()
                            mutableState.value = mutableState.value.copy(failed = mutableState.value.failed + 1, lastMessage = failure.message ?: "Download failed")
                        } finally {
                            part?.delete()
                            attach(null)
                        }
                    }
                    mutableState.value = mutableState.value.copy(lastMessage = "Offline download finished (${mutableState.value.failed} failed)")
                } catch (cancelled: CancellationException) {
                    mutableState.value = mutableState.value.copy(lastMessage = "Offline download cancelled")
                    throw cancelled
                } catch (failure: IOException) {
                    mutableState.value = mutableState.value.copy(failed = tracks.size, lastMessage = failure.message ?: "Offline storage is unavailable")
                } finally {
                    mutableState.value = mutableState.value.copy(isDownloading = false, currentTitle = "")
                }
            }
        }
    }

    @Synchronized
    private fun attach(http: HttpURLConnection?) {
        connection?.disconnect()
        connection = http
        if (job?.isCancelled == true) http?.disconnect()
    }

    @Synchronized
    private fun attachResolution(active: ResolutionJob?) {
        resolution = active
        if (job?.isCancelled == true) active?.cancel()
    }

    @Synchronized
    fun cancel() {
        job?.cancel()
        resolution?.cancel()
        resolution = null
        connection?.disconnect()
        connection = null
    }

    suspend fun editCache(edit: () -> Unit) {
        cancel()
        withContext(Dispatchers.IO) { worker.withLock { edit() } }
    }
}

internal fun offlineExtension(stream: ResolvedStream): String {
    val mime = stream.mimeType?.substringBefore(';')?.lowercase()
    val fromMime = when (mime) {
        "audio/mp4", "audio/x-m4a" -> "m4a"
        "video/mp4" -> "mp4"
        "audio/webm", "video/webm" -> "webm"
        "audio/ogg", "application/ogg" -> "ogg"
        "audio/opus" -> "opus"
        "audio/mpeg", "audio/mp3" -> "mp3"
        else -> null
    }
    return fromMime ?: runCatching { URI(stream.url).path.substringAfterLast('.').lowercase() }
        .getOrNull()?.takeIf { it in OFFLINE_EXTENSIONS } ?: "m4a"
}

internal fun completeAudioResponse(status: Int, range: String?, vararg types: String?): Boolean =
    status == 200 && range == null && types.filterNotNull().none { type ->
        listOf("mpegurl", "dash+xml", "text/", "json").any { type.contains(it, ignoreCase = true) }
    }

@OptIn(UnstableApi::class)
private suspend fun downloadOfflineStream(stream: ResolvedStream, part: File, attach: (HttpURLConnection?) -> Unit) {
    val request = YouTubeRequests(stream).resolveDataSpec(DataSpec.Builder()
        .setUri(Uri.parse(stream.url)).setHttpRequestHeaders(stream.headers).build())
    val connection = URL(request.uri.toString()).openConnection() as HttpURLConnection
    try {
        attach(connection)
        currentCoroutineContext().ensureActive()
        connection.connectTimeout = 15_000
        connection.readTimeout = 15_000
        connection.setRequestProperty("User-Agent", stream.userAgent)
        stream.referer?.let { connection.setRequestProperty("Referer", it) }
        request.httpRequestHeaders.forEach { (name, value) -> connection.setRequestProperty(name, value) }
        if (request.httpMethod == DataSpec.HTTP_METHOD_POST) {
            connection.requestMethod = "POST"
            connection.doOutput = true
            request.httpBody?.let { body -> connection.outputStream.use { it.write(body) } }
        }
        if (!completeAudioResponse(connection.responseCode, connection.getHeaderField("Content-Range"), connection.contentType, stream.mimeType)) {
            throw IOException("Expected a complete audio download (HTTP ${connection.responseCode})")
        }
        connection.inputStream.use { input ->
            FileOutputStream(part).use { output ->
                val buffer = ByteArray(16 * 1024)
                var received = 0L
                while (true) {
                    currentCoroutineContext().ensureActive()
                    val count = input.read(buffer)
                    if (count < 0) break
                    currentCoroutineContext().ensureActive()
                    output.write(buffer, 0, count)
                    received += count
                }
                if (received == 0L || (connection.contentLengthLong >= 0 && received != connection.contentLengthLong)) {
                    throw IOException("Incomplete audio download")
                }
                output.fd.sync()
            }
        }
    } finally {
        connection.disconnect()
        attach(null)
    }
}
