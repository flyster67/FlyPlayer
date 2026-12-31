package com.flyster67.flyplayer.data

import android.net.Uri
import androidx.media3.common.MediaItem
import androidx.media3.common.MimeTypes
import androidx.media3.common.util.UnstableApi
import androidx.media3.datasource.DataSpec
import androidx.media3.datasource.ResolvingDataSource
import org.json.JSONArray
import org.json.JSONObject
import org.schabi.newpipe.extractor.Image
import org.schabi.newpipe.extractor.MediaFormat
import org.schabi.newpipe.extractor.NewPipe
import org.schabi.newpipe.extractor.Page
import org.schabi.newpipe.extractor.ServiceList
import org.schabi.newpipe.extractor.StreamingService
import org.schabi.newpipe.extractor.downloader.Downloader
import org.schabi.newpipe.extractor.downloader.Request
import org.schabi.newpipe.extractor.downloader.Response
import org.schabi.newpipe.extractor.exceptions.ReCaptchaException
import org.schabi.newpipe.extractor.playlist.PlaylistInfo
import org.schabi.newpipe.extractor.search.SearchExtractor
import org.schabi.newpipe.extractor.services.soundcloud.linkHandler.SoundcloudSearchQueryHandlerFactory
import org.schabi.newpipe.extractor.services.youtube.YoutubeParsingHelper
import org.schabi.newpipe.extractor.services.youtube.linkHandler.YoutubeSearchQueryHandlerFactory
import org.schabi.newpipe.extractor.stream.AudioStream
import org.schabi.newpipe.extractor.stream.DeliveryMethod
import org.schabi.newpipe.extractor.stream.StreamInfo
import org.schabi.newpipe.extractor.stream.StreamInfoItem
import java.io.ByteArrayOutputStream
import java.io.File
import java.io.IOException
import java.io.InputStream
import java.net.HttpURLConnection
import java.net.URL
import java.net.URLEncoder
import java.util.concurrent.atomic.AtomicInteger
import java.util.concurrent.atomic.AtomicLong
import java.util.concurrent.CancellationException

const val MAX_PLAYLIST_IMPORT_TRACKS = 500

internal fun MutableMap<String, Track>.appendImported(page: List<Track>) {
    for (track in page) {
        if (size >= MAX_PLAYLIST_IMPORT_TRACKS) break
        putIfAbsent(track.id, track)
    }
}

data class PlaylistImportResult(val title: String, val tracks: List<Track>, val skippedCount: Int)

data class InnertubePlaylistPage(
    val title: String?,
    val tracks: List<Track>,
    val skippedCount: Int,
    val continuationToken: String?,
)

data class SoundCloudSetPage(
    val title: String,
    val tracks: List<Track>,
    val skippedCount: Int,
    val stubIds: List<String>,
)

/** The two streaming tabs, matching desktop SourceMode YouTube / SoundCloud. */
enum class OnlineSource(val label: String) {
    YouTube(Track.SOURCE_YOUTUBE),
    SoundCloud(Track.SOURCE_SOUNDCLOUD),
}

data class ResolvedStream(
    val url: String,
    val userAgent: String,
    val referer: String?,
    val fromInnertube: Boolean,
    val mimeType: String? = null,
    val durationSec: Int? = null,
    val clientIndex: Int? = null,
    val headers: Map<String, String> = emptyMap(),
)

data class InnertubeClient(
    val clientName: String,
    val clientVersion: String,
    val userAgent: String,
    val thirdPartyEmbedUrl: String? = null,
)

data class SoundCloudTranscoding(
    val url: String,
    val isHls: Boolean,
    val mimeType: String?,
    val durationSec: Int? = null,
)

/**
 * YouTube and SoundCloud through direct InnerTube fast-path + NewPipeExtractor fallback:
 * the Android stand-in for the desktop's yt-dlp calls. Every network call blocks; run off main thread.
 */
object Online {
    private fun visitPlaylistJson(node: Any?, depth: Int = 0, visit: (JSONObject) -> Boolean) {
        if (depth > 40) return
        when (node) {
            is JSONObject -> if (visit(node)) {
                node.keys().forEach { key -> visitPlaylistJson(node.opt(key), depth + 1, visit) }
            }
            is JSONArray -> for (index in 0 until node.length()) visitPlaylistJson(node.opt(index), depth + 1, visit)
        }
    }

    fun parseInnertubePlaylistPage(json: String, maxTracks: Int = MAX_PLAYLIST_IMPORT_TRACKS): InnertubePlaylistPage {
        val root = runCatching { JSONObject(json) }.getOrElse { throw IllegalArgumentException("Invalid YouTube playlist response", it) }
        require(!root.has("error")) { "YouTube playlist is private, invalid or unavailable" }
        var title: String? = null
        var token: String? = null
        var skipped = 0
        val tracks = mutableListOf<Track>()
        val limit = maxTracks.coerceIn(0, MAX_PLAYLIST_IMPORT_TRACKS)
        visitPlaylistJson(root) { node ->
            val alert = node.optJSONObject("alertRenderer")
            val error = node.optString("errorMessage").takeIf { it.isNotBlank() }
            require(error == null && alert?.optString("type") != "ERROR") {
                "YouTube playlist is private, invalid or unavailable"
            }
            for (key in listOf("playlistHeaderRenderer", "playlistMetadataRenderer", "microformatDataRenderer", "pageHeaderViewModel")) {
                node.optJSONObject(key)?.let { header ->
                    if (title == null) {
                        val value = header.opt("title")
                        title = (value as? String)?.takeIf { it.isNotBlank() }
                            ?: readInnertubeText(value as? JSONObject)
                        if (title == null && key == "pageHeaderViewModel") {
                            visitPlaylistJson(header) { nested ->
                                val heading = nested.optJSONObject("dynamicTextViewModel")?.optJSONObject("text")?.optString("content")
                                    ?: nested.optJSONObject("pageHeaderViewModel")?.optString("title")
                                if (title == null) title = heading?.takeIf { it.isNotBlank() }
                                true
                            }
                        }
                    }
                }
            }
            node.optJSONObject("continuationItemRenderer")?.optJSONObject("continuationEndpoint")
                ?.optJSONObject("continuationCommand")?.optString("token")?.takeIf { it.isNotBlank() }
                ?.let { if (token == null) token = it }
            val video = node.optJSONObject("playlistVideoRenderer")
            val music = node.optJSONObject("musicResponsiveListItemRenderer")
            if (video != null || music != null) {
                if (tracks.size < limit) {
                    val item = video ?: music!!
                    val normalized = if (video != null) video else {
                        val columns = item.optJSONArray("flexColumns")
                        val name = columns?.optJSONObject(0)?.optJSONObject("musicResponsiveListItemFlexColumnRenderer")?.optJSONObject("text")
                        val artist = columns?.optJSONObject(1)?.optJSONObject("musicResponsiveListItemFlexColumnRenderer")?.optJSONObject("text")
                        JSONObject().put("videoId", item.optJSONObject("playlistItemData")?.optString("videoId")
                            ?.takeIf { it.isNotBlank() } ?: item.optJSONObject("navigationEndpoint")?.optJSONObject("watchEndpoint")?.optString("videoId"))
                            .put("title", name).put("ownerText", artist)
                            .put("thumbnail", item.optJSONObject("thumbnail")?.optJSONObject("musicThumbnailRenderer")?.optJSONObject("thumbnail"))
                    }
                    val name = readInnertubeText(normalized.optJSONObject("title")).orEmpty()
                    val unavailable = name.lowercase().trim('[', ']', ' ') in setOf("private video", "deleted video", "unavailable video", "video unavailable")
                    val videoId = normalized.opt("videoId") as? String
                    val track = if (!item.optBoolean("isPlayable", true) || unavailable || videoId.isNullOrBlank()) null else parseVideoRenderer(normalized)
                    if (track == null) skipped++ else tracks += track
                }
                false
            } else true
        }
        return InnertubePlaylistPage(title, tracks, skipped, token)
    }

    fun collectInnertubePlaylist(
        playlistId: String,
        cancelled: () -> Boolean = { false },
        onProgress: (Int) -> Unit = {},
        fetchPage: (String?) -> String,
    ): PlaylistImportResult {
        require(playlistId.matches(Regex("[A-Za-z0-9_-]+"))) { "Invalid YouTube playlist ID" }
        var title = "YouTube Playlist"
        var token: String? = null
        var skipped = 0
        val seenTokens = mutableSetOf<String>()
        val tracks = linkedMapOf<String, Track>()
        repeat(10) {
            if (cancelled()) throw CancellationException("Playlist import cancelled")
            val page = parseInnertubePlaylistPage(fetchPage(token))
            if (cancelled()) throw CancellationException("Playlist import cancelled")
            page.title?.let { title = it }
            tracks.appendImported(page.tracks)
            skipped += page.skippedCount
            onProgress(tracks.size)
            val next = page.continuationToken
            if (tracks.size >= MAX_PLAYLIST_IMPORT_TRACKS || next == null || !seenTokens.add(next)) {
                require(tracks.isNotEmpty()) { "YouTube playlist is empty, private or unavailable" }
                return PlaylistImportResult(title, tracks.values.toList(), skipped)
            }
            token = next
        }
        require(tracks.isNotEmpty()) { "YouTube playlist is empty, private or unavailable" }
        return PlaylistImportResult(title, tracks.values.toList(), skipped)
    }

    fun importYouTubePlaylist(
        playlistId: String,
        cancelled: () -> Boolean = { false },
        onProgress: (Int) -> Unit = {},
    ): PlaylistImportResult = collectInnertubePlaylist(playlistId, cancelled, onProgress) { continuation ->
        val body = JSONObject().put("context", JSONObject().put("client", JSONObject()
            .put("clientName", "WEB").put("clientVersion", INNERTUBE_WEB_CLIENT_VERSION)))
        if (continuation == null) body.put("browseId", if (playlistId.startsWith("VL")) playlistId else "VL$playlistId")
        else body.put("continuation", continuation)
        postInnertube(INNERTUBE_BROWSE_URL, body.toString(), WEB_USER_AGENT)
            ?: throw IOException("Could not fetch YouTube playlist; it may be private or unavailable")
    }

