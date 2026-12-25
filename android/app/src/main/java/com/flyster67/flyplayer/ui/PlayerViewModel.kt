package com.flyster67.flyplayer.ui

import android.app.Application
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.os.Bundle
import androidx.annotation.OptIn
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableLongStateOf
import androidx.compose.runtime.mutableStateListOf
import androidx.compose.runtime.mutableStateMapOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.core.content.ContextCompat
import androidx.lifecycle.AndroidViewModel
import androidx.lifecycle.viewModelScope
import androidx.media3.common.MediaMetadata
import androidx.media3.common.MediaItem
import androidx.media3.common.PlaybackException
import androidx.media3.common.Player
import androidx.media3.common.util.UnstableApi
import androidx.media3.session.MediaController
import androidx.media3.session.SessionToken
import com.flyster67.flyplayer.data.LibraryStore
import com.flyster67.flyplayer.data.HomeSummary
import com.flyster67.flyplayer.data.UiSettings
import com.flyster67.flyplayer.data.UiSettingsStore
import com.flyster67.flyplayer.data.buildHomeSummary
import com.flyster67.flyplayer.data.ActivePlayTracker
import com.flyster67.flyplayer.data.EditableLocalTags
import com.flyster67.flyplayer.data.LocalMetadataOverride
import com.flyster67.flyplayer.data.LocalMetadataStore
import com.flyster67.flyplayer.data.Lyrics
import com.flyster67.flyplayer.data.LyricsResult
import com.flyster67.flyplayer.data.Playlist
import com.flyster67.flyplayer.data.PlaylistSortMode
import com.flyster67.flyplayer.data.ShareCode
import com.flyster67.flyplayer.data.ImportText
import com.flyster67.flyplayer.data.Online
import com.flyster67.flyplayer.data.OnlineSource
import com.flyster67.flyplayer.data.SpotifyPort
import com.flyster67.flyplayer.data.Track
import com.flyster67.flyplayer.data.StatsStore
import com.flyster67.flyplayer.data.WrappedSummary
import com.flyster67.flyplayer.data.dedupTracks
import com.flyster67.flyplayer.data.moveTrack
import com.flyster67.flyplayer.data.scanMediaStore
import com.flyster67.flyplayer.data.scanPickedFolders
import com.flyster67.flyplayer.playback.PlaybackService
import com.flyster67.flyplayer.playback.FisherYatesShuffle
import com.flyster67.flyplayer.playback.UpNextQueue
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import java.io.File
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicLong

internal const val SPECULATIVE_PREWARM_LIMIT = 5
internal const val SEARCH_SUGGESTION_LIMIT = 6
internal const val SEARCH_SUGGESTION_DEBOUNCE_MS = 180L

internal fun mergeSearchSuggestions(
    localMatches: List<String>,
    remote: List<String>,
    max: Int = SEARCH_SUGGESTION_LIMIT,
): List<String> {
    if (max <= 0) return emptyList()
    val seen = LinkedHashSet<String>()
    val out = mutableListOf<String>()
    for (candidate in localMatches + remote) {
        val trimmed = candidate.trim()
        if (trimmed.isEmpty()) continue
        if (seen.add(trimmed.lowercase())) {
            out.add(trimmed)
            if (out.size >= max) break
        }
    }
    return out
}

internal fun collectLocalSuggestions(
    query: String,
    tracks: List<Track>,
    max: Int = SEARCH_SUGGESTION_LIMIT,
): List<String> {
    val needle = query.trim().lowercase()
    if (needle.isEmpty() || max <= 0) return emptyList()
    val prefixMatches = mutableListOf<String>()
    val substringMatches = mutableListOf<String>()
    for (track in tracks) {
        for (value in listOf(track.title, track.artist)) {
            val trimmed = value.trim()
            if (trimmed.isEmpty()) continue
            val lower = trimmed.lowercase()
            when {
                lower.startsWith(needle) -> prefixMatches.add(trimmed)
                lower.contains(needle) -> substringMatches.add(trimmed)
            }
        }
    }
    return mergeSearchSuggestions(prefixMatches, substringMatches, max)
}

internal data class BufferingState(
    val isBuffering: Boolean,
    val pendingTrackId: String?,
    val statusText: String?,
)

internal fun selectSpeculativePrewarmUrls(
    tracks: List<Track>,
    limit: Int = SPECULATIVE_PREWARM_LIMIT,
): List<String> = tracks.asSequence()
    .filter { !it.isLocal && it.url.isNotBlank() }
    .map { it.url }
    .distinct()
    .take(limit.coerceAtLeast(0))
    .toList()

internal fun runSpeculativePrewarm(
    urls: List<String>,
    expectedGeneration: Long,
    currentGeneration: () -> Long,
    isActive: () -> Boolean = { true },
    prewarmOne: (String) -> Boolean,
): Int {
    var attempted = 0
    for (url in urls) {
        if (!isActive() || currentGeneration() != expectedGeneration) break
        prewarmOne(url)
        attempted++
    }
    return attempted
}

