package com.flyster67.flyplayer.ui

import android.app.Application
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.os.Bundle
import android.os.SystemClock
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
import androidx.media3.session.SessionCommand
import androidx.media3.session.SessionToken
import com.flyster67.flyplayer.data.DEFAULT_JAM_RELAY_URL
import com.flyster67.flyplayer.data.Jam
import com.flyster67.flyplayer.data.JamClient
import com.flyster67.flyplayer.data.JamEvent
import com.flyster67.flyplayer.data.JamInbox
import com.flyster67.flyplayer.data.JamPayload
import com.flyster67.flyplayer.data.JamRole
import com.flyster67.flyplayer.data.LibraryStore
import com.flyster67.flyplayer.data.HomeSummary
import com.flyster67.flyplayer.data.SavedSession
import com.flyster67.flyplayer.data.SessionStore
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
import com.flyster67.flyplayer.data.ResolutionJob
import com.flyster67.flyplayer.data.OfflineRegistry
import com.flyster67.flyplayer.data.OfflineDownloadManager
import com.flyster67.flyplayer.data.OfflineDownloadState
import com.flyster67.flyplayer.data.PlaylistOfflineStats
import com.flyster67.flyplayer.data.trackKey
import com.flyster67.flyplayer.data.isDownloadable
import com.flyster67.flyplayer.data.OnlineSource
import com.flyster67.flyplayer.data.MAX_PLAYLIST_IMPORT_TRACKS
import com.flyster67.flyplayer.data.appendImported
import com.flyster67.flyplayer.data.SpotifyPort
import com.flyster67.flyplayer.data.Track
import com.flyster67.flyplayer.data.StatsStore
import com.flyster67.flyplayer.data.WrappedSummary
import com.flyster67.flyplayer.data.dedupTracks
import com.flyster67.flyplayer.data.moveTrack
import com.flyster67.flyplayer.data.sortTracks
import com.flyster67.flyplayer.data.scanMediaStore
import com.flyster67.flyplayer.data.scanPickedFolders
import com.flyster67.flyplayer.playback.PlaybackService
import com.flyster67.flyplayer.playback.FisherYatesShuffle
import com.flyster67.flyplayer.playback.UpNextQueue
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import java.io.File
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicLong

// Serialize edits including the snapshot and publication, so quick taps build on the last commit.
// Short writes (including the final session snapshot) must finish after onCleared.
private val saveScope = CoroutineScope(SupervisorJob() + Dispatchers.Main.immediate)
private val saveLock = Mutex()

internal const val SPECULATIVE_PREWARM_LIMIT = 5
internal const val SEARCH_SUGGESTION_LIMIT = 6
internal const val SEARCH_SUGGESTION_DEBOUNCE_MS = 180L
internal const val SLEEP_FADE_MS = 3_000L
internal const val SLEEP_FADE_STEPS = 15
internal const val SEARCH_PAGE_CACHE_MAX_ENTRIES = 32

data class SearchPageKey(
    val source: OnlineSource,
    val normalizedQuery: String,
    val page: Int,
)

internal fun searchPageKey(source: OnlineSource, query: String, page: Int): SearchPageKey =
    SearchPageKey(source, query.trim().lowercase(), page.coerceAtLeast(1))

internal fun resolvePlaylist(playlists: List<Playlist>, playlistId: String?): Playlist? {
    if (playlistId == null) return null
    return playlists.firstOrNull { it.id == playlistId }
}

internal fun visiblePlaylistTracks(
    playlists: List<Playlist>,
    playlistId: String?,
    sortMode: PlaylistSortMode = PlaylistSortMode.Order,
): List<Track> {
    val playlist = resolvePlaylist(playlists, playlistId) ?: return emptyList()
    return sortTracks(playlist.tracks, sortMode)
}

internal fun Player.shouldPause() = currentMediaItem != null && playWhenReady &&
    playbackState != Player.STATE_ENDED && playbackState != Player.STATE_IDLE

enum class SleepTimerOption(val label: String, val durationMs: Long?) {
    Off("Off", null),
    Min15("15m", 15 * 60_000L),
    Min30("30m", 30 * 60_000L),
    Min60("60m", 60 * 60_000L),
    EndOfTrack("End of Track", -1L),
}

internal fun computeSleepFadeVolume(baseVolume: Float, step: Int, totalSteps: Int): Float {
    val safeBase = if (baseVolume.isFinite()) baseVolume.coerceIn(0f, 1f) else 1f
    if (totalSteps <= 0) return 0f
    val clampedStep = step.coerceIn(0, totalSteps)
    val factor = 1f - (clampedStep.toFloat() / totalSteps.toFloat())
    return (safeBase * factor).coerceIn(0f, 1f)
}

internal fun formatSleepRemaining(seconds: Int): String {
    val safe = seconds.coerceAtLeast(0)
    val mins = safe / 60
    val secs = safe % 60
    return if (mins > 0) String.format(java.util.Locale.US, "%d:%02d", mins, secs) else "${secs}s"
}

internal fun formatSessionPosition(positionSec: Double): String {
    val safe = if (positionSec.isFinite()) positionSec.coerceAtLeast(0.0).toLong() else 0L
    val mins = safe / 60L
    val secs = safe % 60L
    return String.format(java.util.Locale.US, "%d:%02d", mins, secs)
}