    fun parseSoundCloudSetJson(json: String, hydrated: Map<String, JSONObject> = emptyMap()): SoundCloudSetPage {
        val root = runCatching { JSONObject(json) }.getOrElse { throw IllegalArgumentException("Invalid SoundCloud set response", it) }
        require(root.optString("kind") == "playlist" && root.optJSONArray("tracks") != null && root.optString("sharing") != "private") {
            "SoundCloud set is private, invalid or unavailable"
        }
        val title = root.optString("title").takeIf { it.isNotBlank() && it != "null" }
            ?: throw IllegalArgumentException("Invalid SoundCloud set: missing title")
        val items = root.getJSONArray("tracks")
        val tracks = mutableListOf<Track>()
        val stubs = mutableListOf<String>()
        var skipped = 0
        for (index in 0 until minOf(items.length(), MAX_PLAYLIST_IMPORT_TRACKS)) {
            val original = items.optJSONObject(index)
            val id = original?.optString("id")?.takeIf { it.matches(Regex("[0-9]+")) }
            if (original != null && (!original.optBoolean("streamable", true) || original.optString("policy").equals("BLOCK", true))) {
                skipped++
                continue
            }
            val stub = original != null && (original.isNull("title") || original.optString("title").isBlank() ||
                original.isNull("permalink_url") || original.optString("permalink_url").isBlank())
            val item = if (stub && id != null) hydrated[id] else original
            if (stub && id != null && !hydrated.containsKey(id)) stubs += id
            val blocked = item == null || item.isNull("title") || item.isNull("permalink_url") ||
                item.optString("policy").equals("BLOCK", true) || original?.optString("policy").equals("BLOCK", true) ||
                !item.optBoolean("streamable", true) ||
                (item.optString("sharing") == "private" && item.optJSONObject("media")?.optJSONArray("transcodings")?.length().let { it == null || it == 0 })
            val track = if (blocked) null else parseSoundCloudTrackObject(item!!)
            if (track == null) skipped++ else tracks += track
        }
        return SoundCloudSetPage(title, tracks, skipped, stubs)
    }

    private fun canonicalSoundCloudUrl(input: String, cancelled: () -> Boolean): String {
        var url = URL(input)
        repeat(6) {
            if (cancelled()) throw CancellationException("Playlist import cancelled")
            val host = url.host.lowercase()
            require(url.protocol in setOf("http", "https") && url.userInfo == null && url.port in setOf(-1, 80, 443)) { "Invalid SoundCloud link" }
            if (host in setOf("soundcloud.com", "www.soundcloud.com", "m.soundcloud.com")) return url.toString()
            require(host == "on.soundcloud.com") { "SoundCloud short link points to an unsupported host" }
            val connection = url.openConnection() as HttpURLConnection
            try {
                ResolutionJob.attach(connection)
                connection.instanceFollowRedirects = false
                connection.connectTimeout = SOUNDCLOUD_CONNECT_TIMEOUT_MS
                connection.readTimeout = SOUNDCLOUD_READ_TIMEOUT_MS
                connection.setRequestProperty("User-Agent", WEB_USER_AGENT)
                require(connection.responseCode in setOf(301, 302, 303, 307, 308)) { "SoundCloud short link is invalid or unavailable" }
                url = URL(url, connection.getHeaderField("Location") ?: throw IOException("Invalid SoundCloud redirect"))
            } finally {
                ResolutionJob.detach(connection)
            }
        }
        throw IOException("Too many SoundCloud redirects")
    }

    fun importSoundCloudSet(
        input: String,
        cancelled: () -> Boolean = { false },
        onProgress: (Int) -> Unit = {},
    ): PlaylistImportResult {
        val canonical = canonicalSoundCloudUrl(input, cancelled)
        fun request(url: (String) -> String): String {
            if (cancelled()) throw CancellationException("Playlist import cancelled")
            val response = getSoundCloudJsonWithRefresh(PLAYLIST_MAX_BYTES, url)
                ?: throw IOException("Could not fetch SoundCloud set; it may be private or unavailable")
            if (cancelled()) throw CancellationException("Playlist import cancelled")
            when (response.first) {
                401, 403 -> throw IOException("SoundCloud set is private or access is denied")
                404 -> throw IOException("SoundCloud set was not found")
            }
            require(response.first in 200..299) { "SoundCloud set is invalid or unavailable (HTTP ${response.first})" }
            return response.second
        }
        val json = request { id -> "$SOUNDCLOUD_RESOLVE_URL?url=${URLEncoder.encode(canonical, "UTF-8")}&client_id=$id" }
        val root = JSONObject(json)
        if (root.optString("kind") == "track") {
            val wrapped = JSONObject().put("kind", "playlist").put("title", root.optString("title"))
                .put("tracks", JSONArray().put(root))
            val page = parseSoundCloudSetJson(wrapped.toString())
            require(page.tracks.isNotEmpty()) { "SoundCloud track is private or unavailable" }
            return PlaylistImportResult(page.title, page.tracks, page.skippedCount)
        }
        val initial = parseSoundCloudSetJson(json)
        val hydrated = mutableMapOf<String, JSONObject>()
        onProgress(initial.tracks.size)
        for (batch in initial.stubIds.distinct().chunked(50)) {
            val response = JSONArray(request { id -> "https://api-v2.soundcloud.com/tracks?ids=${batch.joinToString(",")}&client_id=$id" })
            for (index in 0 until response.length()) {
                response.optJSONObject(index)?.let { hydrated[it.optString("id")] = it }
            }
            onProgress(parseSoundCloudSetJson(json, hydrated).tracks.size)
        }
        val page = parseSoundCloudSetJson(json, hydrated)
        require(page.tracks.isNotEmpty()) { "SoundCloud set is empty, private or unavailable" }
        return PlaylistImportResult(page.title, page.tracks, page.skippedCount)
    }

    const val WEB_USER_AGENT = "Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:128.0) Gecko/20100101 Firefox/128.0"
    private const val INNERTUBE_WEB_CLIENT_VERSION = "2.20250101.00.00"
    private const val ANDROID_VR_CLIENT_VERSION = "1.60.19"
    private const val ANDROID_VR_USER_AGENT =
        "com.google.android.apps.youtube.vr.oculus/1.60.19 (Linux; U; Android 12L; eureka-user Build/SQ3A.220605.009.A1) gzip"
    private const val IOS_CLIENT_VERSION = "20.10.4"
    private const val IOS_USER_AGENT =
        "com.google.ios.youtube/20.10.4 (iPhone16,2; U; CPU iOS 18_3_2 like Mac OS X;)"
    private const val VISION_USER_AGENT =
        "Mozilla/5.0 (Macintosh; Intel Mac OS X 15_7_3) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/26.0 Safari/605.1.15"
    private const val EMBED_URL = "https://www.youtube.com/"

    private const val INNERTUBE_SEARCH_URL = "https://www.youtube.com/youtubei/v1/search?prettyPrint=false"
    private const val INNERTUBE_BROWSE_URL = "https://www.youtube.com/youtubei/v1/browse?prettyPrint=false"
    private const val INNERTUBE_PLAYER_URL = "https://www.youtube.com/youtubei/v1/player?prettyPrint=false"
    private const val INNERTUBE_NEXT_URL = "https://www.youtube.com/youtubei/v1/next?prettyPrint=false"
    private const val INNERTUBE_VIDEOS_TAB_PARAMS = "EgZ2aWRlb3PyBgQKAjoA"
    private const val INNERTUBE_CONNECT_TIMEOUT_MS = 4_000
    private const val INNERTUBE_READ_TIMEOUT_MS = 5_000
    private const val INNERTUBE_MAX_BYTES = 2 * 1024 * 1024
    private const val SOUNDCLOUD_HOME_URL = "https://soundcloud.com/"
    private const val SOUNDCLOUD_RESOLVE_URL = "https://api-v2.soundcloud.com/resolve"
    private const val SOUNDCLOUD_SEARCH_URL = "https://api-v2.soundcloud.com/search/tracks"
    private const val SOUNDCLOUD_USERS_URL = "https://api-v2.soundcloud.com/users"
    private const val SOUNDCLOUD_PAGE_SIZE = 20
    private const val ARTIST_MAX_TRACKS = 25
    private const val SUGGEST_URL = "https://suggestqueries.google.com/complete/search"
    private const val SUGGEST_CONNECT_TIMEOUT_MS = 3_000
    private const val SUGGEST_READ_TIMEOUT_MS = 3_000
    private const val SUGGEST_MAX_BYTES = 64 * 1024
    private const val SOUNDCLOUD_CONNECT_TIMEOUT_MS = 4_000
    private const val SOUNDCLOUD_READ_TIMEOUT_MS = 5_000
    private const val SOUNDCLOUD_MAX_BYTES = 512 * 1024
    private const val SOUNDCLOUD_MAX_SCRIPTS = 4
    private const val HTTP_DOWNLOADER_MAX_BYTES = 8 * 1024 * 1024

    private val SOUNDCLOUD_SCRIPT_REGEX = Regex(
        """<script\b[^>]*\bsrc\s*=\s*["'](https://[a-z0-9.-]*sndcdn\.com/[^"']+\.js(?:\?[^"']*)?)["']""",
        RegexOption.IGNORE_CASE,
    )
    private val SOUNDCLOUD_CLIENT_ID_REGEX = Regex("""client_id\s*[:=]\s*["']?([A-Za-z0-9]{20,40})["']?""")
    private val SOUNDCLOUD_RESERVED_FIRST = setOf(
        "search", "discover", "stream", "upload", "you", "feed", "settings", "notifications",
        "messages", "pages", "terms-of-use", "people", "tags", "charts", "tracks", "playlists",
        "stations", "pro", "go", "signin", "logout", "api", "oembed", "resolve", "sets",
        "likes", "reposts",
    )
    private val SOUNDCLOUD_RESERVED_SECOND = setOf(
        "sets", "likes", "reposts", "tracks", "albums", "playlists", "followers", "following",
        "comments", "popular-tracks", "spotlight", "recommended", "search",
    )

    private const val CACHE_TTL_MS = 2L * 60 * 60 * 1000
    private const val CACHE_MAX_ENTRIES = 64
    private const val PLAYLIST_MAX_BYTES = 16 * 1024 * 1024

    init {
        NewPipe.init(HttpDownloader)
    }

    class Results(
        val tracks: List<Track>,
        val next: Page? = null,
        val extractor: SearchExtractor? = null,
        val continuationToken: String? = null,
        val soundCloudQuery: String? = null,
        val soundCloudOffset: Int = 0,
        val soundCloudHasMore: Boolean = false,
        val soundCloudNextHref: String? = null,
    ) {
        val hasMore: Boolean get() = next != null || !continuationToken.isNullOrBlank() || soundCloudHasMore
    }

    data class SoundCloudPage(
        val tracks: List<Track>,
        val hasMore: Boolean,
        val nextHref: String?,
    )