internal fun computeBufferingState(
    currentId: String?,
    currentTitle: String?,
    playbackState: Int,
    isPlaying: Boolean,
    pendingTrackId: String?,
    hasError: Boolean = false,
    isLocal: Boolean = false,
    playWhenReady: Boolean = true,
): BufferingState {
    if (hasError || playbackState == Player.STATE_ENDED || playbackState == Player.STATE_IDLE) {
        return BufferingState(isBuffering = false, pendingTrackId = null, statusText = null)
    }
    if (playbackState == Player.STATE_READY) {
        val statusText = when {
            isPlaying && !currentTitle.isNullOrBlank() -> "Playing: $currentTitle"
            !isPlaying && !currentTitle.isNullOrBlank() -> "Paused: $currentTitle"
            else -> null
        }
        return BufferingState(isBuffering = false, pendingTrackId = null, statusText = statusText)
    }
    if (playbackState == Player.STATE_BUFFERING) {
        if (!playWhenReady) {
            val pausedStatus = if (!currentTitle.isNullOrBlank()) "Paused: $currentTitle" else null
            return BufferingState(isBuffering = false, pendingTrackId = null, statusText = pausedStatus)
        }
        val stillPending = if (pendingTrackId != null && currentId == pendingTrackId) pendingTrackId else null
        val status = if (!currentTitle.isNullOrBlank() && !isLocal) "Buffering: $currentTitle" else null
        return BufferingState(isBuffering = !isLocal, pendingTrackId = stillPending, statusText = status)
    }
    return BufferingState(isBuffering = false, pendingTrackId = null, statusText = null)
}

/** Desktop tab order. */
enum class Source(val online: OnlineSource?) {
    Home(null),
    YouTube(OnlineSource.YouTube),
    SoundCloud(OnlineSource.SoundCloud),
    Local(null),
    Favorites(null),
    Playlists(null),
}

/** Desktop "Spotify import done" modal. */
class PortSummary(val summary: String, val note: String, val failed: List<String>)

/** Lives across rotation; the MediaController talks to [PlaybackService], which holds the real playback state. */
class PlayerViewModel(app: Application) : AndroidViewModel(app) {

    private val store = LibraryStore(app.filesDir)
    private val uiSettingsStore = UiSettingsStore(File(app.filesDir, "ui_settings.json"))
    var uiSettings by mutableStateOf(uiSettingsStore.load())
        private set

    fun updateUiSettings(settings: UiSettings) {
        uiSettings = settings
        uiSettingsStore.save(settings)
    }

    private val localMetadata = LocalMetadataStore(app.filesDir)
    private val originalLocalTracks = mutableMapOf<String, Track>()
    private val prefs = app.getSharedPreferences("flyplayer", Context.MODE_PRIVATE)

    var library by mutableStateOf<List<Track>>(emptyList())
        private set
    var libraryLoaded by mutableStateOf(false)
        private set
    val favorites = mutableStateListOf<Track>().apply { addAll(applyLocalMetadata(store.loadFavorites())) }
    val playlists = mutableStateListOf<Playlist>().apply {
        addAll(store.loadPlaylists().map { it.copy(tracks = applyLocalMetadata(it.tracks)) })
    }
    private val recents = mutableStateListOf<Track>().apply { addAll(store.loadRecents()) }
    val recentTracks: List<Track> get() = recents.toList()
    val playlistSortModes = mutableStateMapOf<String, PlaylistSortMode>()

    var shuffleEnabled by mutableStateOf(false)
        private set
    private var playbackTracks = emptyList<Track>()
    private var activeTrack: Track? = null
    val upNextQueue = UpNextQueue()
    val upNextItems = mutableStateListOf<Track>()
    private var upNextSerial = 0L
    private var upNextTokens = emptyList<Long>()

    var lyricsResult by mutableStateOf<LyricsResult?>(null)
        private set
    var lyricsLoading by mutableStateOf(false)
        private set
    var lyricsError by mutableStateOf<String?>(null)
        private set
    private var lyricsJob: Job? = null

    private val statsFile = File(app.filesDir, "stats.json")
    private var playTracker = ActivePlayTracker(statsFile)
    private var trackedId: String? = null
    private var statsTicker: Job? = null
    private var statsJob: Job? = null
    var wrappedSummary by mutableStateOf<WrappedSummary?>(null)
        private set

    // Footer status line, as on desktop ("Searching...", "Search error: ...").
    var status by mutableStateOf("Ready")
        private set
    var statusIsError by mutableStateOf(false)
        private set

    // Results of the online tab being shown; each tab keeps its own last search like desktop's page cache.
    private var online = OnlineSource.YouTube
    private class OnlineCache(val query: String, val tracks: List<Track>, val results: Online.Results?)
    private val onlineCache = mutableMapOf<OnlineSource, OnlineCache>()
    var onlineTracks by mutableStateOf<List<Track>>(emptyList())
        private set
    var onlineLoading by mutableStateOf(false)
        private set
    var canLoadMore by mutableStateOf(false)
        private set
    var showRetry by mutableStateOf(false)
        private set
    private var lastResults: Online.Results? = null
    private var lastQuery = ""
    private var searchJob: Job? = null
    private var searchGeneration = 0L
    private var speculativeJob: Job? = null
    private val speculativeGeneration = AtomicLong(0L)

    var searchSuggestions by mutableStateOf<List<String>>(emptyList())
        private set
    private var suggestJob: Job? = null
    private var suggestGeneration = 0L

    var artistSheetOpen by mutableStateOf(false)
        private set
    var artistName by mutableStateOf("")
        private set
    var artistSource by mutableStateOf("")
        private set
    var artistBrowserUrl by mutableStateOf<String?>(null)
        private set
    var artistTracks by mutableStateOf<List<Track>>(emptyList())
        private set
    var artistLoading by mutableStateOf(false)
        private set
    var artistError by mutableStateOf<String?>(null)
        private set
    private var artistJob: Job? = null
    private var artistGeneration = 0L

    var portProgress by mutableStateOf<String?>(null)
        private set
    var portSummary by mutableStateOf<PortSummary?>(null)
    private var portCancel: AtomicBoolean? = null