internal fun extractYouTubeVideoIdForRadio(track: Track): String? {
    if (!track.source.equals(Track.SOURCE_YOUTUBE, ignoreCase = true)) {
        return Online.extractYoutubeVideoId(track.url)
    }
    if (track.id.length == 11 && track.id.all { it.isLetterOrDigit() || it == '_' || it == '-' }) {
        return track.id
    }
    return Online.extractYoutubeVideoId(track.url)
}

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
    private val offlineStore = OfflineRegistry.initialize(app.filesDir)
    private val offlineDownloads = OfflineDownloadManager(offlineStore, viewModelScope)
    var offlineCacheBytes by mutableLongStateOf(0L)
        private set
    var offlineTrackCount by mutableIntStateOf(0)
        private set
    var offlineDownloadState by mutableStateOf(OfflineDownloadState())
        private set
    private var offlineRevision by mutableLongStateOf(0L)
    private var offlineLoaded by mutableStateOf(false)

    fun playlistOfflineStats(playlist: Playlist): PlaylistOfflineStats {
        offlineRevision
        if (!offlineLoaded) return PlaylistOfflineStats(playlist.tracks.count { it.isDownloadable() }, 0)
        return offlineStore.playlistOfflineStats(playlist)
    }

    fun downloadPlaylistOffline(playlistId: String) {
        playlists.firstOrNull { it.id == playlistId }?.let(offlineDownloads::download)
    }

    fun cancelOfflineDownload() = offlineDownloads.cancel()

    fun removePlaylistOffline(playlistId: String) = editOfflineCache { offlineStore.removePlaylist(playlistId) }

    fun clearOfflineCache() = editOfflineCache { offlineStore.clearAll() }

    private fun editOfflineCache(edit: () -> Unit) {
        viewModelScope.launch {
            try {
                offlineDownloads.editCache(edit)
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (failure: Exception) {
                setStatus(failure.message ?: "Unable to update offline cache")
            }
        }
    }
    private val sessionStore = SessionStore(File(app.filesDir, "session.json"))
    private val uiSettingsStore = UiSettingsStore(File(app.filesDir, "ui_settings.json"))
    var uiSettings by mutableStateOf(uiSettingsStore.load())
        private set

    var savedSession by mutableStateOf(sessionStore.load())
        private set

    private var sleep by mutableStateOf(PlaybackService.sleepState.value)
    val sleepTimerOption get() = sleep.option
    val sleepTimerRemainingSec get() = sleep.remainingSec

    private val playedYoutubeIds = mutableSetOf<String>()
    private var radioJob: Job? = null
    private var radioGeneration = 0L

    private val jamClient = JamClient()
    var jamRole by mutableStateOf(JamRole.Idle)
        private set
    var jamRoomCode by mutableStateOf<String?>(null)
        private set
    var jamStatus by mutableStateOf("")
        private set
    var jamError by mutableStateOf<String?>(null)
        private set
    var jamOpenRequested by mutableStateOf(false)
        private set
    private var applyingRemoteJam = false
    private val playbackGeneration = AtomicLong()
    private var pendingDeepLinkJamCode: String? = null

    var saveError by mutableStateOf<String?>(null)
        private set

    fun dismissSaveError() { saveError = null }

    private suspend fun commit(label: String, write: () -> Result<Unit>): Boolean {
        val error = withContext(Dispatchers.IO) { write() }.exceptionOrNull() ?: return true
        val message = "Couldn't save $label. " + (error.message ?: "Check free space and retry.")
        saveError = message
        setStatus(message, isError = true)
        return false
    }

    fun updateUiSettings(settings: UiSettings, onSaved: () -> Unit) {
        val cleaned = settings.copy(jamRelayUrl = settings.jamRelayUrl.trim())
        saveScope.launch {
            saveLock.withLock {
                if (!commit("settings") { uiSettingsStore.save(cleaned) }) return@launch
                uiSettings = cleaned
                prefs.edit().putBoolean(PlaybackService.PREF_LOUDNESS_NORM, cleaned.loudnessNorm).apply()
                sendLoudnessCommand(controller, cleaned.loudnessNorm)
                syncAudioSettings(controller)
                if (viewModelScope.isActive) onSaved()
            }
        }
    }

    private fun sendLoudnessCommand(player: MediaController?, enabled: Boolean) {
        if (player == null) return
        val args = Bundle().apply { putBoolean(PlaybackService.EXTRA_LOUDNESS_ENABLED, enabled) }
        runCatching {
            player.sendCustomCommand(SessionCommand(PlaybackService.ACTION_SET_LOUDNESS_NORM, Bundle.EMPTY), args)
        }
    }

    fun updateEq(config: com.flyster67.flyplayer.playback.EqConfig) {
        val clean = config.clamped()
        val settings = uiSettings.copy(eqEnabled = clean.enabled, eqPreset = clean.preset, eqBands = clean.bands,
            bassBoostEnabled = clean.bassBoostEnabled, bassBoostAmount = clean.bassBoostAmount)
        uiSettings = settings
        syncAudioSettings(controller)
        saveScope.launch {
            saveLock.withLock { commit("equalizer") { uiSettingsStore.save(settings) } }
        }
    }

    private fun syncAudioSettings(player: MediaController?) {
        val config = uiSettings.toEqConfig()
        prefs.edit().putBoolean(PlaybackService.PREF_AUTO_SLEEP, uiSettings.autoSleep)
            .putBoolean("eqEnabled", config.enabled).putString("eqPreset", config.preset)
            .putBoolean("bassBoostEnabled", config.bassBoostEnabled).putInt("bassBoostAmount", config.bassBoostAmount)
            .also { editor -> config.bands.forEachIndexed { index, gain -> editor.putFloat("eqBand$index", gain) } }.apply()
        sendAudioCommand(player, PlaybackService.ACTION_SET_AUTO_SLEEP, Bundle().apply { putBoolean("enabled", uiSettings.autoSleep) })
        sendAudioCommand(player, PlaybackService.ACTION_SET_EQ, Bundle().apply {
            putBoolean("eqEnabled", config.enabled)
            putString("eqPreset", config.preset)
            putFloatArray("eqBands", config.bands.toFloatArray())
            putBoolean("bassBoostEnabled", config.bassBoostEnabled)
            putInt("bassBoostAmount", config.bassBoostAmount)
        })
        syncJamActive()
    }

    private fun sendAudioCommand(player: MediaController?, action: String, args: Bundle) {
        runCatching { player?.sendCustomCommand(SessionCommand(action, Bundle.EMPTY), args) }
    }

    private fun syncJamActive() {
        sendAudioCommand(controller, PlaybackService.ACTION_SET_JAM_ACTIVE, Bundle().apply { putBoolean("active", jamRole != JamRole.Idle) })
    }

    private val localMetadata = LocalMetadataStore(app.filesDir)
    private var overrides = localMetadata.loadAll()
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

    // Results of the online tab being shown; page cache is keyed by (source, normalized_query, page).
    private var online = OnlineSource.YouTube
    private class OnlineCache(
        val query: String,
        val normalizedQuery: String,
        val page: Int,
        val tracks: List<Track>,
        val results: Online.Results?,
    )
    private val onlineCache = mutableMapOf<OnlineSource, OnlineCache>()
    private val searchPageCache = object : LinkedHashMap<SearchPageKey, Online.Results>(
        SEARCH_PAGE_CACHE_MAX_ENTRIES,
        0.75f,
        true,
    ) {
        override fun removeEldestEntry(eldest: MutableMap.MutableEntry<SearchPageKey, Online.Results>?): Boolean =
            size > SEARCH_PAGE_CACHE_MAX_ENTRIES
    }
    var onlineTracks by mutableStateOf<List<Track>>(emptyList())
        private set
    var onlineLoading by mutableStateOf(false)
        private set
    var loadingMore by mutableStateOf(false)
        private set
    var canLoadMore by mutableStateOf(false)
        private set
    var showRetry by mutableStateOf(false)
        private set
    private var lastResults: Online.Results? = null
    private var lastQuery = ""
    private var currentPage = 1
    private val playlistIdSeq = AtomicLong(1L)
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
    private var playlistResolution: ResolutionJob? = null

    var controller by mutableStateOf<MediaController?>(null)
        private set
    var currentId by mutableStateOf<String?>(null)
        private set
    var metadata by mutableStateOf(MediaMetadata.EMPTY)
        private set
    var showPause by mutableStateOf(false)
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
    var volume by mutableFloatStateOf(prefs.getFloat("volume", 1f).let { if (it.isFinite()) it.coerceIn(0f, 1f) else 0f })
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
            playbackGeneration.incrementAndGet()
            activeTrack = findTrack(mediaItem?.mediaId)
            activeTrack?.let { extractYouTubeVideoIdForRadio(it)?.let { vid -> playedYoutubeIds.add(vid) } }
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
            persistSession(player)
            if (jamRole == JamRole.Host && !applyingRemoteJam) {
                publishJamState(player)
            }
        }

        override fun onIsPlayingChanged(isPlaying: Boolean) {
            val player = controller ?: return
            if (!isPlaying && player.currentMediaItem != null) {
                persistSession(player)
            }
            if (jamRole == JamRole.Host && !applyingRemoteJam && !startingPlayback) {
                publishJamState(player)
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
                persistSession(player)
                if (PlaybackService.sleepState.value.blocksRadio(SystemClock.elapsedRealtime())) {
                    cancelRadioFetch()
                } else if (uiSettings.radioAutoplay && repeatMode == Player.REPEAT_MODE_OFF) {
                    fetchAndPlayRadio(player)
                } else {
                    setStatus("Queue finished.")
                }
            } else if (playbackState == Player.STATE_ENDED || playbackState == Player.STATE_IDLE) {
                isBuffering = false
                pendingPlayTrackId = null
            }
        }
    }

    init {
        viewModelScope.launch {
            offlineStore.revision.collect { revision ->
                val (bytes, count) = withContext(Dispatchers.IO) {
                    offlineStore.totalCacheBytes() to offlineStore.cachedTrackCount()
                }
                offlineCacheBytes = bytes
                offlineTrackCount = count
                offlineLoaded = true
                offlineRevision = revision
            }
        }
        viewModelScope.launch {
            offlineDownloads.state.collect { offlineDownloadState = it }
        }
        viewModelScope.launch {
            PlaybackService.sleepState.collect { next ->
                if (sleep.expirations != next.expirations) {
                    cancelRadioFetch()
                    setStatus("Sleep timer paused playback")
                }
                sleep = next
            }
        }
        Online.initCacheDir(app.cacheDir)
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
            PlaybackService.timer?.changeVolume(volume)
            controller = connected
            sendLoudnessCommand(connected, uiSettings.loudnessNorm)
            syncAudioSettings(connected)
            sync(connected)
            pendingDeepLinkJamCode?.let { code ->
                pendingDeepLinkJamCode = null
                joinJam(code)
            }
        }, ContextCompat.getMainExecutor(app))
    }

    private fun sync(player: Player) {
        if (startingPlayback) return
        currentId = player.currentMediaItem?.mediaId
        metadata = player.mediaMetadata
        isPlaying = player.isPlaying
        showPause = player.shouldPause()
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
                val normalized = query.trim().lowercase()
                val cached = onlineCache[online]
                if (cached != null && cached.normalizedQuery == normalized) {
                    searchJob?.cancel()
                    searchGeneration++
                    onlineLoading = false
                    lastQuery = cached.query
                    currentPage = cached.page
                    lastResults = cached.results
                    onlineTracks = cached.tracks
                    loadingMore = false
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
        loadingMore = false
        currentPage = 1
        lastResults = null
        canLoadMore = false
        showRetry = false
        onlineTracks = recentsFor(online)
        onlineCache[online] = OnlineCache("", "", 1, onlineTracks, null)
        setStatus(recentsStatus())
    }

    private fun showResults(results: Online.Results?, tracks: List<Track>, page: Int = 1) {
        currentPage = page.coerceAtLeast(1)
        lastResults = results
        onlineTracks = tracks
        canLoadMore = results?.hasMore == true
        onlineCache[online] = OnlineCache(lastQuery, lastQuery.trim().lowercase(), currentPage, tracks, results)
    }

    /** Desktop search box: empty shows the recent mix, a pasted link plays directly, anything else searches. */
    fun search(query: String, forceRefresh: Boolean = false) {
        clearSearchSuggestions()
        val trimmed = query.trim()
        lastQuery = trimmed
        searchJob?.cancel()
        cancelSpeculativePrewarm()
        loadingMore = false
        val generation = ++searchGeneration
        if (trimmed.isEmpty()) {
            showRecents()
            return
        }
        showRetry = false
        val source = online
        if (trimmed.startsWith("http://") || trimmed.startsWith("https://")) {
            onlineLoading = true
            val expectedGeneration = playbackGeneration.incrementAndGet()
            val expectedController = controller
            val expectedItem = expectedController?.currentMediaItem
            setStatus("Resolving link...")
            searchJob = viewModelScope.launch {
                try {
                    val track = withContext(Dispatchers.IO) { Online.trackFromUrl(trimmed) }
                    if (searchGeneration == generation) {
                        showResults(null, listOf(track), page = 1)
                        if (expectedGeneration == playbackGeneration.get() && controller === expectedController &&
                            expectedController?.currentMediaItem == expectedItem
                        ) play(listOf(track), 0)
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
        val page1Key = searchPageKey(source, trimmed, page = 1)
        if (!forceRefresh) {
            searchPageCache[page1Key]?.let { cached ->
                onlineLoading = false
                showResults(cached, cached.tracks, page = 1)
                setStatus(if (cached.tracks.isEmpty()) "No tracks found" else "${cached.tracks.size} tracks")
                return
            }
        } else {
            searchPageCache.keys.removeAll { it.source == source && it.normalizedQuery == page1Key.normalizedQuery }
        }
        onlineLoading = true
        setStatus("Searching...")
        searchJob = viewModelScope.launch {
            try {
                val results = withContext(Dispatchers.IO) { Online.search(source, trimmed) }
                if (searchGeneration == generation) {
                    if (results.tracks.isNotEmpty()) {
                        searchPageCache[page1Key] = results
                    }
                    showResults(results, results.tracks, page = 1)
                    setStatus(if (results.tracks.isEmpty()) "No tracks found" else "${results.tracks.size} tracks")
                    scheduleSpeculativePrewarm(results.tracks)
                }
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                if (searchGeneration == generation) {
                    showResults(null, emptyList(), page = 1)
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
        search(lastQuery, forceRefresh = true)
    }

    fun loadMore() {
        val previous = lastResults ?: return
        if (onlineLoading || loadingMore || !previous.hasMore) {
            return
        }
        onlineLoading = true
        loadingMore = true
        showRetry = false
        val source = online
        val nextPage = currentPage + 1
        val key = searchPageKey(source, lastQuery, nextPage)
        val generation = ++searchGeneration
        setStatus("Loading...")
        searchJob = viewModelScope.launch {
            try {
                val cached = searchPageCache[key]
                val results = cached ?: withContext(Dispatchers.IO) { Online.loadMore(source, previous) }
                if (searchGeneration == generation) {
                    if (cached == null && results.tracks.isNotEmpty()) {
                        searchPageCache[key] = results
                    }
                    val (merged, addedCount) = Online.appendUniqueTracks(onlineTracks, results.tracks)
                    if (addedCount == 0 && (!results.hasMore || results.tracks.isEmpty())) {
                        val exhausted = Online.Results(tracks = emptyList())
                        showResults(exhausted, onlineTracks, page = currentPage)
                        setStatus("No more tracks")
                    } else if (addedCount == 0) {
                        showResults(results, onlineTracks, page = nextPage)
                        setStatus("${onlineTracks.size} tracks")
                    } else {
                        showResults(results, merged, page = nextPage)
                        setStatus("${merged.size} tracks")
                    }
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
                    loadingMore = false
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
        applyLocalMetadata(tracks, overrides)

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

    private suspend fun savePlaylists(next: List<Playlist>): Boolean {
        val snapshot = next.map { it.copy(tracks = originalTracks(it.tracks)) }
        if (!commit("playlists") { store.savePlaylists(snapshot) }) return false
        val removed = playlists.mapNotNull { previous ->
            val current = next.firstOrNull { it.id == previous.id }
            val keys = current?.tracks?.map(::trackKey)?.toSet().orEmpty()
            val removedKeys = previous.tracks.map(::trackKey).toSet() - keys
            if (current == null || removedKeys.isNotEmpty()) Triple(previous.id, current == null, removedKeys) else null
        }
        playlists.clear()
        playlists.addAll(next)
        if (removed.isNotEmpty()) {
            try {
                offlineDownloads.editCache {
                    removed.forEach { (id, deleted, keys) ->
                        if (deleted) offlineStore.removePlaylist(id)
                        else keys.forEach { offlineStore.prunePlaylistTrack(id, it) }
                    }
                }
            } catch (failure: Exception) {
                if (failure is CancellationException) throw failure
                setStatus(failure.message ?: "Unable to update offline cache")
            }
        }
        return true
    }

    @OptIn(UnstableApi::class)
    private fun refreshLocalMetadata() {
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

    suspend fun saveLocalMetadata(track: Track, title: String, artist: String, album: String, coverUri: Uri?) = saveLock.withLock {
        require(track.isLocal)
        originalTracks(listOf(track))
        overrides = withContext(Dispatchers.IO) {
            localMetadata.updateOverride(track.id) { previous ->
                val cover = if (coverUri == null) previous?.coverPath.orEmpty() else {
                    localMetadata.importCoverImage(getApplication(), track.id, coverUri) ?: error("Unable to read cover image")
                }
                LocalMetadataOverride(title.trim(), artist.trim(), album.trim(), cover)
            }
            localMetadata.loadAll()
        }
        refreshLocalMetadata()
        setStatus("Local metadata saved")
    }

    suspend fun clearLocalMetadata(track: Track) = saveLock.withLock {
        require(track.isLocal)
        overrides = withContext(Dispatchers.IO) {
            localMetadata.clearOverride(track.id)
            localMetadata.loadAll()
        }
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
        if (track.isLocal || track.url.isBlank() || OfflineRegistry.lookupLocalFile(trackKey(track)) != null) return
        scheduleSpeculativePrewarm(listOf(track))
    }

    private fun scheduleSpeculativePrewarm(tracks: List<Track>) {
        cancelSpeculativePrewarm()
        val urls = selectSpeculativePrewarmUrls(tracks).filter { OfflineRegistry.lookupLocalFile(it) == null }
        if (urls.isEmpty()) return
        val generation = speculativeGeneration.get()
        speculativeJob = viewModelScope.launch {
            withContext(Dispatchers.IO) {
                runSpeculativePrewarm(
                    urls = urls,
                    expectedGeneration = generation,
                    currentGeneration = speculativeGeneration::get,
                    isActive = { isActive },
                    prewarmOne = { url ->
                        if (OfflineRegistry.lookupLocalFile(url) == null) {
                            Online.prewarmFastOnly(url) { isActive && speculativeGeneration.get() == generation }
                        } else false
                    },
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
    fun play(queue: List<Track>, index: Int, startPositionMs: Long = 0L, autoPlay: Boolean = true) {
        val player = controller ?: return
        val track = queue.getOrNull(index) ?: return
        playbackGeneration.incrementAndGet()
        cancelRadioFetch()
        playTracker.onPosition(player.currentPosition / 1000.0, player.isPlaying)
        playTracker.onFinished()
        trackedId = null
        playbackTracks = applyLocalMetadata(queue)
        val resolvedTrack = playbackTracks.getOrNull(index) ?: track
        extractYouTubeVideoIdForRadio(resolvedTrack)?.let { playedYoutubeIds.add(it) }
        currentId = resolvedTrack.id
        activeTrack = resolvedTrack
        metadata = resolvedTrack.toMediaItem().mediaMetadata
        durationMs = resolvedTrack.durationSec.coerceAtLeast(0) * 1000L
        isBuffering = !resolvedTrack.isLocal && autoPlay
        pendingPlayTrackId = if (!resolvedTrack.isLocal && autoPlay) resolvedTrack.id else null
        setStatus(
            when {
                !autoPlay -> "Paused: ${resolvedTrack.title}"
                resolvedTrack.isLocal -> "Playing: ${resolvedTrack.title}"
                else -> "Buffering: ${resolvedTrack.title}"
            }
        )
        startingPlayback = true
        try {
            setPlaybackQueue(player, playbackTracks, index, startPositionMs.coerceAtLeast(0L))
            player.prepare()
            if (autoPlay) player.play() else player.pause()
        } finally {
            startingPlayback = false
        }
        showPause = player.shouldPause()
        if (player.playbackState != Player.STATE_IDLE) {
            sync(player)
        }
        if (!resolvedTrack.isLocal) {
            recordRecent(resolvedTrack)
        }
        persistSession(player, resolvedTrack, startPositionMs.coerceAtLeast(0L) / 1000.0)
        if (jamRole == JamRole.Host && !applyingRemoteJam) {
            publishJamState(player, resolvedTrack, paused = !autoPlay, posSecs = startPositionMs.coerceAtLeast(0L) / 1000.0)
        }
    }

    private fun persistSession(
        player: Player? = controller,
        explicitTrack: Track? = null,
        explicitPosSec: Double? = null,
    ) {
        val track = explicitTrack ?: currentTrack() ?: return
        if (track.id.isBlank() && track.url.isBlank()) return
        val posSec = explicitPosSec ?: ((player?.currentPosition ?: 0L).coerceAtLeast(0L) / 1000.0)
        val safePos = if (posSec.isFinite()) posSec.coerceAtLeast(0.0) else 0.0
        saveScope.launch {
            saveLock.withLock {
                if (commit("session") { sessionStore.save(track, safePos) }) {
                    savedSession = SavedSession(track, safePos)
                }
            }
        }
    }

    fun resumeSavedSession() {
        val session = savedSession ?: return
        val posMs = (session.positionSec * 1000.0).toLong().coerceAtLeast(0L)
        play(listOf(session.track), 0, startPositionMs = posMs)
    }

    private fun cancelRadioFetch() {
        radioGeneration++
        radioJob?.cancel()
        radioJob = null
    }

    private fun fetchAndPlayRadio(player: Player) {
        val current = currentTrack() ?: return
        val expectedTrackId = current.id
        val expectedGeneration = playbackGeneration.get()
        val videoId = extractYouTubeVideoIdForRadio(current) ?: run {
            setStatus("Queue finished.")
            return
        }
        if (radioJob?.isActive == true) return
        val expiration = PlaybackService.sleepState.value.expirations
        val gen = ++radioGeneration
        setStatus("Loading radio...")
        val playedSnapshot = playedYoutubeIds.toSet() + videoId
        radioJob = viewModelScope.launch {
            val radioTracks = withContext(Dispatchers.IO) {
                runCatching { Online.fetchRadioTracks(videoId, playedSnapshot) }.getOrDefault(emptyList())
            }
            if (radioGeneration != gen) return@launch
            if (controller !== player || expectedGeneration != playbackGeneration.get() ||
                player.currentMediaItem?.mediaId != expectedTrackId
            ) return@launch
            if (!uiSettings.radioAutoplay ||
                repeatMode != Player.REPEAT_MODE_OFF ||
                jamClient.role() == JamRole.Guest ||
                expiration != PlaybackService.sleepState.value.expirations ||
                PlaybackService.sleepState.value.blocksRadio(SystemClock.elapsedRealtime()) ||
                player.isPlaying ||
                player.playbackState != Player.STATE_ENDED ||
                currentTrack()?.id != expectedTrackId
            ) {
                return@launch
            }
            if (radioTracks.isEmpty()) {
                setStatus("Queue finished.")
                return@launch
            }
            val startIndex = playbackTracks.size
            playbackTracks = playbackTracks + radioTracks
            play(playbackTracks, startIndex)
            setStatus("Radio: ${radioTracks.first().title}")
        }
    }

    fun setSleepTimer(option: SleepTimerOption) {
        val timer = PlaybackService.timer ?: return setStatus("Player not connected", isError = true)
        timer.set(option)
        if (option == SleepTimerOption.EndOfTrack) cancelRadioFetch()
        setStatus("Sleep timer: " + option.label)
    }

    fun consumeJamOpenRequest() {
        jamOpenRequested = false
    }

    fun handleJamDeepLink(code: String) {
        jamOpenRequested = true
        if (controller == null) {
            pendingDeepLinkJamCode = code
            jamRoomCode = code
            jamStatus = "Connecting to $code..."
            return
        }
        joinJam(code)
    }

    fun hostJam(): String {
        jamError = null
        val relay = uiSettings.jamRelayUrl.ifBlank { DEFAULT_JAM_RELAY_URL }
        val code = jamClient.host(relay, jamInbox())
        jamRole = JamRole.Host
        syncJamActive()
        jamRoomCode = code
        publishJamState()
        return code
    }

    fun joinJam(input: String): Boolean {
        cancelRadioFetch()
        jamError = null
        val relay = uiSettings.jamRelayUrl.ifBlank { DEFAULT_JAM_RELAY_URL }
        val result = jamClient.join(input, relay, jamInbox())
        return result.fold(
            onSuccess = { true },
            onFailure = { err ->
                jamError = err.message ?: "Invalid Jam code or link"
                false
            },
        )
    }

    fun leaveJam() {
        jamClient.leave()
        playbackGeneration.incrementAndGet()
        jamRole = JamRole.Idle
        syncJamActive()
        jamRoomCode = null
        jamStatus = ""
        jamError = null
    }

    private fun publishJamState(
        player: Player? = controller,
        explicitTrack: Track? = null,
        paused: Boolean? = null,
        posSecs: Double? = null,
    ) {
        if (jamClient.role() != JamRole.Host) return
        val track = explicitTrack ?: currentTrack()
        val isPaused = paused ?: (player?.shouldPause() != true)
        val pos = posSecs ?: ((player?.currentPosition ?: 0L).coerceAtLeast(0L) / 1000.0)
        val payload = JamPayload(
            trackUrl = track?.url.orEmpty(),
            title = track?.title.orEmpty(),
            artist = track?.artist.orEmpty(),
            source = track?.source.orEmpty(),
            paused = isPaused,
            posSecs = pos,
            updatedAtMs = Jam.nowUnixMs(),
            hostName = uiSettings.displayName.ifBlank { "Host" },
        )
        jamClient.publish(payload)
    }

    private fun jamInbox() = JamInbox(
        dispatch = { deliver -> viewModelScope.launch(Dispatchers.Main) { deliver() } },
        deliver = { inbox, event ->
            if (jamClient.isCurrent(inbox)) when (event) {
                is JamEvent.Connected -> {
                    jamRole = event.role
                    syncJamActive()
                    jamRoomCode = event.code
                    jamError = null
                }
                is JamEvent.Status -> jamStatus = event.message
                is JamEvent.Error -> jamError = event.message
                is JamEvent.Left -> Unit // leaveJam already cleared the room synchronously.
                is JamEvent.State -> if (jamClient.role() == JamRole.Guest) applyRemoteJamState(event.payload)
            }
        },
    )

    private fun applyRemoteJamState(payload: JamPayload) {
        val player = controller ?: return
        val targetPosSecs = Jam.computeTargetPosition(payload, Jam.nowUnixMs())
        val targetPosMs = (targetPosSecs * 1000.0).toLong().coerceAtLeast(0L)
        val item = player.currentMediaItem
        applyingRemoteJam = true
        try {
            if (payload.trackUrl.isBlank()) {
                playbackGeneration.incrementAndGet()
                player.pause()
                jamStatus = "Host paused"
                return
            }
            val sameTrack = item?.requestMetadata?.mediaUri?.toString() == payload.trackUrl
            if (!sameTrack) {
                val source = payload.source.ifBlank { Track.SOURCE_YOUTUBE }
                val id = Online.extractYoutubeVideoId(payload.trackUrl) ?: payload.trackUrl
                val remoteTrack = Track(
                    id = id,
                    title = payload.title.ifBlank { "Jam Track" },
                    artist = payload.artist.ifBlank { payload.hostName },
                    url = payload.trackUrl,
                    artUrl = "",
                    durationSec = 0,
                    source = source,
                )
                play(listOf(remoteTrack), 0, startPositionMs = targetPosMs, autoPlay = !payload.paused)
                jamStatus = "Synced: ${remoteTrack.title}"
            } else {
                val currentPosSecs = player.currentPosition.coerceAtLeast(0L) / 1000.0
                if (Jam.shouldNudgeSeek(currentPosSecs, targetPosSecs)) {
                    player.seekTo(targetPosMs)
                }
                if (payload.paused && player.playWhenReady) {
                    player.pause()
                } else if (!payload.paused && !player.playWhenReady) {
                    player.play()
                }
            }
        } finally {
            applyingRemoteJam = false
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
        saveScope.launch {
            saveLock.withLock {
                val next = (listOf(track) + recents.filterNot { it.id == track.id })
                    .take(MAX_RECENTS * OnlineSource.entries.size)
                if (commit("recents") { store.saveRecents(next) }) {
                    recents.clear()
                    recents.addAll(next)
                }
            }
        }
    }

    fun togglePlay() {
        val player = controller ?: return
        if (player.shouldPause()) {
            player.pause()
            persistSession(player)
            if (jamClient.role() == JamRole.Host && !applyingRemoteJam) {
                publishJamState(player, paused = true)
            }
        } else {
            if (player.playbackState == Player.STATE_IDLE && player.mediaItemCount > 0) player.prepare()
            player.play()
            if (jamClient.role() == JamRole.Host && !applyingRemoteJam) {
                publishJamState(player, paused = false)
            }
        }
    }

    fun next() {
        controller?.seekToNextMediaItem()
    }

    fun previous() {
        controller?.seekToPreviousMediaItem()
    }

    fun seekTo(positionMs: Long) {
        val player = controller ?: return
        player.seekTo(positionMs)
        if (player.playbackState == Player.STATE_IDLE && player.mediaItemCount > 0) player.prepare()
        persistSession(player, explicitPosSec = positionMs.coerceAtLeast(0L) / 1000.0)
        if (jamRole == JamRole.Host && !applyingRemoteJam) {
            publishJamState(player, posSecs = positionMs.coerceAtLeast(0L) / 1000.0)
        }
    }

    fun changeVolume(value: Float) {
        volume = if (value.isFinite()) value.coerceIn(0f, 1f) else 0f
        PlaybackService.timer?.changeVolume(volume)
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
        saveScope.launch {
            saveLock.withLock {
                val next = if (isFavorite(track)) {
                    favorites.filterNot { it.id == track.id }
                } else favorites + applyLocalMetadata(listOf(track))
                val snapshot = originalTracks(next)
                if (commit("favorites") { store.saveFavorites(snapshot) }) {
                    favorites.clear()
                    favorites.addAll(next)
                }
            }
        }
    }

    private fun nextPlaylistId(prefix: String): String =
        "$prefix-${System.currentTimeMillis()}-${playlistIdSeq.getAndIncrement()}"

    fun createPlaylist(name: String, track: Track? = null) {
        saveScope.launch {
            saveLock.withLock {
                val created = Playlist(nextPlaylistId("android"), name.trim().ifEmpty { "New Playlist" },
                    if (track == null) emptyList() else applyLocalMetadata(listOf(track)))
                if (savePlaylists(playlists + created) && track != null) {
                    setStatus("Created '" + created.name + "' & added track")
                }
            }
        }
    }

    fun renamePlaylist(playlist: Playlist, name: String) {
        updatePlaylist(playlist) { it.copy(name = name.trim().ifEmpty { "Untitled Playlist" }) }
    }

    fun deletePlaylist(playlist: Playlist) {
        saveScope.launch {
            saveLock.withLock {
                if (savePlaylists(playlists.filterNot { it.id == playlist.id })) playlistSortModes.remove(playlist.id)
            }
        }
    }

    fun addToPlaylist(playlist: Playlist, track: Track) {
        addToPlaylist(playlist.id, track)
    }

    fun addToPlaylist(playlistId: String, track: Track) {
        saveScope.launch {
            saveLock.withLock {
                val current = playlists.firstOrNull { it.id == playlistId } ?: return@launch
                if (current.tracks.any { it.id == track.id }) {
                    setStatus("Already in '" + current.name + "'")
                    return@launch
                }
                val updated = current.copy(tracks = current.tracks + applyLocalMetadata(listOf(track)))
                if (savePlaylists(playlists.map { if (it.id == playlistId) updated else it })) {
                    setStatus("Added to '" + current.name + "'")
                }
            }
        }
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
        saveScope.launch {
            saveLock.withLock {
                savePlaylists(playlists.map { if (it.id == playlist.id) change(it) else it })
            }
        }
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
                is ImportText.UrlList -> {
                    importUrlList(kind.urls)
                }
                is ImportText.Spotify -> {
                    portSpotify(kind.input)
                }
                is ImportText.YouTubePlaylist, is ImportText.SoundCloudSet -> importOnlinePlaylist(kind)
            }
        } catch (e: CancellationException) {
            throw e
        } catch (e: IllegalArgumentException) {
            e.message ?: "Invalid input"
        } catch (e: Exception) {
            e.message ?: "Import failed"
        } finally {
            portProgress = null
        }
    }

    private suspend fun importOnlinePlaylist(kind: ImportText): String {
        val cancel = AtomicBoolean(false)
        val resolution = ResolutionJob()
        portCancel = cancel
        playlistResolution = resolution
        portProgress = if (kind is ImportText.YouTubePlaylist) "Importing YouTube playlist..." else "Importing SoundCloud set..."
        val main = ContextCompat.getMainExecutor(getApplication())
        try {
            val result = withContext(Dispatchers.IO) {
                resolution.run {
                    val progress: (Int) -> Unit = { count ->
                        main.execute {
                            if (portCancel === cancel && !cancel.get()) portProgress = "Fetching tracks ($count found)..."
                        }
                    }
                    when (kind) {
                        is ImportText.YouTubePlaylist -> Online.importYouTubePlaylist(kind.playlistId, cancel::get, progress)
                        is ImportText.SoundCloudSet -> Online.importSoundCloudSet(kind.url, cancel::get, progress)
                        else -> error("Unsupported playlist")
                    }
                }
            }
            if (cancel.get()) throw CancellationException("Playlist import cancelled")
            importPlaylist(result.title, applyLocalMetadata(result.tracks)) ?: return "Could not save playlist."
            val message = "Imported ${result.tracks.size} tracks" +
                if (result.skippedCount > 0) " (${result.skippedCount} unavailable skipped)" else ""
            setStatus(message)
            return ""
        } finally {
            if (portCancel === cancel) portCancel = null
            if (playlistResolution === resolution) playlistResolution = null
            resolution.cancel()
        }
    }

    private suspend fun importUrlList(urls: List<String>): String {
        val cancel = AtomicBoolean(false)
        portCancel = cancel
        val main = ContextCompat.getMainExecutor(getApplication())
        val tracks = linkedMapOf<String, Track>()
        val skipped = mutableListOf<String>()
        val total = urls.size
        try {
            withContext(Dispatchers.IO) {
                for ((idx, url) in urls.withIndex()) {
                    if (cancel.get() || tracks.size >= MAX_PLAYLIST_IMPORT_TRACKS) break
                    main.execute {
                        if (portCancel === cancel && !cancel.get()) {
                            portProgress = "Importing links: ${idx + 1} / $total..."
                        }
                    }
                    runCatching {
                        if (SpotifyPort.entityRef(url) != null || SpotifyPort.shortUrl(url) != null) {
                            SpotifyPort.port(url, cancel) { _, _, _ -> }.tracks
                        } else if (SpotifyPort.containsLink(url)) {
                            emptyList()
                        } else {
                            Online.playlistFromUrl(url).second
                        }
                    }.onSuccess { found ->
                        if (found.isEmpty()) {
                            skipped += url
                        } else {
                            tracks.appendImported(found)
                        }
                    }.onFailure {
                        skipped += url
                    }
                }
            }
        } finally {
            if (portCancel === cancel) {
                portCancel = null
            }
        }
        if (cancel.get()) {
            setStatus("Link import cancelled")
            return ""
        }
        val unique = tracks.values.toList()
        if (unique.isEmpty()) {
            return "Could not import any of the $total links."
        }
        val finalName = importPlaylist("Imported Links", applyLocalMetadata(unique)) ?: return "Could not save playlist."
        setStatus("Imported ${unique.size} tracks into '$finalName'")
        return if (skipped.isEmpty()) {
            ""
        } else {
            "Imported ${unique.size} tracks; skipped ${skipped.size} link(s)."
        }
    }

    private suspend fun importPlaylist(name: String, tracks: List<Track>): String? = saveLock.withLock {
        val finalName = SpotifyPort.uniqueName(name, playlists.map { it.name })
        val next = Playlist(nextPlaylistId("shared"), finalName, tracks)
        finalName.takeIf { savePlaylists(playlists + next) }
    }

    private suspend fun finishImport(name: String, tracks: List<Track>, skipped: List<String>): String {
        val finalName = importPlaylist(name, applyLocalMetadata(tracks)) ?: return "Could not save playlist."
        setStatus("Imported playlist '$finalName'")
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
        val finalName = importPlaylist(result.name, result.tracks) ?: return "Could not save playlist."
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
        playlistResolution?.cancel()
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
        offlineDownloads.cancel()
        persistSession()
        jamClient.leave()
        jamRole = JamRole.Idle
        syncJamActive()
        radioJob?.cancel()
        radioJob = null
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