    fun appendUniqueTracks(existing: List<Track>, incoming: List<Track>): Pair<List<Track>, Int> {
        if (incoming.isEmpty()) return existing to 0
        val seen = HashSet<String>(existing.size + incoming.size)
        existing.forEach { seen.add(it.id) }
        val added = ArrayList<Track>(incoming.size)
        for (track in incoming) {
            if (seen.add(track.id)) {
                added.add(track)
            }
        }
        if (added.isEmpty()) return existing to 0
        val merged = ArrayList<Track>(existing.size + added.size)
        merged.addAll(existing)
        merged.addAll(added)
        return merged to added.size
    }

    private data class CacheEntry(val stream: ResolvedStream, val expiresAtMs: Long)

    private val cacheLock = Any()
    private val pageCache = object : LinkedHashMap<String, CacheEntry>(CACHE_MAX_ENTRIES, 0.75f, true) {
        override fun removeEldestEntry(eldest: MutableMap.MutableEntry<String, CacheEntry>?): Boolean =
            size > CACHE_MAX_ENTRIES
    }
    private val lastWorkingYtClient = AtomicInteger(2)
    private val soundCloudClientIdLock = Any()
    @Volatile
    private var cachedSoundCloudClientId: String? = null
    @Volatile
    private var soundCloudCacheFile: File? = null

    fun initCacheDir(dir: File) {
        soundCloudCacheFile = File(dir, "sc_client_id")
    }

    internal fun lastWorkingYtClientIndex(): Int = lastWorkingYtClient.get()

    internal fun setLastWorkingYtClientIndex(idx: Int) {
        lastWorkingYtClient.set(if (idx in 0..3) idx else 0)
    }

    fun ytPlayerClientOrder(preferred: Int): List<Int> {
        val start = if (preferred in 0..3) preferred else 0
        return List(4) { (start + it) % 4 }
    }

    fun innertubePlayerClientsOrdered(): List<InnertubeClient> {
        val clients = innertubePlayerClients()
        return ytPlayerClientOrder(lastWorkingYtClient.get()).map { clients[it] }
    }

    fun saveSoundCloudClientIdToDisk(file: File, clientId: String): Boolean {
        val trimmed = clientId.trim()
        if (trimmed.length !in 20..40 || !trimmed.all { it in '0'..'9' || it in 'a'..'z' || it in 'A'..'Z' }) {
            return false
        }
        return runCatching {
            file.parentFile?.mkdirs()
            val tmp = File(file.parentFile, "${file.name}.tmp")
            tmp.writeText(trimmed, Charsets.UTF_8)
            if (!tmp.renameTo(file)) {
                file.writeText(trimmed, Charsets.UTF_8)
                tmp.delete()
            }
            true
        }.getOrDefault(false)
    }

    fun loadSoundCloudClientIdFromDisk(file: File): String? = runCatching {
        if (!file.exists()) return@runCatching null
        val trimmed = file.readText(Charsets.UTF_8).trim()
        if (trimmed.length in 20..40 && trimmed.all { it in '0'..'9' || it in 'a'..'z' || it in 'A'..'Z' }) {
            trimmed
        } else {
            null
        }
    }.getOrNull()

    private fun service(source: OnlineSource): StreamingService = when (source) {
        OnlineSource.YouTube -> ServiceList.YouTube
        OnlineSource.SoundCloud -> ServiceList.SoundCloud
    }

    private fun sourceOf(service: StreamingService) =
        if (service.serviceId == ServiceList.SoundCloud.serviceId) OnlineSource.SoundCloud else OnlineSource.YouTube

    /** Page links ExoPlayer can't play directly; the service swaps them for a stream at play time. */
    fun needsResolving(uri: Uri?): Boolean {
        val host = uri?.host?.lowercase() ?: return false
        return host == "youtu.be" || host == "youtube.com" || host.endsWith(".youtube.com") ||
            host == "soundcloud.com" || host.endsWith(".soundcloud.com")
    }

    fun search(source: OnlineSource, query: String): Results {
        if (source == OnlineSource.YouTube) {
            val fast = runCatching { searchInnertube(query) }.getOrNull()
            if (fast != null && fast.tracks.isNotEmpty()) {
                return fast
            }
        } else if (source == OnlineSource.SoundCloud) {
            val fast = runCatching { searchSoundCloudDirect(query, offset = 0) }.getOrNull()
            if (fast != null && fast.tracks.isNotEmpty()) {
                return fast
            }
        }
        val filter = when (source) {
            OnlineSource.YouTube -> YoutubeSearchQueryHandlerFactory.VIDEOS
            OnlineSource.SoundCloud -> SoundcloudSearchQueryHandlerFactory.TRACKS
        }
        val extractor = service(source).getSearchExtractor(query, listOf(filter), "")
        extractor.fetchPage()
        val page = extractor.initialPage
        return Results(page.items.toTracks(source), page.nextPage, extractor)
    }

    /** Desktop "Load more": the next page of the same search. */
    fun loadMore(source: OnlineSource, previous: Results): Results {
        if (source == OnlineSource.YouTube && !previous.continuationToken.isNullOrBlank()) {
            return searchInnertubeContinuation(previous.continuationToken)
        }
        if (source == OnlineSource.SoundCloud && previous.soundCloudQuery != null) {
            if (!previous.soundCloudHasMore) return Results(emptyList())
            return searchSoundCloudDirect(
                query = previous.soundCloudQuery,
                offset = previous.soundCloudOffset,
                nextHref = previous.soundCloudNextHref,
            ) ?: Results(emptyList())
        }
        val extractor = previous.extractor ?: return Results(emptyList())
        val next = previous.next ?: return Results(emptyList())
        val page = extractor.getPage(next)
        return Results(page.items.toTracks(source), page.nextPage, extractor)
    }

    fun artistBrowserUrl(
        artistName: String,
        channelId: String?,
        channelUrl: String?,
        source: String,
    ): String? {
        if (source.equals(Track.SOURCE_LOCAL, ignoreCase = true)) return null
        val url = channelUrl?.trim().orEmpty()
        if (isHttpUrl(url)) return url
        val name = artistName.trim()
        val cid = channelId?.trim().orEmpty()
        return when {
            source.equals(Track.SOURCE_YOUTUBE, ignoreCase = true) -> when {
                cid.isNotEmpty() -> "https://www.youtube.com/channel/$cid"
                name.isNotEmpty() -> "https://www.youtube.com/results?search_query=${urlEncode(name)}"
                else -> null
            }
            source.equals(Track.SOURCE_SOUNDCLOUD, ignoreCase = true) -> {
                if (name.isNotEmpty()) "https://soundcloud.com/search/sounds?q=${urlEncode(name)}" else null
            }
            else -> null
        }
    }

    fun fetchArtistTracks(
        artistName: String,
        channelId: String?,
        channelUrl: String?,
        source: String,
    ): List<Track> {
        if (source.equals(Track.SOURCE_LOCAL, ignoreCase = true)) return emptyList()
        val name = artistName.trim()
        val cid = channelId?.trim().takeIf { !it.isNullOrEmpty() }
        val curl = channelUrl?.trim().takeIf { !it.isNullOrEmpty() }
        return when {
            source.equals(Track.SOURCE_YOUTUBE, ignoreCase = true) -> {
                if (cid != null) {
                    val browseVideos = fetchInnertubeBrowse(cid, INNERTUBE_VIDEOS_TAB_PARAMS, name, cid, curl)
                    if (browseVideos.isNotEmpty()) return browseVideos
                    val browseDefault = fetchInnertubeBrowse(cid, null, name, cid, curl)
                    if (browseDefault.isNotEmpty()) return browseDefault
                }
                if (name.isNotEmpty()) {
                    runCatching { searchInnertube(name)?.tracks.orEmpty() }.getOrDefault(emptyList())
                        .take(ARTIST_MAX_TRACKS)
                } else {
                    emptyList()
                }
            }
            source.equals(Track.SOURCE_SOUNDCLOUD, ignoreCase = true) -> {
                val userId = when {
                    cid != null && cid.all { it.isDigit() } -> cid
                    curl != null && isHttpUrl(curl) && curl.contains("soundcloud.com", ignoreCase = true) -> {
                        resolveSoundCloudUserId(curl)
                    }
                    else -> null
                }
                if (userId != null) {
                    val resp = getSoundCloudJsonWithRefresh { id ->
                        "$SOUNDCLOUD_USERS_URL/$userId/tracks?client_id=$id&limit=$ARTIST_MAX_TRACKS"
                    }
                    val tracks = if (resp != null && resp.first in 200..299) {
                        parseSoundCloudTracksJson(resp.second, maxTracks = ARTIST_MAX_TRACKS).first
                    } else {
                        emptyList()
                    }
                    if (tracks.isNotEmpty()) return tracks
                }
                if (name.isNotEmpty()) {
                    val direct = runCatching { searchSoundCloudDirect(name, offset = 0)?.tracks.orEmpty() }
                        .getOrDefault(emptyList())
                    if (direct.isNotEmpty()) return direct.take(ARTIST_MAX_TRACKS)
                    runCatching { search(OnlineSource.SoundCloud, name).tracks }.getOrDefault(emptyList())
                        .take(ARTIST_MAX_TRACKS)
                } else {
                    emptyList()
                }
            }
            else -> emptyList()
        }
    }

    fun fetchSearchSuggestions(query: String, max: Int = 6): List<String> {
        val trimmed = query.trim()
        if (trimmed.isEmpty() || isHttpUrl(trimmed) || max <= 0) return emptyList()
        val url = "$SUGGEST_URL?client=firefox&ds=yt&q=${urlEncode(trimmed)}"
        val resp = getHttp(
            url = url,
            userAgent = WEB_USER_AGENT,
            maxBytes = SUGGEST_MAX_BYTES,
            connectTimeoutMs = SUGGEST_CONNECT_TIMEOUT_MS,
            readTimeoutMs = SUGGEST_READ_TIMEOUT_MS,
        ) ?: return emptyList()
        if (resp.first !in 200..299) return emptyList()
        return parseSearchSuggestionsJson(resp.second, max)
    }

    fun parseSearchSuggestionsJson(json: String, max: Int = 6): List<String> {
        if (max <= 0 || json.isBlank()) return emptyList()
        val root = runCatching { JSONArray(json) }.getOrNull() ?: return emptyList()
        val items = root.optJSONArray(1) ?: return emptyList()
        val seen = LinkedHashSet<String>()
        val out = mutableListOf<String>()
        for (i in 0 until items.length()) {
            val suggestion = (items.opt(i) as? String)?.trim().orEmpty()
            if (suggestion.isEmpty()) continue
            val key = suggestion.lowercase()
            if (seen.add(key)) {
                out.add(suggestion)
                if (out.size >= max) break
            }
        }
        return out
    }