    var controller by mutableStateOf<MediaController?>(null)
        private set
    var currentId by mutableStateOf<String?>(null)
        private set
    var metadata by mutableStateOf(MediaMetadata.EMPTY)
        private set
    var isPlaying by mutableStateOf(false)
        private set
    var isBuffering by mutableStateOf(false)
        private set
    private var pendingPlayTrackId: String? = null
    private var startingPlayback = false
    var repeatMode by mutableIntStateOf(Player.REPEAT_MODE_OFF)
        private set
    var durationMs by mutableLongStateOf(0L)
        private set
    var volume by mutableFloatStateOf(prefs.getFloat("volume", 1f))
        private set

    private val controllerFuture = MediaController.Builder(
        app,
        SessionToken(app, ComponentName(app, PlaybackService::class.java)),
    ).buildAsync()

    private val listener = object : Player.Listener {
        override fun onEvents(player: Player, events: Player.Events) {
            sync(player)
        }

        @OptIn(UnstableApi::class)
        override fun onPositionDiscontinuity(oldPosition: Player.PositionInfo, newPosition: Player.PositionInfo, reason: Int) {
            if (oldPosition.mediaItem?.mediaId == trackedId) {
                playTracker.onPosition(oldPosition.positionMs / 1000.0, isPlaying)
            }
        }

        override fun onMediaItemTransition(mediaItem: MediaItem?, reason: Int) {
            val player = controller ?: return
            activeTrack = findTrack(mediaItem?.mediaId)
            if (mediaItem?.mediaId != trackedId || reason != Player.MEDIA_ITEM_TRANSITION_REASON_PLAYLIST_CHANGED) {
                playTracker.onFinished()
                trackedId = null
            }
            sync(player)
            val queuedIndex = upNextTokens.indexOf(queueToken(mediaItem))
            if (queuedIndex >= 0) {
                upNextQueue.removeAt(queuedIndex)
                syncUpNext()
            }
        }

        override fun onPlayerError(error: PlaybackException) {
            isBuffering = false
            pendingPlayTrackId = null
            setStatus("Playback error: ${error.cause?.message ?: error.errorCodeName}", isError = true)
        }

        override fun onPlaybackStateChanged(playbackState: Int) {
            val player = controller ?: return
            if (playbackState == Player.STATE_ENDED && !player.hasNextMediaItem()) {
                isBuffering = false
                pendingPlayTrackId = null
                playTracker.onFinished()
                trackedId = null
                setStatus("Queue finished.")
            } else if (playbackState == Player.STATE_ENDED || playbackState == Player.STATE_IDLE) {
                isBuffering = false
                pendingPlayTrackId = null
            }
        }
    }

    init {
        showRecents()
        if (uiSettings.startOnHome) setStatus("Home")
        controllerFuture.addListener({
            // Cancelled when the VM clears before connecting, or failed if the service refused.
            val connected = try {
                controllerFuture.get()
            } catch (e: Exception) {
                return@addListener
            }
            connected.addListener(listener)
            connected.volume = volume
            controller = connected
            sync(connected)
        }, ContextCompat.getMainExecutor(app))
    }

    private fun sync(player: Player) {
        if (startingPlayback) return
        currentId = player.currentMediaItem?.mediaId
        metadata = player.mediaMetadata
        isPlaying = player.isPlaying
        repeatMode = player.repeatMode
        durationMs = player.duration.coerceAtLeast(0L)
        val active = findTrack(currentId)
        val buffering = computeBufferingState(
            currentId = currentId,
            currentTitle = active?.title ?: metadata.title?.toString(),
            playbackState = player.playbackState,
            isPlaying = isPlaying,
            pendingTrackId = pendingPlayTrackId,
            isLocal = active?.isLocal == true,
            playWhenReady = player.playWhenReady,
        )
        isBuffering = buffering.isBuffering
        pendingPlayTrackId = buffering.pendingTrackId
        val bufferingStatus = buffering.statusText
        if (bufferingStatus != null && player.playbackState == Player.STATE_READY && status.startsWith("Buffering:")) {
            setStatus(bufferingStatus)
        } else if (bufferingStatus != null && player.playbackState == Player.STATE_BUFFERING && !statusIsError) {
            if (player.playWhenReady || status.startsWith("Buffering:")) {
                setStatus(bufferingStatus)
            }
        }
        if (trackedId != currentId && player.playbackState != Player.STATE_ENDED) {
            currentTrack()?.let {
                playTracker.startTrack(it)
                trackedId = it.id
            }
        }
        playTracker.setDuration(durationMs / 1000.0)
        if (isPlaying) {
            if (statsTicker?.isActive != true) {
                statsTicker = viewModelScope.launch {
                    while (isPlaying) {
                        playTracker.onPosition(controller?.currentPosition?.div(1000.0) ?: 0.0, true)
                        delay(1_000)
                    }
                }
            }
        } else {
            statsTicker?.cancel()
            statsTicker = null
            playTracker.onPosition(player.currentPosition / 1000.0, false)
            playTracker.flushRemaining()
        }
    }

    private fun setStatus(text: String, isError: Boolean = false) {
        status = text
        statusIsError = isError
    }

    /** Status shown when switching tabs, mirroring the desktop counts. */
    fun onSourceSelected(source: Source, query: String) {
        clearSearchSuggestions()
        when (source) {
            Source.Home -> {
                loadStats()
                setStatus("Home")
            }
            Source.YouTube, Source.SoundCloud -> {
                online = source.online!!
                val cached = onlineCache[online]
                if (cached != null && cached.query == query.trim()) {
                    lastQuery = cached.query
                    lastResults = cached.results
                    onlineTracks = cached.tracks
                    canLoadMore = cached.results?.hasMore == true
                    showRetry = false
                    setStatus(if (cached.query.isEmpty()) recentsStatus() else "${cached.tracks.size} tracks")
                } else {
                    search(query)
                }
            }
            Source.Local -> {
                refreshLibrary()
            }
            Source.Favorites -> {
                setStatus("${favorites.size} favorites")
            }
            Source.Playlists -> {
                setStatus(if (playlists.isEmpty()) "No playlists. Click '+ New' to create one." else "${playlists.size} playlists")
            }
        }
    }