    /** A pasted song link, played directly like the desktop's URL paste. */
    fun trackFromUrl(url: String): Track {
        val service = NewPipe.getServiceByUrl(url)
        val info = StreamInfo.getInfo(service, url)
        val source = sourceOf(service)
        return Track(
            id = idFor(source, info.url),
            title = info.name,
            artist = info.uploaderName.orEmpty(),
            url = info.url,
            artUrl = pickArt(info.thumbnails),
            durationSec = info.duration.toInt(),
            source = source.label,
        )
    }

    /**
     * Desktop `resolve_playlist_url`: a YouTube / SoundCloud playlist (or single song) link
     * becomes a list of tracks. Returns the playlist title and its songs.
     */
    fun playlistFromUrl(url: String): Pair<String, List<Track>> {
        val service = NewPipe.getServiceByUrl(url)
        val source = sourceOf(service)
        if (service.getLinkTypeByUrl(url) == StreamingService.LinkType.STREAM) {
            val track = trackFromUrl(url)
            return track.title to listOf(track)
        }
        val info = PlaylistInfo.getInfo(service, url)
        val tracks = linkedMapOf<String, Track>().apply { appendImported(info.relatedItems.toTracks(source)) }
        var next = info.nextPage
        val seenPages = mutableSetOf<Page>()
        while (next != null && tracks.size < MAX_PLAYLIST_IMPORT_TRACKS && seenPages.add(next)) {
            val page = PlaylistInfo.getMoreItems(service, url, next)
            tracks.appendImported(page.items.toTracks(source))
            next = page.nextPage
        }
        if (tracks.isEmpty()) {
            throw IOException("Playlist is empty or private")
        }
        return info.name.ifBlank { "Imported Playlist" } to tracks.values.toList()
    }

    // Only the owning generation may publish the result to the playback cache.
    internal fun resolveStream(pageUrl: String, rejected: Set<Int> = emptySet(), fallbackOnly: Boolean = false): ResolvedStream {
        if (!fallbackOnly) {
            if (rejected.isEmpty()) getCachedPage(pageUrl)?.let { return it }
            resolveFastOnly(pageUrl, rejected)?.let { return it }
        }
        return resolveViaNewPipe(pageUrl)
    }

    internal fun alternateUpload(pageUrl: String, title: String, artist: String, durationMs: Long): String? {
        val failed = extractYoutubeVideoId(pageUrl) ?: return null
        if (title.isBlank()) return null
        val target = SpotifyPort.SpotifyTrack(title, artist, durationMs)
        return searchInnertube("$title $artist".trim())?.tracks
            ?.filter { extractYoutubeVideoId(it.url)?.let { id -> id != failed } == true }
            ?.mapNotNull { track -> alternateScore(target, track)?.let { track.url to it } }
            ?.maxByOrNull { it.second }?.first
    }

    internal fun alternateScore(target: SpotifyPort.SpotifyTrack, track: Track): Int? {
        if (!track.title.contains(target.title, ignoreCase = true)) return null
        if (target.durationMs > 0) {
            if (track.durationSec <= 0 || kotlin.math.abs(target.durationMs - track.durationSec * 1000L) > 15_000L) return null
        }
        val artist = SpotifyPort.normalize(target.artist).removeSuffix(" topic")
        if (artist.isNotBlank() && artist !in setOf("unknown", "unknown artist")) {
            val uploader = SpotifyPort.normalize(track.artist)
            val title = SpotifyPort.normalize(track.title.replace(target.title, " ", ignoreCase = true))
            if (" $artist " !in " $uploader " && " $artist " !in " $title ") return null
        }
        return SpotifyPort.score(target, track).takeIf { it >= 35 }
    }

    fun invalidateStream(pageUrl: String) {
        synchronized(cacheLock) { pageCache.remove(pageUrl) }
    }

    fun prewarm(pageUrl: String, active: () -> Boolean) {
        if (getCachedPage(pageUrl) != null) return
        val stream = runCatching { resolveStream(pageUrl) }.getOrNull() ?: return
        if (active()) cacheStream(pageUrl, stream)
    }

    fun prewarmFastOnly(pageUrl: String, active: () -> Boolean = { true }): Boolean {
        if (getCachedPage(pageUrl) != null) return true
        val resolved = runCatching { resolveFastOnly(pageUrl) }.getOrNull() ?: return false
        if (!active()) return false
        cacheStream(pageUrl, resolved)
        return true
    }

    fun innertubePlayerClients(): List<InnertubeClient> = listOf(
        InnertubeClient("ANDROID_VR", ANDROID_VR_CLIENT_VERSION, ANDROID_VR_USER_AGENT),
        InnertubeClient("IOS", IOS_CLIENT_VERSION, IOS_USER_AGENT),
        InnertubeClient("VISIONOS", "1.02", VISION_USER_AGENT),
        InnertubeClient("WEB_EMBEDDED_PLAYER", "1.20240723.01.00", WEB_USER_AGENT, EMBED_URL),
    )

    fun buildInnertubePlayerBody(client: InnertubeClient, videoId: String): String {
        val context = JSONObject().put(
            "client",
            JSONObject()
                .put("clientName", client.clientName)
                .put("clientVersion", client.clientVersion)
        )
        if (client.clientName == "VISIONOS") {
            context.getJSONObject("client")
                .put("deviceMake", "Apple").put("deviceModel", "RealityDevice17,1")
                .put("osName", "visionOS").put("osVersion", "26.5.23O471")
                .put("userAgent", client.userAgent).put("hl", "en").put("gl", "US")
        }
        if (client.clientName == "WEB_EMBEDDED_PLAYER") {
            context.getJSONObject("client").put("clientScreen", "EMBED").put("hl", "en").put("gl", "US")
        }
        client.thirdPartyEmbedUrl?.let { embedUrl ->
            context.put("thirdParty", JSONObject().put("embedUrl", embedUrl))
        }
        return JSONObject()
            .put("context", context)
            .put("videoId", videoId)
            .put("contentCheckOk", true).put("racyCheckOk", true)
            .toString()
    }

    fun isSoundCloudTrackUrl(url: String): Boolean {
        val trimmed = url.trim()
        if (trimmed.isEmpty()) return false
        val uri = runCatching { Uri.parse(trimmed) }.getOrNull() ?: return false
        val scheme = uri.scheme?.lowercase() ?: return false
        if (scheme != "http" && scheme != "https") return false
        val host = uri.host?.lowercase() ?: return false
        if (host != "soundcloud.com" && host != "www.soundcloud.com" && host != "m.soundcloud.com") {
            return false
        }
        val segments = uri.pathSegments.filter { it.isNotBlank() }
        if (segments.size != 2) return false
        if (segments[0].lowercase() in SOUNDCLOUD_RESERVED_FIRST) return false
        if (segments[1].lowercase() in SOUNDCLOUD_RESERVED_SECOND) return false
        return true
    }

    fun extractSoundCloudScriptUrls(html: String, maxUrls: Int = SOUNDCLOUD_MAX_SCRIPTS): List<String> {
        if (maxUrls <= 0 || html.isEmpty()) return emptyList()
        return SOUNDCLOUD_SCRIPT_REGEX.findAll(html)
            .map { it.groupValues[1] }
            .distinct()
            .toList()
            .takeLast(maxUrls)
    }

    fun extractSoundCloudClientId(js: String): String? {
        if (js.isEmpty()) return null
        return SOUNDCLOUD_CLIENT_ID_REGEX.find(js)?.groupValues?.getOrNull(1)
    }

    fun selectSoundCloudTranscoding(resolveJson: String): SoundCloudTranscoding? {
        val root = runCatching { JSONObject(resolveJson) }.getOrNull() ?: return null
        val durationMs = root.optLong("duration", 0L).takeIf { it > 0L }
            ?: root.optLong("full_duration", 0L).takeIf { it > 0L }
        val durationSec = durationMs?.div(1000L)?.toInt()?.takeIf { it > 0 }
        val transcodings = root.optJSONObject("media")?.optJSONArray("transcodings") ?: return null

        var best: SoundCloudTranscoding? = null
        var bestScore = Int.MIN_VALUE
        for (i in 0 until transcodings.length()) {
            val obj = transcodings.optJSONObject(i) ?: continue
            val url = obj.optString("url").trim()
            if (url.isBlank() || (!url.startsWith("https://") && !url.startsWith("http://"))) continue
            val format = obj.optJSONObject("format")
            val protocol = format?.optString("protocol")?.lowercase().orEmpty()
            val mime = format?.optString("mime_type")?.lowercase().orEmpty()
            val isProgressive = protocol == "progressive"
            val isHls = protocol == "hls"
            if (!isProgressive && !isHls) continue

            val isMpeg = mime.contains("audio/mpeg") || mime.contains("mp3")
            val isPreview = url.contains("/preview/") || obj.optBoolean("snipped", false)
            val score = (if (isProgressive) 100 else 0) +
                (if (isMpeg) 20 else 0) +
                (if (!isPreview) 200 else 0)
            if (score > bestScore) {
                bestScore = score
                best = SoundCloudTranscoding(
                    url = url,
                    isHls = isHls,
                    mimeType = if (isHls) MimeTypes.APPLICATION_M3U8 else "audio/mpeg",
                    durationSec = durationSec,
                )
            }
        }
        return best
    }

    fun parseSoundCloudStreamUrlJson(json: String): String? {
        val root = runCatching { JSONObject(json) }.getOrNull() ?: return null
        return root.optString("url").trim().takeIf { it.startsWith("https://") || it.startsWith("http://") }
    }

    fun parseSoundCloudTracksJson(json: String, maxTracks: Int = SOUNDCLOUD_PAGE_SIZE): Pair<List<Track>, Boolean> {
        val page = parseSoundCloudTracksPage(json, maxTracks)
        return page.tracks to page.hasMore
    }

    fun parseSoundCloudTracksPage(json: String, maxTracks: Int = SOUNDCLOUD_PAGE_SIZE): SoundCloudPage {
        if (maxTracks <= 0 || json.isBlank()) return SoundCloudPage(emptyList(), false, null)
        val trimmed = json.trim()
        val collection: JSONArray?
        val nextHref: String?
        if (trimmed.startsWith('[')) {
            collection = runCatching { JSONArray(trimmed) }.getOrNull()
            nextHref = null
        } else {
            val root = runCatching { JSONObject(trimmed) }.getOrNull() ?: return SoundCloudPage(emptyList(), false, null)
            collection = root.optJSONArray("collection")
            nextHref = root.optString("next_href").trim().takeIf { it.isNotEmpty() && it != "null" && isHttpUrl(it) }
        }
        if (collection == null) return SoundCloudPage(emptyList(), false, null)
        val tracks = mutableListOf<Track>()
        val seenIds = HashSet<String>()
        for (i in 0 until collection.length()) {
            val item = collection.optJSONObject(i) ?: continue
            val track = parseSoundCloudTrackObject(item) ?: continue
            if (seenIds.add(track.id)) {
                tracks.add(track)
                if (tracks.size >= maxTracks) break
            }
        }
        val hasMore = nextHref != null || collection.length() >= maxTracks
        return SoundCloudPage(tracks, hasMore, nextHref)
    }

    fun searchSoundCloudUrl(query: String, clientId: String, offset: Int, nextHref: String? = null): String {
        val candidate = nextHref?.trim().orEmpty()
        if (candidate.startsWith("https://api-v2.soundcloud.com/", ignoreCase = true) ||
            candidate.startsWith("http://api-v2.soundcloud.com/", ignoreCase = true)
        ) {
            val withoutClientId = candidate
                .replace(Regex("""([?&])client_id=[^&]*&?""")) { match ->
                    if (match.groupValues[1] == "?") "?" else "&"
                }
                .trimEnd('&', '?')
            val sep = if ('?' in withoutClientId) '&' else '?'
            return "$withoutClientId${sep}client_id=$clientId"
        }
        val encodedQuery = urlEncode(query.trim())
        return "$SOUNDCLOUD_SEARCH_URL?q=$encodedQuery&client_id=$clientId&linked_partitioning=1&limit=$SOUNDCLOUD_PAGE_SIZE&offset=${offset.coerceAtLeast(0)}"
    }

    private fun parseSoundCloudTrackObject(item: JSONObject): Track? {
        val kind = item.optString("kind")
        if (kind.isNotEmpty() && !kind.equals("track", ignoreCase = true)) return null
        val permalinkUrl = item.optString("permalink_url").trim()
        if (!isHttpUrl(permalinkUrl)) return null
        val title = item.optString("title").trim()
        if (title.isEmpty()) return null
        val user = item.optJSONObject("user")
        val artist = user?.optString("username")?.trim().orEmpty()
        val artUrl = item.optString("artwork_url").trim().takeIf { it.isNotEmpty() && it != "null" }
            ?: user?.optString("avatar_url")?.trim().takeIf { !it.isNullOrEmpty() && it != "null" }
            ?: ""
        val durationMs = item.optLong("duration", 0L).takeIf { it > 0L }
            ?: item.optLong("full_duration", 0L).coerceAtLeast(0L)
        val durationSec = (durationMs / 1000L).toInt().coerceAtLeast(0)
        val channelId = user?.let { u ->
            val numeric = u.optLong("id", 0L)
            if (numeric > 0L) numeric.toString() else u.optString("id").trim().takeIf { it.isNotEmpty() && it != "null" }
        }
        val channelUrl = user?.optString("permalink_url")?.trim()?.takeIf { isHttpUrl(it) }
        return Track(
            id = permalinkUrl,
            title = title,
            artist = artist,
            url = permalinkUrl,
            artUrl = artUrl,
            durationSec = durationSec,
            source = Track.SOURCE_SOUNDCLOUD,
            channelId = channelId,
            channelUrl = channelUrl,
        )
    }

    fun parseInnertubeBrowseJson(
        json: String,
        fallbackArtist: String = "",
        fallbackChannelId: String? = null,
        fallbackChannelUrl: String? = null,
        maxTracks: Int = ARTIST_MAX_TRACKS,
    ): List<Track> {
        if (maxTracks <= 0 || json.isBlank()) return emptyList()
        val root = runCatching { JSONObject(json) }.getOrNull() ?: return emptyList()
        val tracks = mutableListOf<Track>()
        val seenIds = HashSet<String>()
        collectBrowseVideos(root, tracks, seenIds, maxTracks, fallbackArtist, fallbackChannelId, fallbackChannelUrl, depth = 0)
        return tracks
    }

    private fun collectBrowseVideos(
        node: Any?,
        out: MutableList<Track>,
        seenIds: MutableSet<String>,
        maxTracks: Int,
        fallbackArtist: String,
        fallbackChannelId: String?,
        fallbackChannelUrl: String?,
        depth: Int,
    ) {
        if (node == null || depth > 24 || out.size >= maxTracks) return
        when (node) {
            is JSONObject -> {
                val richContent = node.optJSONObject("richItemRenderer")?.optJSONObject("content")
                val videoObj = richContent?.optJSONObject("videoRenderer")
                    ?: node.optJSONObject("gridVideoRenderer")
                    ?: node.optJSONObject("videoRenderer")
                    ?: node.optJSONObject("playlistVideoRenderer")
                if (videoObj != null) {
                    val track = parseVideoRenderer(videoObj, fallbackArtist, fallbackChannelId, fallbackChannelUrl)
                    if (track != null && seenIds.add(track.id)) {
                        out.add(track)
                    }
                    return
                }
                val lockupObj = richContent?.optJSONObject("lockupViewModel")
                    ?: node.optJSONObject("lockupViewModel")
                if (lockupObj != null) {
                    val track = parseLockupViewModel(lockupObj, fallbackArtist, fallbackChannelId, fallbackChannelUrl)
                    if (track != null && seenIds.add(track.id)) {
                        out.add(track)
                    }
                    return
                }
                val keys = node.keys()
                while (keys.hasNext() && out.size < maxTracks) {
                    collectBrowseVideos(node.opt(keys.next()), out, seenIds, maxTracks, fallbackArtist, fallbackChannelId, fallbackChannelUrl, depth + 1)
                }
            }
            is JSONArray -> {
                for (i in 0 until node.length()) {
                    if (out.size >= maxTracks) return
                    collectBrowseVideos(node.opt(i), out, seenIds, maxTracks, fallbackArtist, fallbackChannelId, fallbackChannelUrl, depth + 1)
                }
            }
        }
    }

    internal fun clearSoundCloudClientId() {
        synchronized(soundCloudClientIdLock) {
            cachedSoundCloudClientId = null
        }
        runCatching { soundCloudCacheFile?.delete() }
    }

    fun parseInnertubeNextJson(
        json: String,
        currentVideoId: String,
        playedIds: Set<String> = emptySet(),
        maxTracks: Int = 20,
    ): List<Track> {
        if (maxTracks <= 0 || json.isBlank()) return emptyList()
        val root = runCatching { JSONObject(json) }.getOrNull() ?: return emptyList()
        val tracks = mutableListOf<Track>()
        val seenIds = HashSet<String>()
        if (currentVideoId.isNotBlank()) seenIds.add(currentVideoId)
        playedIds.forEach { if (it.isNotBlank()) seenIds.add(it) }
        collectNextVideos(root, tracks, seenIds, maxTracks, depth = 0)
        return tracks
    }

    private fun collectNextVideos(
        node: Any?,
        out: MutableList<Track>,
        seenIds: MutableSet<String>,
        maxTracks: Int,
        depth: Int,
    ) {
        if (node == null || depth > 24 || out.size >= maxTracks) return
        when (node) {
            is JSONObject -> {
                val videoObj = node.optJSONObject("playlistPanelVideoRenderer")
                    ?: node.optJSONObject("compactVideoRenderer")
                if (videoObj != null) {
                    val track = parseVideoRenderer(videoObj)
                    if (track != null && seenIds.add(track.id)) {
                        out.add(track)
                    }
                    return
                }
                val lockupObj = node.optJSONObject("lockupViewModel")
                if (lockupObj != null) {
                    val track = parseLockupViewModel(lockupObj, "", null, null)
                    if (track != null && seenIds.add(track.id)) {
                        out.add(track)
                    }
                    return
                }
                val keys = node.keys()
                while (keys.hasNext() && out.size < maxTracks) {
                    collectNextVideos(node.opt(keys.next()), out, seenIds, maxTracks, depth + 1)
                }
            }
            is JSONArray -> {
                for (i in 0 until node.length()) {
                    if (out.size >= maxTracks) return
                    collectNextVideos(node.opt(i), out, seenIds, maxTracks, depth + 1)
                }
            }
        }
    }

    fun fetchRadioTracks(
        videoId: String,
        playedIds: Set<String> = emptySet(),
        maxTracks: Int = 20,
    ): List<Track> {
        val trimmed = videoId.trim()
        if (trimmed.isEmpty() || maxTracks <= 0) return emptyList()
        val body = JSONObject()
            .put(
                "context",
                JSONObject().put(
                    "client",
                    JSONObject()
                        .put("clientName", "WEB")
                        .put("clientVersion", INNERTUBE_WEB_CLIENT_VERSION)
                )
            )
            .put("videoId", trimmed)
            .put("playlistId", "RD$trimmed")
            .toString()
        val json = postInnertube(INNERTUBE_NEXT_URL, body, WEB_USER_AGENT) ?: return emptyList()
        return parseInnertubeNextJson(json, trimmed, playedIds, maxTracks)
    }

    fun extractYoutubeVideoId(url: String): String? {
        val trimmed = url.trim()
        if (trimmed.isEmpty()) return null
        val uri = runCatching { Uri.parse(trimmed) }.getOrNull() ?: return null
        val host = uri.host?.lowercase() ?: return null
        val id = when {
            host == "youtu.be" || host.endsWith(".youtu.be") -> {
                uri.pathSegments.firstOrNull()
            }
            host == "youtube.com" || host.endsWith(".youtube.com") -> {
                val segments = uri.pathSegments
                when {
                    segments.isEmpty() || segments[0] == "watch" -> uri.getQueryParameter("v")
                    segments[0] in setOf("shorts", "embed", "live", "v") -> segments.getOrNull(1)
                    else -> uri.getQueryParameter("v")
                }
            }
            else -> null
        }
        return id?.takeIf { it.isNotBlank() && it.all { ch -> ch.isLetterOrDigit() || ch == '_' || ch == '-' } }
    }

    fun parseInnertubeSearchJson(json: String, maxTracks: Int = 20): Pair<List<Track>, String?>? {
        val root = runCatching { JSONObject(json) }.getOrNull() ?: return null
        val tracks = mutableListOf<Track>()
        val seenIds = HashSet<String>()
        var continuation: String? = null

        val primarySections = root.optJSONObject("contents")
            ?.optJSONObject("twoColumnSearchResultsRenderer")
            ?.optJSONObject("primaryContents")
            ?.optJSONObject("sectionListRenderer")
            ?.optJSONArray("contents")

        if (primarySections != null) {
            continuation = collectSearchSections(primarySections, tracks, seenIds, maxTracks)
        } else {
            val commands = root.optJSONArray("onResponseReceivedCommands")
            if (commands != null) {
                for (i in 0 until commands.length()) {
                    val items = commands.optJSONObject(i)
                        ?.optJSONObject("appendContinuationItemsAction")
                        ?.optJSONArray("continuationItems") ?: continue
                    val token = collectSearchSections(items, tracks, seenIds, maxTracks)
                    if (continuation == null && token != null) continuation = token
                }
            }
        }

        if (tracks.isEmpty()) return null
        return tracks.take(maxTracks) to continuation
    }