    private fun recentsFor(source: OnlineSource) = recents.filter { it.source.equals(source.label, ignoreCase = true) }

    private fun recentsStatus(): String {
        val count = recentsFor(online).size
        return if (count == 0) "Search to discover tracks" else "Recent & played ($count cached)"
    }

    /** Desktop: an empty search shows the cached recent mix for this source (up to 50). */
    private fun showRecents() {
        onlineLoading = false
        lastResults = null
        canLoadMore = false
        showRetry = false
        onlineTracks = recentsFor(online)
        onlineCache[online] = OnlineCache("", onlineTracks, null)
        setStatus(recentsStatus())
    }

    private fun showResults(results: Online.Results?, tracks: List<Track>) {
        lastResults = results
        onlineTracks = tracks
        canLoadMore = results?.hasMore == true
        onlineCache[online] = OnlineCache(lastQuery, tracks, results)
    }

    /** Desktop search box: empty shows the recent mix, a pasted link plays directly, anything else searches. */
    fun search(query: String) {
        clearSearchSuggestions()
        val trimmed = query.trim()
        lastQuery = trimmed
        searchJob?.cancel()
        cancelSpeculativePrewarm()
        val generation = ++searchGeneration
        if (trimmed.isEmpty()) {
            showRecents()
            return
        }
        showRetry = false
        onlineLoading = true
        val source = online
        if (trimmed.startsWith("http://") || trimmed.startsWith("https://")) {
            setStatus("Resolving link...")
            searchJob = viewModelScope.launch {
                try {
                    val track = withContext(Dispatchers.IO) { Online.trackFromUrl(trimmed) }
                    if (searchGeneration == generation) {
                        showResults(null, listOf(track))
                        play(listOf(track), 0)
                    }
                } catch (e: CancellationException) {
                    throw e
                } catch (e: Exception) {
                    if (searchGeneration == generation) {
                        setStatus("Search error: ${e.message ?: "couldn't open link"}", isError = true)
                        showRetry = true
                    }
                } finally {
                    if (searchGeneration == generation) {
                        onlineLoading = false
                    }
                }
            }
            return
        }
        setStatus("Searching...")
        searchJob = viewModelScope.launch {
            try {
                val results = withContext(Dispatchers.IO) { Online.search(source, trimmed) }
                if (searchGeneration == generation) {
                    showResults(results, results.tracks)
                    setStatus(if (results.tracks.isEmpty()) "No tracks found" else "${results.tracks.size} tracks")
                    scheduleSpeculativePrewarm(results.tracks)
                }
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                if (searchGeneration == generation) {
                    showResults(null, emptyList())
                    showRetry = true
                    setStatus("Search error: ${e.message ?: "no connection"}", isError = true)
                }
            } finally {
                if (searchGeneration == generation) {
                    onlineLoading = false
                }
            }
        }
    }

    fun retrySearch() {
        search(lastQuery)
    }

    fun loadMore() {
        val previous = lastResults ?: return
        if (onlineLoading || !previous.hasMore) {
            return
        }
        onlineLoading = true
        val source = online
        val generation = ++searchGeneration
        setStatus("Searching...")
        searchJob = viewModelScope.launch {
            try {
                val results = withContext(Dispatchers.IO) { Online.loadMore(source, previous) }
                if (searchGeneration == generation) {
                    showResults(results, (onlineTracks + results.tracks).distinctBy { it.id })
                    setStatus("${onlineTracks.size} tracks")
                }
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                if (searchGeneration == generation) {
                    showRetry = true
                    setStatus("Search error: ${e.message ?: "no connection"}", isError = true)
                }
            } finally {
                if (searchGeneration == generation) {
                    onlineLoading = false
                }
            }
        }
    }

    fun refreshLibrary() {
        setStatus("Scanning local music folder...")
        viewModelScope.launch {
            val context = getApplication<Application>()
            val scanned = withContext(Dispatchers.IO) {
                (scanMediaStore(context) + scanPickedFolders(context))
                    .distinctBy { it.id }
            }
            scanned.forEach { originalLocalTracks[it.id] = it }
            library = scanned
            refreshLocalMetadata()
            libraryLoaded = true
            setStatus("${library.size} local tracks")
        }
    }

    private fun originalTracks(tracks: List<Track>) = tracks.map { track ->
        if (track.isLocal) originalLocalTracks.getOrPut(track.id) { track } else track
    }

    private fun applyLocalMetadata(tracks: List<Track>): List<Track> =
        applyLocalMetadata(tracks, localMetadata.loadAll())

    private fun applyLocalMetadata(
        tracks: List<Track>,
        overrides: Map<String, LocalMetadataOverride>,
    ) = localMetadata.applyTo(originalTracks(tracks), overrides).map { track ->
        // A replaced cover keeps its path; version the URI so the artwork cache reloads it.
        if (track.isLocal && track.artUrl.startsWith("file://")) {
            val path = Uri.parse(track.artUrl).path.orEmpty()
            track.copy(artUrl = "file://$path?v=${File(path).lastModified()}")
        } else track
    }

    private fun saveFavorites() = store.saveFavorites(originalTracks(favorites))

    private fun savePlaylists() = store.savePlaylists(playlists.map { it.copy(tracks = originalTracks(it.tracks)) })

    @OptIn(UnstableApi::class)
    private fun refreshLocalMetadata() {
        val overrides = localMetadata.loadAll()
        library = applyLocalMetadata(library, overrides).sortedBy { it.title.lowercase() }
        val updatedFavorites = applyLocalMetadata(favorites, overrides)
        favorites.clear()
        favorites.addAll(updatedFavorites)
        playlists.indices.forEach { index ->
            playlists[index] = playlists[index].let { it.copy(tracks = applyLocalMetadata(it.tracks, overrides)) }
        }
        playbackTracks = applyLocalMetadata(playbackTracks, overrides)
        activeTrack = activeTrack?.let { applyLocalMetadata(listOf(it), overrides).first() }
        val queued = applyLocalMetadata(upNextQueue.items, overrides)
        upNextQueue.clear()
        queued.forEach(upNextQueue::enqueueEnd)
        upNextItems.clear()
        upNextItems.addAll(queued)
        val player = controller ?: return
        for (index in 0 until player.mediaItemCount) {
            val item = player.getMediaItemAt(index)
            val track = findTrack(item.mediaId)?.takeIf { it.isLocal } ?: continue
            val metaBuilder = item.mediaMetadata.buildUpon()
                .setTitle(track.title)
                .setArtist(track.artist)
                .setAlbumTitle(overrides[track.id]?.album)
            if (track.artUrl.isNotEmpty()) {
                metaBuilder
                    .setArtworkData(null)
                    .setArtworkUri(Uri.parse(track.artUrl))
            } else {
                metaBuilder.setArtworkUri(null)
            }
            player.replaceMediaItem(index, item.buildUpon().setMediaMetadata(metaBuilder.build()).build())
        }
        sync(player)
    }

    suspend fun readLazyEditableTags(track: Track): EditableLocalTags = withContext(Dispatchers.IO) {
        localMetadata.readLazyEditableTags(getApplication(), originalTracks(listOf(track)).first())
    }

    suspend fun saveLocalMetadata(track: Track, title: String, artist: String, album: String, coverUri: Uri?) {
        require(track.isLocal)
        originalTracks(listOf(track))
        withContext(Dispatchers.IO) {
            val cover = if (coverUri == null) localMetadata.loadAll()[track.id]?.coverPath.orEmpty() else {
                localMetadata.importCoverImage(getApplication(), track.id, coverUri) ?: error("Unable to read cover image")
            }
            localMetadata.saveOverride(track.id, LocalMetadataOverride(title.trim(), artist.trim(), album.trim(), cover))
        }
        refreshLocalMetadata()
        setStatus("Local metadata saved")
    }

    suspend fun clearLocalMetadata(track: Track) {
        require(track.isLocal)
        withContext(Dispatchers.IO) { localMetadata.clearOverride(track.id) }
        refreshLocalMetadata()
        setStatus("Local metadata reset")
    }

    /** SAF tree grant persists across reboots, so the folder stays in the library without storage permission. */
    fun addFolder(uri: Uri) {
        getApplication<Application>().contentResolver
            .takePersistableUriPermission(uri, Intent.FLAG_GRANT_READ_URI_PERMISSION)
        refreshLibrary()
    }

    /** Speculative fast-only pre-resolve for tapped/selected rows; never touches recents. */
    fun prewarmTrack(track: Track) {
        if (track.isLocal || track.url.isBlank()) return
        scheduleSpeculativePrewarm(listOf(track))
    }

    private fun scheduleSpeculativePrewarm(tracks: List<Track>) {
        cancelSpeculativePrewarm()
        val urls = selectSpeculativePrewarmUrls(tracks)
        if (urls.isEmpty()) return
        val generation = speculativeGeneration.get()
        speculativeJob = viewModelScope.launch {
            withContext(Dispatchers.IO) {
                runSpeculativePrewarm(
                    urls = urls,
                    expectedGeneration = generation,
                    currentGeneration = speculativeGeneration::get,
                    isActive = { isActive },
                    prewarmOne = Online::prewarmFastOnly,
                )
            }
        }
    }

    private fun cancelSpeculativePrewarm() {
        speculativeGeneration.incrementAndGet()
        speculativeJob?.cancel()
        speculativeJob = null
    }

    /** Like desktop: the list being shown becomes the queue. */
    fun play(queue: List<Track>, index: Int) {
        val player = controller ?: return
        val track = queue.getOrNull(index) ?: return
        playTracker.onPosition(player.currentPosition / 1000.0, player.isPlaying)
        playTracker.onFinished()
        trackedId = null
        playbackTracks = applyLocalMetadata(queue)
        val resolvedTrack = playbackTracks.getOrNull(index) ?: track
        currentId = resolvedTrack.id
        activeTrack = resolvedTrack
        metadata = resolvedTrack.toMediaItem().mediaMetadata
        durationMs = resolvedTrack.durationSec.coerceAtLeast(0) * 1000L
        isBuffering = !resolvedTrack.isLocal
        pendingPlayTrackId = if (!resolvedTrack.isLocal) resolvedTrack.id else null
        setStatus(if (resolvedTrack.isLocal) "Playing: ${resolvedTrack.title}" else "Buffering: ${resolvedTrack.title}")
        startingPlayback = true
        try {
            setPlaybackQueue(player, playbackTracks, index, 0L)
            player.prepare()
            player.play()
        } finally {
            startingPlayback = false
        }
        if (player.playbackState != Player.STATE_IDLE) {
            sync(player)
        }
        if (!resolvedTrack.isLocal) {
            recordRecent(resolvedTrack)
        }
    }

    private fun setPlaybackQueue(player: Player, tracks: List<Track>, index: Int, positionMs: Long) {
        val order = if (shuffleEnabled) FisherYatesShuffle.shuffledOrder(tracks.size, index) else IntArray(tracks.size) { it }
        upNextTokens = emptyList()
        player.shuffleModeEnabled = false
        player.setMediaItems(order.map { tracks[it].toMediaItem() }, if (shuffleEnabled) 0 else index, positionMs)
        syncUpNext()
    }

    fun toggleShuffle() {
        shuffleEnabled = !shuffleEnabled
        val player = controller ?: return
        val current = currentTrack() ?: return
        if (playbackTracks.isEmpty()) return
        val index = playbackTracks.indexOfFirst { it.id == current.id }
        val tracks = if (index >= 0) playbackTracks else listOf(current) + playbackTracks
        setPlaybackQueue(player, tracks, index.coerceAtLeast(0), player.currentPosition)
    }

    private fun shuffleTracks(tracks: List<Track>) {
        val first = FisherYatesShuffle.shuffledOrder(tracks.size).firstOrNull() ?: return
        shuffleEnabled = true
        play(tracks, first)
    }

    fun shuffleFavorites() = shuffleTracks(favorites.toList())

    fun playPlaylist(playlist: Playlist) {
        val tracks = playlists.firstOrNull { it.id == playlist.id }?.tracks ?: playlist.tracks
        if (tracks.isNotEmpty()) play(tracks, 0)
    }

    fun resumeRecent() {
        if (recents.isNotEmpty()) play(recents.toList(), 0)
    }

    fun homeSummary(
        hourOfDay: Int = java.util.Calendar.getInstance().get(java.util.Calendar.HOUR_OF_DAY),
        displayName: String = uiSettings.displayName,
    ): HomeSummary =
        buildHomeSummary(
            hourOfDay, wrappedSummary ?: WrappedSummary(0L, 0L, "0m", emptyList(), emptyList()),
            recents.toList(), library, favorites.toList(), playlists.toList(),
            displayName = displayName,
        )

    fun shufflePlaylist(playlist: Playlist) = shuffleTracks(playlists.firstOrNull { it.id == playlist.id }?.tracks ?: playlist.tracks)

    private fun queueToken(item: MediaItem?) = item?.requestMetadata?.extras?.getLong(UP_NEXT_TOKEN) ?: 0L

    /** Tokens distinguish queued occurrences, even when the same song is already in the album. */
    private fun syncUpNext() {
        upNextItems.clear()
        upNextItems.addAll(upNextQueue.items)
        val player = controller ?: return
        for (index in player.mediaItemCount - 1 downTo 0) {
            if (index != player.currentMediaItemIndex && queueToken(player.getMediaItemAt(index)) in upNextTokens) {
                player.removeMediaItem(index)
            }
        }
        upNextTokens = emptyList()
        if (player.currentMediaItem == null) return
        upNextTokens = upNextItems.map { ++upNextSerial }
        val items = upNextItems.mapIndexed { index, track ->
            val item = track.toMediaItem()
            item.buildUpon().setRequestMetadata(item.requestMetadata.buildUpon()
                .setExtras(Bundle().apply { putLong(UP_NEXT_TOKEN, upNextTokens[index]) }).build()).build()
        }
        if (items.isNotEmpty()) player.addMediaItems(player.currentMediaItemIndex + 1, items)
    }

    fun queueNext(track: Track) {
        upNextQueue.enqueueNext(applyLocalMetadata(listOf(track)).first())
        syncUpNext()
        setStatus("Up next: ${track.title}")
    }

    fun moveUpNext(from: Int, to: Int) {
        upNextQueue.move(from, to)
        syncUpNext()
    }

    fun removeUpNext(index: Int) {
        upNextQueue.removeAt(index)
        syncUpNext()
    }

    fun clearUpNext() {
        upNextQueue.clear()
        syncUpNext()
    }

    fun playUpNextAt(index: Int) {
        val track = upNextItems.getOrNull(index) ?: return
        val player = controller ?: return
        if (player.currentMediaItem == null) {
            upNextQueue.removeAt(index)
            play(listOf(track), 0)
        } else {
            syncUpNext()
            player.seekTo(player.currentMediaItemIndex + 1 + index, 0L)
            player.prepare()
            player.play()
        }
    }

    fun openLyrics(track: Track) {
        closeLyrics()
        lyricsLoading = true
        lyricsJob = viewModelScope.launch {
            try {
                lyricsResult = withContext(Dispatchers.IO) { Lyrics.fetch(track.title, track.artist, track.durationSec) }
                if (lyricsResult == null) lyricsError = "No lyrics found for this track."
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                lyricsError = e.message ?: "Unable to load lyrics"
            }
            lyricsLoading = false
        }
    }

    fun closeLyrics() {
        lyricsJob?.cancel()
        lyricsJob = null
        lyricsResult = null
        lyricsLoading = false
        lyricsError = null
    }

    fun loadStats() {
        statsJob?.cancel()
        playTracker.flushRemaining()
        statsJob = viewModelScope.launch {
            wrappedSummary = withContext(Dispatchers.IO) { StatsStore.loadWrappedSummary(statsFile) }
        }
    }

    fun closeStats() {
        statsJob?.cancel()
        statsJob = null
        wrappedSummary = null
    }

    fun resetStats() {
        statsJob?.cancel()
        // Discard pre-reset accumulation so a later flush cannot restore erased listening time.
        playTracker = ActivePlayTracker(statsFile)
        currentTrack()?.let { playTracker.startTrack(it) }
        playTracker.setDuration(durationMs / 1000.0)
        playTracker.onPosition(controller?.currentPosition?.div(1000.0) ?: 0.0, false)
        statsJob = viewModelScope.launch {
            wrappedSummary = withContext(Dispatchers.IO) {
                StatsStore.resetStats(statsFile)
                StatsStore.loadWrappedSummary(statsFile)
            }
        }
    }

    private fun recordRecent(track: Track) {
        recents.removeAll { it.id == track.id }
        recents.add(0, track)
        // Desktop keeps 200 cached entries; 50 per source is plenty on a phone.
        while (recents.size > MAX_RECENTS * OnlineSource.entries.size) {
            recents.removeAt(recents.lastIndex)
        }
        store.saveRecents(recents)
    }

    fun togglePlay() {
        val player = controller ?: return
        if (player.isPlaying) {
            player.pause()
        } else {
            player.play()
        }
    }

    fun next() {
        controller?.seekToNextMediaItem()
    }

    fun previous() {
        controller?.seekToPreviousMediaItem()
    }

    fun seekTo(positionMs: Long) {
        controller?.seekTo(positionMs)
    }

    fun changeVolume(value: Float) {
        volume = value.coerceIn(0f, 1f)
        controller?.volume = volume
        prefs.edit().putFloat("volume", volume).apply()
    }

    /** Desktop cycle order: Off -> All -> One. */
    fun cycleRepeat() {
        val player = controller ?: return
        player.repeatMode = when (player.repeatMode) {
            Player.REPEAT_MODE_OFF -> {
                Player.REPEAT_MODE_ALL
            }
            Player.REPEAT_MODE_ALL -> {
                Player.REPEAT_MODE_ONE
            }
            else -> {
                Player.REPEAT_MODE_OFF
            }
        }
    }

    /** The playing track, found in any list we know so favorites keep the real URL and source. */
    fun currentTrack(): Track? {
        return findTrack(currentId)
    }

    private fun findTrack(id: String?): Track? {
        if (id == null) return null
        activeTrack?.takeIf { it.id == id }?.let { return it }
        return sequenceOf(
            library.asSequence(),
            favorites.asSequence(),
            onlineTracks.asSequence(),
            recents.asSequence(),
            playlists.asSequence().flatMap { it.tracks.asSequence() },
            playbackTracks.asSequence(),
            upNextItems.asSequence(),
        )
            .flatten()
            .firstOrNull { it.id == id }
    }

    fun isFavorite(track: Track) = favorites.any { it.id == track.id }

    fun toggleFavorite(track: Track) {
        if (!favorites.removeAll { it.id == track.id }) {
            favorites += applyLocalMetadata(listOf(track)).first()
        }
        saveFavorites()
    }

    fun createPlaylist(name: String) {
        playlists += Playlist(
            id = "android-${System.currentTimeMillis()}",
            name = name.trim().ifEmpty { "New Playlist" },
            tracks = emptyList(),
        )
        savePlaylists()
    }

    fun renamePlaylist(playlist: Playlist, name: String) {
        updatePlaylist(playlist) { it.copy(name = name.trim().ifEmpty { "Untitled Playlist" }) }
    }

    fun deletePlaylist(playlist: Playlist) {
        playlists.removeAll { it.id == playlist.id }
        playlistSortModes.remove(playlist.id)
        savePlaylists()
    }

    fun addToPlaylist(playlist: Playlist, track: Track) {
        updatePlaylist(playlist) { current ->
            if (current.tracks.any { it.id == track.id }) {
                current
            } else {
                current.copy(tracks = current.tracks + applyLocalMetadata(listOf(track)).first())
            }
        }
        setStatus("Added to playlist")
    }

    fun removeFromPlaylist(playlist: Playlist, track: Track) {
        updatePlaylist(playlist) { current -> current.copy(tracks = current.tracks.filterNot { it.id == track.id }) }
    }

    fun cyclePlaylistSort(playlist: Playlist) {
        playlistSortModes[playlist.id] = (playlistSortModes[playlist.id] ?: PlaylistSortMode.Order).next()
    }

    fun movePlaylistTrack(playlist: Playlist, from: Int, to: Int) {
        if ((playlistSortModes[playlist.id] ?: PlaylistSortMode.Order) == PlaylistSortMode.Order) {
            updatePlaylist(playlist) { it.copy(tracks = moveTrack(it.tracks, from, to)) }
        }
    }

    fun dedupPlaylist(playlist: Playlist) {
        updatePlaylist(playlist) { it.copy(tracks = dedupTracks(it.tracks)) }
    }

    private fun updatePlaylist(playlist: Playlist, change: (Playlist) -> Playlist) {
        val index = playlists.indexOfFirst { it.id == playlist.id }
        if (index < 0) {
            return
        }
        playlists[index] = change(playlists[index])
        savePlaylists()
    }

    /** GP1 code for the share sheet; local songs are fingerprinted, so this reads files. */
    suspend fun shareCode(playlist: Playlist): String = withContext(Dispatchers.IO) {
        ShareCode.encode(getApplication(), playlist)
    }

    /**
     * Desktop Import box: GP1 code, Spotify playlist, YouTube/SoundCloud playlist URL, or JSON.
     * Returns the status line to show; an empty string means done (close the modal).
     */
    suspend fun importText(text: String): String {
        val kind = try {
            ImportText.classify(text)
        } catch (e: IllegalArgumentException) {
            return e.message ?: "Invalid input"
        }
        return try {
            when (kind) {
                is ImportText.ShareCodeText -> {
                    val imported = withContext(Dispatchers.IO) { ShareCode.decode(getApplication(), kind.code, library) }
                    finishImport(imported.name, imported.tracks, imported.skipped)
                }
                is ImportText.Json -> {
                    finishImport(kind.name, kind.tracks, kind.skipped)
                }
                is ImportText.Url -> {
                    portProgress = "Extracting playlist from URL..."
                    val (name, tracks) = withContext(Dispatchers.IO) { Online.playlistFromUrl(kind.url) }
                    finishImport(name, tracks, emptyList())
                }
                is ImportText.Spotify -> {
                    portSpotify(kind.input)
                }
            }
        } catch (e: IllegalArgumentException) {
            e.message ?: "Invalid input"
        } catch (e: Exception) {
            e.message ?: "Import failed"
        } finally {
            portProgress = null
        }
    }

    private fun finishImport(name: String, tracks: List<Track>, skipped: List<String>): String {
        playlists += Playlist("shared-${System.currentTimeMillis()}", SpotifyPort.uniqueName(name, playlists.map { it.name }), applyLocalMetadata(tracks))
        savePlaylists()
        setStatus("Imported playlist '$name'")
        return skipped.joinToString("\n") { "Did not transfer song: ($it)---- because it was local" }
    }

    private suspend fun portSpotify(input: String): String {
        val cancel = AtomicBoolean(false)
        portCancel = cancel
        portProgress = "Fetching Spotify playlist..."
        val main = ContextCompat.getMainExecutor(getApplication())
        val result = withContext(Dispatchers.IO) {
            SpotifyPort.port(input, cancel) { name, done, total ->
                main.execute {
                    if (portCancel === cancel && !cancel.get()) {
                        portProgress = "Porting \"$name\": $done / $total..."
                    }
                }
            }
        }
        portCancel = null
        if (result.cancelled) {
            setStatus("Spotify import cancelled")
            return ""
        }
        val finalName = SpotifyPort.uniqueName(result.name, playlists.map { it.name })
        playlists += Playlist("shared-${System.currentTimeMillis()}", finalName, result.tracks)
        savePlaylists()
        setStatus("Imported playlist '$finalName'")
        portSummary = PortSummary(
            summary = "Ported ${result.tracks.size}/${result.total} songs into \"$finalName\"",
            note = if (result.truncated) "Note: Spotify's public embed caps playlists at 100 tracks." else "",
            failed = result.failed,
        )
        return ""
    }

    fun cancelPort() {
        portCancel?.set(true)
    }

    fun updateSearchSuggestions(query: String, onlineSource: OnlineSource?) {
        suggestJob?.cancel()
        val gen = ++suggestGeneration
        val trimmed = query.trim()
        if (onlineSource == null || trimmed.isEmpty() ||
            trimmed.startsWith("http://", ignoreCase = true) ||
            trimmed.startsWith("https://", ignoreCase = true)
        ) {
            searchSuggestions = emptyList()
            return
        }
        val localMatches = collectLocalSuggestions(trimmed, recents + library, SEARCH_SUGGESTION_LIMIT)
        searchSuggestions = localMatches
        suggestJob = viewModelScope.launch {
            delay(SEARCH_SUGGESTION_DEBOUNCE_MS)
            val remote = withContext(Dispatchers.IO) {
                runCatching { Online.fetchSearchSuggestions(trimmed, SEARCH_SUGGESTION_LIMIT) }
                    .getOrDefault(emptyList())
            }
            if (suggestGeneration == gen) {
                searchSuggestions = mergeSearchSuggestions(localMatches, remote, SEARCH_SUGGESTION_LIMIT)
            }
        }
    }

    fun clearSearchSuggestions() {
        suggestGeneration++
        suggestJob?.cancel()
        suggestJob = null
        searchSuggestions = emptyList()
    }

    fun openArtist(track: Track) {
        openArtistByName(
            name = track.artist,
            channelId = track.channelId,
            channelUrl = track.channelUrl,
            source = track.source,
        )
    }

    fun openArtistByName(
        name: String,
        channelId: String? = null,
        channelUrl: String? = null,
        source: String = "",
    ) {
        val trimmed = name.trim()
        if (trimmed.isEmpty() || trimmed.equals("Unknown Artist", ignoreCase = true)) return
        artistJob?.cancel()
        val gen = ++artistGeneration
        val resolvedSource = source.ifBlank { online.label }
        artistSheetOpen = true
        artistName = trimmed
        artistSource = resolvedSource
        artistBrowserUrl = Online.artistBrowserUrl(trimmed, channelId, channelUrl, resolvedSource)
        artistTracks = emptyList()
        artistError = null
        if (resolvedSource.equals(Track.SOURCE_LOCAL, ignoreCase = true)) {
            artistTracks = library.filter { it.artist.equals(trimmed, ignoreCase = true) }
            artistLoading = false
            return
        }
        artistLoading = true
        artistJob = viewModelScope.launch {
            try {
                val tracks = withContext(Dispatchers.IO) {
                    Online.fetchArtistTracks(trimmed, channelId, channelUrl, resolvedSource)
                }
                if (artistGeneration == gen) {
                    artistTracks = tracks.distinctBy { it.id }
                    if (artistTracks.isEmpty()) {
                        artistError = "No tracks found for this artist."
                    }
                }
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                if (artistGeneration == gen) {
                    artistError = e.message ?: "Unable to load artist tracks"
                }
            } finally {
                if (artistGeneration == gen) {
                    artistLoading = false
                }
            }
        }
    }

    fun closeArtist() {
        artistGeneration++
        artistJob?.cancel()
        artistJob = null
        artistSheetOpen = false
        artistTracks = emptyList()
        artistLoading = false
        artistError = null
        artistBrowserUrl = null
    }

    fun playArtistAll(shuffle: Boolean = false) {
        if (artistTracks.isEmpty()) return
        if (shuffle) {
            shuffleTracks(artistTracks)
        } else {
            play(artistTracks, 0)
        }
    }

    override fun onCleared() {
        cancelSpeculativePrewarm()
        clearSearchSuggestions()
        closeArtist()
        statsTicker?.cancel()
        closeLyrics()
        closeStats()
        controller?.let { playTracker.onPosition(it.currentPosition / 1000.0, it.isPlaying) }
        playTracker.onFinished()
        controller?.removeListener(listener)
        MediaController.releaseFuture(controllerFuture)
        super.onCleared()
    }

    private companion object {
        const val MAX_RECENTS = 50
        const val UP_NEXT_TOKEN = "flyplayer.upNext"
    }
}