    fun parseInnertubePlayerJson(json: String, userAgent: String): ResolvedStream? {
        val root = runCatching { JSONObject(json) }.getOrNull() ?: return null
        val status = root.optJSONObject("playabilityStatus")?.optString("status").orEmpty()
        if (status.isNotEmpty() && status != "OK") return null

        val streamingData = root.optJSONObject("streamingData") ?: return null
        val candidates = mutableListOf<JSONObject>()
        collectAudioFormats(streamingData.optJSONArray("adaptiveFormats"), candidates)
        if (candidates.isEmpty()) {
            collectAudioFormats(streamingData.optJSONArray("formats"), candidates)
        }
        if (candidates.isEmpty()) return null

        val best = candidates.maxWithOrNull(
            compareBy<JSONObject>(
                { it.optString("mimeType").startsWith("audio/mp4", ignoreCase = true) },
                { it.optInt("averageBitrate", it.optInt("bitrate", 0)) },
            )
        ) ?: return null

        val streamUrl = best.optString("url")
        if (streamUrl.isBlank()) return null

        val rawMime = best.optString("mimeType").substringBefore(';').trim().ifBlank { null }
        val durationSec = best.optString("approxDurationMs").toLongOrNull()?.div(1000)?.toInt()
            ?: root.optJSONObject("videoDetails")?.optString("lengthSeconds")?.toIntOrNull()

        return ResolvedStream(
            url = streamUrl,
            userAgent = userAgent,
            referer = "https://www.youtube.com/",
            fromInnertube = true,
            mimeType = rawMime,
            durationSec = durationSec,
        )
    }

    private fun collectAudioFormats(array: JSONArray?, out: MutableList<JSONObject>) {
        if (array == null) return
        for (i in 0 until array.length()) {
            val obj = array.optJSONObject(i) ?: continue
            val mime = obj.optString("mimeType")
            val url = obj.optString("url")
            if (mime.startsWith("audio/", ignoreCase = true) && url.isNotBlank()) {
                out.add(obj)
            }
        }
    }

    private fun collectSearchSections(
        sections: JSONArray,
        tracks: MutableList<Track>,
        seenIds: MutableSet<String>,
        maxTracks: Int,
    ): String? {
        var continuation: String? = null
        for (i in 0 until sections.length()) {
            val section = sections.optJSONObject(i) ?: continue
            val itemSection = section.optJSONObject("itemSectionRenderer")?.optJSONArray("contents")
            if (itemSection != null) {
                val token = collectSearchItems(itemSection, tracks, seenIds, maxTracks)
                if (continuation == null && token != null) continuation = token
            }
            val directVideo = section.optJSONObject("videoRenderer")
            if (directVideo != null && tracks.size < maxTracks) {
                parseVideoRenderer(directVideo)?.let { track ->
                    if (seenIds.add(track.id)) tracks.add(track)
                }
            }
            val contToken = section.optJSONObject("continuationItemRenderer")
                ?.optJSONObject("continuationEndpoint")
                ?.optJSONObject("continuationCommand")
                ?.optString("token")
                ?.takeIf { it.isNotBlank() }
            if (continuation == null && contToken != null) continuation = contToken
        }
        return continuation
    }

    private fun collectSearchItems(
        items: JSONArray,
        tracks: MutableList<Track>,
        seenIds: MutableSet<String>,
        maxTracks: Int,
    ): String? {
        var continuation: String? = null
        for (i in 0 until items.length()) {
            val item = items.optJSONObject(i) ?: continue
            val nestedSection = item.optJSONObject("itemSectionRenderer")?.optJSONArray("contents")
            if (nestedSection != null) {
                val token = collectSearchItems(nestedSection, tracks, seenIds, maxTracks)
                if (continuation == null && token != null) continuation = token
                continue
            }
            val video = item.optJSONObject("videoRenderer")
            if (video != null && tracks.size < maxTracks) {
                parseVideoRenderer(video)?.let { track ->
                    if (seenIds.add(track.id)) tracks.add(track)
                }
                continue
            }
            val contToken = item.optJSONObject("continuationItemRenderer")
                ?.optJSONObject("continuationEndpoint")
                ?.optJSONObject("continuationCommand")
                ?.optString("token")
                ?.takeIf { it.isNotBlank() }
            if (continuation == null && contToken != null) continuation = contToken
        }
        return continuation
    }

    private fun parseVideoRenderer(
        video: JSONObject,
        fallbackArtist: String = "",
        fallbackChannelId: String? = null,
        fallbackChannelUrl: String? = null,
    ): Track? {
        val videoId = video.optString("videoId")
        if (videoId.isBlank()) return null
        val title = readInnertubeText(video.optJSONObject("title")).orEmpty()
        if (title.isBlank()) return null
        val artist = readInnertubeText(video.optJSONObject("ownerText"))
            ?: readInnertubeText(video.optJSONObject("longBylineText"))
            ?: readInnertubeText(video.optJSONObject("shortBylineText"))
            ?: fallbackArtist
        val (parsedChannelId, parsedChannelUrl) = extractInnertubeChannel(video)
        val channelId = parsedChannelId ?: fallbackChannelId?.trim()?.ifEmpty { null }
        val channelUrl = parsedChannelUrl
            ?: fallbackChannelUrl?.trim()?.takeIf { isHttpUrl(it) }
            ?: channelId?.let { "https://www.youtube.com/channel/$it" }
        val artUrl = pickInnertubeThumb(video.optJSONObject("thumbnail")?.optJSONArray("thumbnails"))
        val durationSec = parseDurationText(readInnertubeText(video.optJSONObject("lengthText")))
            .takeIf { it > 0 }
            ?: video.optString("lengthSeconds").toIntOrNull()?.coerceAtLeast(0)
            ?: 0
        return Track(
            id = videoId,
            title = title,
            artist = artist,
            url = "https://www.youtube.com/watch?v=$videoId",
            artUrl = artUrl,
            durationSec = durationSec,
            source = Track.SOURCE_YOUTUBE,
            channelId = channelId,
            channelUrl = channelUrl,
        )
    }

    private fun parseLockupViewModel(
        lockup: JSONObject,
        fallbackArtist: String,
        fallbackChannelId: String?,
        fallbackChannelUrl: String?,
    ): Track? {
        val contentType = lockup.optString("contentType").trim()
        if (contentType.isNotEmpty() && contentType != "LOCKUP_CONTENT_TYPE_VIDEO") return null
        val videoId = lockup.optString("contentId").trim().ifEmpty {
            lockup.optJSONObject("rendererContext")
                ?.optJSONObject("commandContext")
                ?.optJSONObject("onTap")
                ?.optJSONObject("innertubeCommand")
                ?.optJSONObject("watchEndpoint")
                ?.optString("videoId")
                ?.trim()
                .orEmpty()
        }
        if (videoId.isBlank()) return null
        val titleObj = lockup.optJSONObject("metadata")
            ?.optJSONObject("lockupMetadataViewModel")
            ?.optJSONObject("title")
        val title = titleObj?.optString("content")?.trim()?.ifEmpty { null }
            ?: readInnertubeText(titleObj).orEmpty()
        if (title.isBlank()) return null
        val thumbVm = lockup.optJSONObject("contentImage")?.optJSONObject("thumbnailViewModel")
        val artUrl = pickInnertubeThumb(thumbVm?.optJSONObject("image")?.optJSONArray("sources"))
        val durationSec = extractLockupDurationSec(thumbVm?.optJSONArray("overlays"))
            .takeIf { it > 0 }
            ?: extractLockupDurationSec(lockup.optJSONArray("overlays"))
        val channelId = fallbackChannelId?.trim()?.ifEmpty { null }
        val channelUrl = fallbackChannelUrl?.trim()?.takeIf { isHttpUrl(it) }
            ?: channelId?.let { "https://www.youtube.com/channel/$it" }
        return Track(
            id = videoId,
            title = title,
            artist = fallbackArtist,
            url = "https://www.youtube.com/watch?v=$videoId",
            artUrl = artUrl,
            durationSec = durationSec,
            source = Track.SOURCE_YOUTUBE,
            channelId = channelId,
            channelUrl = channelUrl,
        )
    }

    private fun extractLockupDurationSec(overlays: JSONArray?): Int {
        if (overlays == null) return 0
        for (i in 0 until overlays.length()) {
            val badges = overlays.optJSONObject(i)
                ?.optJSONObject("thumbnailBottomOverlayViewModel")
                ?.optJSONArray("badges") ?: continue
            for (j in 0 until badges.length()) {
                val text = badges.optJSONObject(j)
                    ?.optJSONObject("thumbnailBadgeViewModel")
                    ?.optString("text")
                val sec = parseDurationText(text)
                if (sec > 0) return sec
            }
        }
        return 0
    }

    private fun extractInnertubeChannel(video: JSONObject): Pair<String?, String?> {
        val fields = listOf("ownerText", "longBylineText", "shortBylineText")
        var browseId: String? = null
        var channelUrl: String? = null
        fun readEndpoint(nav: JSONObject?) {
            if (nav == null) return
            val browse = nav.optJSONObject("browseEndpoint")
            if (browseId == null) {
                browseId = browse?.optString("browseId")?.trim()?.ifEmpty { null }
            }
            if (channelUrl == null) {
                val rawUrl = browse?.optString("canonicalBaseUrl")?.trim().orEmpty()
                    .ifEmpty {
                        nav.optJSONObject("commandMetadata")
                            ?.optJSONObject("webCommandMetadata")
                            ?.optString("url")
                            ?.trim()
                            .orEmpty()
                    }
                channelUrl = when {
                    rawUrl.startsWith("/") -> "https://www.youtube.com$rawUrl"
                    isHttpUrl(rawUrl) -> rawUrl
                    else -> null
                }
            }
        }
        for (field in fields) {
            val obj = video.optJSONObject(field) ?: continue
            readEndpoint(obj.optJSONObject("navigationEndpoint"))
            val runs = obj.optJSONArray("runs")
            if (runs != null) {
                for (i in 0 until runs.length()) {
                    readEndpoint(runs.optJSONObject(i)?.optJSONObject("navigationEndpoint"))
                    if (browseId != null && channelUrl != null) break
                }
            }
            if (browseId != null && channelUrl != null) break
        }
        val finalUrl = channelUrl ?: browseId?.let { "https://www.youtube.com/channel/$it" }
        return browseId to finalUrl
    }

    private fun readInnertubeText(obj: JSONObject?): String? {
        if (obj == null) return null
        val simple = obj.optString("simpleText")
        if (simple.isNotBlank()) return simple
        val runs = obj.optJSONArray("runs") ?: return null
        val sb = StringBuilder()
        for (i in 0 until runs.length()) {
            sb.append(runs.optJSONObject(i)?.optString("text").orEmpty())
        }
        return sb.toString().takeIf { it.isNotBlank() }
    }

    private fun pickInnertubeThumb(thumbnails: JSONArray?): String {
        if (thumbnails == null || thumbnails.length() == 0) return ""
        var bestUrl = ""
        var bestHeight = -1
        for (i in 0 until thumbnails.length()) {
            val t = thumbnails.optJSONObject(i) ?: continue
            val url = t.optString("url")
            val h = t.optInt("height", 0)
            if (url.isNotBlank() && h in 1..500 && h > bestHeight) {
                bestHeight = h
                bestUrl = url
            }
        }
        if (bestUrl.isNotEmpty()) return bestUrl
        return thumbnails.optJSONObject(0)?.optString("url").orEmpty()
    }

    private fun parseDurationText(text: String?): Int {
        if (text.isNullOrBlank()) return 0
        val parts = text.trim().split(':').mapNotNull { it.toIntOrNull() }
        return when (parts.size) {
            2 -> parts[0] * 60 + parts[1]
            3 -> parts[0] * 3600 + parts[1] * 60 + parts[2]
            else -> 0
        }.coerceAtLeast(0)
    }

    private fun searchInnertube(query: String): Results? {
        val body = JSONObject()
            .put(
                "context",
                JSONObject().put(
                    "client",
                    JSONObject()
                        .put("clientName", "WEB")
                        .put("clientVersion", INNERTUBE_WEB_CLIENT_VERSION)
                )
            )
            .put("query", query)
            .put("params", "EgIQAQ==")
            .toString()
        val json = postInnertube(INNERTUBE_SEARCH_URL, body, WEB_USER_AGENT) ?: return null
        val (tracks, token) = parseInnertubeSearchJson(json) ?: return null
        return Results(tracks = tracks, continuationToken = token)
    }

    private fun searchInnertubeContinuation(continuationToken: String): Results {
        val body = JSONObject()
            .put(
                "context",
                JSONObject().put(
                    "client",
                    JSONObject()
                        .put("clientName", "WEB")
                        .put("clientVersion", INNERTUBE_WEB_CLIENT_VERSION)
                )
            )
            .put("continuation", continuationToken)
            .toString()
        val json = postInnertube(INNERTUBE_SEARCH_URL, body, WEB_USER_AGENT) ?: return Results(emptyList())
        val (tracks, nextToken) = parseInnertubeSearchJson(json) ?: return Results(emptyList())
        return Results(tracks = tracks, continuationToken = nextToken)
    }

    private fun resolveFastOnly(pageUrl: String, rejected: Set<Int> = emptySet()): ResolvedStream? {
        val videoId = extractYoutubeVideoId(pageUrl)
        if (videoId != null) return resolveViaInnertube(videoId, rejected)
        if (isSoundCloudTrackUrl(pageUrl)) return resolveViaSoundCloud(pageUrl)
        return null
    }

    private fun resolveViaInnertube(videoId: String, rejected: Set<Int>): ResolvedStream? {
        val clients = innertubePlayerClients()
        for (idx in ytPlayerClientOrder(lastWorkingYtClient.get())) {
            if (idx in rejected) continue
            val client = clients[idx]
            val body = buildInnertubePlayerBody(client, videoId)
            val visitor = if (client.clientName == "VISIONOS") {
                val page = getHttp("https://www.youtube.com/watch?v=$videoId", client.userAgent,
                    256 * 1024, INNERTUBE_CONNECT_TIMEOUT_MS, INNERTUBE_READ_TIMEOUT_MS)
                    ?.takeIf { it.first in 200..299 } ?: continue
                watchVisitor(page.second) ?: continue
            } else null
            val json = postInnertube(INNERTUBE_PLAYER_URL, body, client.userAgent, visitor) ?: continue
            val parsed = parseInnertubePlayerJson(json, client.userAgent)
            if (parsed != null) {
                return parsed.copy(clientIndex = idx)
            }
        }
        return null
    }

    private fun fetchInnertubeBrowse(
        browseId: String,
        params: String?,
        fallbackArtist: String,
        fallbackChannelId: String?,
        fallbackChannelUrl: String?,
    ): List<Track> {
        val body = JSONObject()
            .put(
                "context",
                JSONObject().put(
                    "client",
                    JSONObject()
                        .put("clientName", "WEB")
                        .put("clientVersion", INNERTUBE_WEB_CLIENT_VERSION)
                )
            )
            .put("browseId", browseId)
            .apply { if (!params.isNullOrBlank()) put("params", params) }
            .toString()
        val json = postInnertube(INNERTUBE_BROWSE_URL, body, WEB_USER_AGENT) ?: return emptyList()
        return parseInnertubeBrowseJson(json, fallbackArtist, fallbackChannelId, fallbackChannelUrl, ARTIST_MAX_TRACKS)
    }

    private fun searchSoundCloudDirect(query: String, offset: Int, nextHref: String? = null): Results? {
        val resp = getSoundCloudJsonWithRefresh { id ->
            searchSoundCloudUrl(query = query, clientId = id, offset = offset, nextHref = nextHref)
        } ?: return null
        if (resp.first !in 200..299) return null
        val page = parseSoundCloudTracksPage(resp.second, SOUNDCLOUD_PAGE_SIZE)
        if (page.tracks.isEmpty()) return null
        return Results(
            tracks = page.tracks,
            soundCloudQuery = query,
            soundCloudOffset = offset + SOUNDCLOUD_PAGE_SIZE,
            soundCloudHasMore = page.hasMore,
            soundCloudNextHref = page.nextHref,
        )
    }

    private fun resolveSoundCloudUserId(channelUrl: String): String? {
        val encoded = urlEncode(channelUrl.trim().substringBefore('#'))
        val resp = getSoundCloudJsonWithRefresh { id ->
            "$SOUNDCLOUD_RESOLVE_URL?url=$encoded&client_id=$id"
        } ?: return null
        if (resp.first !in 200..299) return null
        val root = runCatching { JSONObject(resp.second) }.getOrNull() ?: return null
        val id = root.optLong("id", 0L)
        if (id > 0L) return id.toString()
        return root.optString("id").trim().takeIf { it.isNotEmpty() && it.all(Char::isDigit) }
    }

    private fun getSoundCloudJsonWithRefresh(
        maxBytes: Int = SOUNDCLOUD_MAX_BYTES,
        urlForClientId: (String) -> String,
    ): Pair<Int, String>? {
        var clientId = getOrDiscoverSoundCloudClientId() ?: return null
        var resp = getHttp(urlForClientId(clientId), WEB_USER_AGENT, maxBytes) ?: return null
        if (resp.first == 401 || resp.first == 403) {
            clearSoundCloudClientId()
            clientId = getOrDiscoverSoundCloudClientId() ?: return null
            resp = getHttp(urlForClientId(clientId), WEB_USER_AGENT, maxBytes) ?: return null
            if (resp.first == 401 || resp.first == 403) {
                clearSoundCloudClientId()
                return resp
            }
        }
        return resp
    }

    private fun resolveViaSoundCloud(pageUrl: String): ResolvedStream? {
        val cleanUrl = pageUrl.trim().substringBefore('#')
        val encodedUrl = urlEncode(cleanUrl)
        val resolveResp = getSoundCloudJsonWithRefresh { id ->
            "$SOUNDCLOUD_RESOLVE_URL?url=$encodedUrl&client_id=$id"
        } ?: return null
        if (resolveResp.first !in 200..299) return null

        val transcoding = selectSoundCloudTranscoding(resolveResp.second) ?: return null
        val sep = if (transcoding.url.contains('?')) '&' else '?'
        val clientId = synchronized(soundCloudClientIdLock) { cachedSoundCloudClientId }
            ?: getOrDiscoverSoundCloudClientId() ?: return null
        val streamResp = getHttp("${transcoding.url}${sep}client_id=$clientId", WEB_USER_AGENT, SOUNDCLOUD_MAX_BYTES)
            ?: return null
        if (streamResp.first == 401 || streamResp.first == 403) {
            clearSoundCloudClientId()
            return null
        }
        if (streamResp.first !in 200..299) return null

        val streamUrl = parseSoundCloudStreamUrlJson(streamResp.second) ?: return null
        return ResolvedStream(
            url = streamUrl,
            userAgent = WEB_USER_AGENT,
            referer = SOUNDCLOUD_HOME_URL,
            fromInnertube = false,
            mimeType = transcoding.mimeType,
            durationSec = transcoding.durationSec,
        )
    }

    private fun isHttpUrl(value: String): Boolean {
        val trimmed = value.trim()
        return trimmed.startsWith("https://", ignoreCase = true) || trimmed.startsWith("http://", ignoreCase = true)
    }

    private fun urlEncode(value: String): String = URLEncoder.encode(value, Charsets.UTF_8.name())

    private fun getOrDiscoverSoundCloudClientId(): String? {
        synchronized(soundCloudClientIdLock) {
            cachedSoundCloudClientId?.let { return it }
            soundCloudCacheFile?.let { file ->
                loadSoundCloudClientIdFromDisk(file)?.let { diskId ->
                    cachedSoundCloudClientId = diskId
                    return diskId
                }
            }
        }
        val homeResp = getHttp(SOUNDCLOUD_HOME_URL, WEB_USER_AGENT, SOUNDCLOUD_MAX_BYTES) ?: return null
        if (homeResp.first !in 200..299) return null
        val scripts = extractSoundCloudScriptUrls(homeResp.second, SOUNDCLOUD_MAX_SCRIPTS)
        for (scriptUrl in scripts.asReversed()) {
            val jsResp = getHttp(scriptUrl, WEB_USER_AGENT, SOUNDCLOUD_MAX_BYTES) ?: continue
            if (jsResp.first !in 200..299) continue
            val found = extractSoundCloudClientId(jsResp.second)
            if (found != null) {
                synchronized(soundCloudClientIdLock) {
                    cachedSoundCloudClientId = found
                }
                soundCloudCacheFile?.let { saveSoundCloudClientIdToDisk(it, found) }
                return found
            }
        }
        return null
    }

    private fun getHttp(
        url: String,
        userAgent: String,
        maxBytes: Int,
        connectTimeoutMs: Int = SOUNDCLOUD_CONNECT_TIMEOUT_MS,
        readTimeoutMs: Int = SOUNDCLOUD_READ_TIMEOUT_MS,
    ): Pair<Int, String>? {
        val connection = runCatching { URL(url).openConnection() as HttpURLConnection }.getOrNull() ?: return null
        return try {
            ResolutionJob.attach(connection)
            connection.requestMethod = "GET"
            connection.connectTimeout = connectTimeoutMs
            connection.readTimeout = readTimeoutMs
            connection.instanceFollowRedirects = true
            connection.setRequestProperty("User-Agent", userAgent)
            val code = connection.responseCode
            val stream = if (code in 200..299) connection.inputStream else null
            val body = stream?.let { readCapped(it, maxBytes) }.orEmpty()
            code to body
        } catch (_: IOException) {
            null
        } finally {
            ResolutionJob.detach(connection)
        }
    }

    private fun resolveViaNewPipe(pageUrl: String): ResolvedStream {
        val stream = StreamInfo.getInfo(NewPipe.getServiceByUrl(pageUrl), pageUrl).audioStreams
            .filter { it.isUrl }
            .filterNot { it.deliveryMethod == DeliveryMethod.HLS && it.format == MediaFormat.OPUS }
            .filter { it.deliveryMethod == DeliveryMethod.HLS || it.deliveryMethod == DeliveryMethod.PROGRESSIVE_HTTP }
            .maxWithOrNull(compareBy<AudioStream>({ it.averageBitrate }, { it.deliveryMethod == DeliveryMethod.PROGRESSIVE_HTTP }))
            ?: throw IOException("No playable audio for this song (it may be private, paid-only or region locked)")
        val mime = if (stream.deliveryMethod == DeliveryMethod.HLS) MimeTypes.APPLICATION_M3U8 else null
        return ResolvedStream(
            url = stream.content,
            userAgent = WEB_USER_AGENT,
            referer = null,
            fromInnertube = false,
            mimeType = mime,
        )
    }

    internal fun watchVisitor(html: String): String? {
        val value = html.substringAfter("\"VISITOR_DATA\":", "").trimStart()
        if (!value.startsWith('"')) return null
        return runCatching { org.json.JSONTokener(value).nextValue() as? String }.getOrNull()
            ?.takeIf { it.length in 1..1024 && it.all { c -> c.code in 33..126 } }
    }

    private fun postInnertube(endpoint: String, jsonBody: String, userAgent: String, visitor: String? = null): String? {
        val connection = runCatching { URL(endpoint).openConnection() as HttpURLConnection }.getOrNull() ?: return null
        return try {
            ResolutionJob.attach(connection)
            connection.requestMethod = "POST"
            connection.connectTimeout = INNERTUBE_CONNECT_TIMEOUT_MS
            connection.readTimeout = INNERTUBE_READ_TIMEOUT_MS
            connection.doOutput = true
            connection.setRequestProperty("User-Agent", userAgent)
            connection.setRequestProperty("Content-Type", "application/json")
            if (visitor != null) {
                connection.setRequestProperty("X-Goog-Visitor-Id", visitor)
                connection.setRequestProperty("Origin", "https://www.youtube.com")
                connection.setRequestProperty("Referer", "https://www.youtube.com/")
            }
            connection.outputStream.use { it.write(jsonBody.toByteArray(Charsets.UTF_8)) }
            if (connection.responseCode !in 200..299) return null
            readCapped(connection.inputStream, INNERTUBE_MAX_BYTES)
        } catch (_: IOException) {
            null
        } finally {
            ResolutionJob.detach(connection)
        }
    }

    private fun readCapped(input: InputStream, maxBytes: Int): String {
        val buffer = ByteArray(8192)
        val out = ByteArrayOutputStream()
        var total = 0
        input.use { stream ->
            while (total < maxBytes) {
                val read = stream.read(buffer, 0, minOf(buffer.size, maxBytes - total))
                if (read <= 0) break
                out.write(buffer, 0, read)
                total += read
            }
        }
        return out.toString(Charsets.UTF_8.name())
    }

    private fun readCappedOrThrow(input: InputStream, maxBytes: Int): String {
        val buffer = ByteArray(8192)
        val out = ByteArrayOutputStream()
        var total = 0
        input.use { stream ->
            while (true) {
                val read = stream.read(buffer)
                if (read <= 0) break
                total += read
                if (total > maxBytes) {
                    throw IOException("Response too large")
                }
                out.write(buffer, 0, read)
            }
        }
        return out.toString(Charsets.UTF_8.name())
    }

    private fun getCachedPage(pageUrl: String): ResolvedStream? {
        val now = System.currentTimeMillis()
        synchronized(cacheLock) {
            val entry = pageCache[pageUrl] ?: return null
            if (entry.expiresAtMs <= now) {
                pageCache.remove(pageUrl)
                return null
            }
            return entry.stream
        }
    }

    internal fun effectiveExpiryMs(url: String, ttlDeadlineMs: Long): Long {
        fun digits(value: String) = value.takeIf { it.all { digit -> digit in '0'..'9' } }?.toLongOrNull()
        val base = url.substringBefore('#')
        val expiry = base.substringAfter('?', "").split('&').firstNotNullOfOrNull {
            if (it.startsWith("expire=")) digits(it.substringAfter('=')) else null
        } ?: base.substringBefore('?').split('/').zipWithNext().firstNotNullOfOrNull { (key, value) ->
            if (key == "expire") digits(value) else null
        } ?: return ttlDeadlineMs
        return minOf(ttlDeadlineMs, (expiry - 120).coerceIn(0, Long.MAX_VALUE / 1000) * 1000)
    }

    internal fun cacheStream(pageUrl: String, stream: ResolvedStream) {
        val now = System.currentTimeMillis()
        val expiry = effectiveExpiryMs(stream.url, now + CACHE_TTL_MS)
        if (expiry <= now) return
        synchronized(cacheLock) {
            if (pageCache[pageUrl]?.stream !== stream) pageCache[pageUrl] = CacheEntry(stream, expiry)
        }
    }

    internal fun buildResolvedMediaItem(item: MediaItem, resolved: ResolvedStream): MediaItem =
        item.buildUpon()
            .setUri(resolved.url)
            .setMimeType(if (resolved.mimeType == MimeTypes.APPLICATION_M3U8) MimeTypes.APPLICATION_M3U8 else null)
            .build()

    /** Desktop ids: YouTube uses the video id (so desktop favorites match); SoundCloud uses the page URL. */
    private fun idFor(source: OnlineSource, url: String): String = when (source) {
        OnlineSource.YouTube -> {
            runCatching { ServiceList.YouTube.streamLHFactory.getId(url) }.getOrDefault(url)
        }
        OnlineSource.SoundCloud -> url
    }

    private fun List<*>.toTracks(source: OnlineSource): List<Track> = filterIsInstance<StreamInfoItem>().map { item ->
        Track(
            id = idFor(source, item.url),
            title = item.name,
            artist = item.uploaderName.orEmpty(),
            url = item.url,
            artUrl = pickArt(item.thumbnails),
            durationSec = item.duration.coerceAtLeast(0).toInt(),
            source = source.label,
        )
    }

    /** Largest artwork up to 500px: enough for the 216dp cover without huge downloads. */
    private fun pickArt(images: List<Image>): String =
        (images.filter { it.height in 1..500 }.maxByOrNull { it.height } ?: images.firstOrNull())?.url.orEmpty()

    private object HttpDownloader : Downloader() {
        override fun execute(request: Request): Response {
            val connection = URL(request.url()).openConnection() as HttpURLConnection
            try {
                ResolutionJob.attach(connection)
                connection.requestMethod = request.httpMethod()
                connection.connectTimeout = 10_000
                connection.readTimeout = 15_000
                connection.setRequestProperty("User-Agent", WEB_USER_AGENT)
                request.headers().forEach { (name, values) ->
                    values.forEach { connection.addRequestProperty(name, it) }
                }
                request.dataToSend()?.let { body ->
                    connection.doOutput = true
                    connection.outputStream.use { it.write(body) }
                }
                val code = connection.responseCode
                if (code == 429) {
                    throw ReCaptchaException("Too many requests, try again in a minute", request.url())
                }
                val stream = if (code >= 400) connection.errorStream else connection.inputStream
                if (connection.contentLengthLong > HTTP_DOWNLOADER_MAX_BYTES) {
                    stream?.close()
                    throw IOException("Response too large")
                }
                val body = stream?.let { readCappedOrThrow(it, HTTP_DOWNLOADER_MAX_BYTES) }.orEmpty()
                val headers = connection.headerFields.filterKeys { it != null }.mapKeys { it.key!! }
                return Response(code, connection.responseMessage, headers, body, connection.url.toString())
            } finally {
                ResolutionJob.detach(connection)
            }
        }
    }
}

/**
 * YouTube rejects `videoplayback` requests (HTTP 403) unless they look like the client that
 * produced the URL. InnerTube streams use normal GET with exact client User-Agent & Referer;
 * NewPipe fallback streams mirror YoutubeHttpDataSource: POST with body "x\0", request counter,
 * matching User-Agent, and Origin/Referer for WEB-client URLs.
 */
@UnstableApi
class YouTubeRequests(private val stream: ResolvedStream) : ResolvingDataSource.Resolver {
    private val postBody = byteArrayOf(0x78, 0)
    private val requestNumber = AtomicLong()

    override fun resolveDataSpec(dataSpec: DataSpec): DataSpec {
        val uri = dataSpec.uri
        if (uri.host?.endsWith("googlevideo.com") != true || uri.path?.startsWith("/videoplayback") != true) {
            return dataSpec
        }
        val url = uri.toString()
        val headers = dataSpec.httpRequestHeaders.toMutableMap()
        if (stream.fromInnertube) {
            headers["User-Agent"] = stream.userAgent
            stream.referer?.let { headers["Referer"] = it }
            return dataSpec.buildUpon()
                .setHttpRequestHeaders(headers)
                .build()
        }

        headers["User-Agent"] = if (YoutubeParsingHelper.isVisionOsStreamingUrl(url)) {
            YoutubeParsingHelper.getVisionOsUserAgent(null)
        } else {
            Online.WEB_USER_AGENT
        }
        if (YoutubeParsingHelper.isWebStreamingUrl(url)) {
            headers["Origin"] = "https://www.youtube.com"
            headers["Referer"] = "https://www.youtube.com"
            headers["Sec-Fetch-Dest"] = "empty"
            headers["Sec-Fetch-Mode"] = "cors"
            headers["Sec-Fetch-Site"] = "cross-site"
        }
        val numbered = if (url.contains("&rn=")) uri else Uri.parse("$url&rn=${requestNumber.incrementAndGet()}")
        return dataSpec.buildUpon()
            .setUri(numbered)
            .setHttpMethod(DataSpec.HTTP_METHOD_POST)
            .setHttpBody(postBody)
            .setHttpRequestHeaders(headers)
            .build()
    }
}
