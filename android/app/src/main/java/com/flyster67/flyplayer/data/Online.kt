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
import java.io.IOException
import java.io.InputStream
import java.net.HttpURLConnection
import java.net.URL
import java.net.URLEncoder
import java.util.concurrent.atomic.AtomicLong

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
    const val WEB_USER_AGENT = "Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:128.0) Gecko/20100101 Firefox/128.0"
    private const val INNERTUBE_WEB_CLIENT_VERSION = "2.20250101.00.00"
    private const val ANDROID_VR_CLIENT_VERSION = "1.60.19"
    private const val ANDROID_VR_USER_AGENT =
        "com.google.android.apps.youtube.vr.oculus/1.60.19 (Linux; U; Android 12L; eureka-user Build/SQ3A.220605.009.A1) gzip"
    private const val IOS_CLIENT_VERSION = "20.10.4"
    private const val IOS_USER_AGENT =
        "com.google.ios.youtube/20.10.4 (iPhone16,2; U; CPU iOS 18_3_2 like Mac OS X;)"
    private const val TV_EMBEDDED_CLIENT_VERSION = "2.0"
    private const val TV_EMBEDDED_USER_AGENT = "Mozilla/5.0 (ChromiumStylePlatform) Cobalt/Version"
    private const val TV_EMBEDDED_URL = "https://www.youtube.com/"

    private const val INNERTUBE_SEARCH_URL = "https://www.youtube.com/youtubei/v1/search?prettyPrint=false"
    private const val INNERTUBE_PLAYER_URL = "https://www.youtube.com/youtubei/v1/player?prettyPrint=false"
    private const val INNERTUBE_CONNECT_TIMEOUT_MS = 4_000
    private const val INNERTUBE_READ_TIMEOUT_MS = 5_000
    private const val INNERTUBE_MAX_BYTES = 2 * 1024 * 1024
    private const val SOUNDCLOUD_HOME_URL = "https://soundcloud.com/"
    private const val SOUNDCLOUD_RESOLVE_URL = "https://api-v2.soundcloud.com/resolve"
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
    private const val MAX_PLAYLIST_TRACKS = 500

    init {
        NewPipe.init(HttpDownloader)
    }

    class Results(
        val tracks: List<Track>,
        val next: Page? = null,
        val extractor: SearchExtractor? = null,
        val continuationToken: String? = null,
    ) {
        val hasMore: Boolean get() = next != null || !continuationToken.isNullOrBlank()
    }

    private data class CacheEntry(val stream: ResolvedStream, val expiresAtMs: Long)

    private val cacheLock = Any()
    private val pageCache = object : LinkedHashMap<String, CacheEntry>(CACHE_MAX_ENTRIES, 0.75f, true) {
        override fun removeEldestEntry(eldest: MutableMap.MutableEntry<String, CacheEntry>?): Boolean =
            size > CACHE_MAX_ENTRIES
    }
    private val streamCache = object : LinkedHashMap<String, CacheEntry>(CACHE_MAX_ENTRIES, 0.75f, true) {
        override fun removeEldestEntry(eldest: MutableMap.MutableEntry<String, CacheEntry>?): Boolean =
            size > CACHE_MAX_ENTRIES
    }
    private val preferFallbackPages = LinkedHashSet<String>()
    private val soundCloudClientIdLock = Any()
    @Volatile
    private var cachedSoundCloudClientId: String? = null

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
            return runCatching { searchInnertubeContinuation(previous.continuationToken) }
                .getOrDefault(Results(emptyList()))
        }
        val extractor = previous.extractor ?: return Results(emptyList())
        val next = previous.next ?: return Results(emptyList())
        val page = extractor.getPage(next)
        return Results(page.items.toTracks(source), page.nextPage, extractor)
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
        val tracks = info.relatedItems.toTracks(source).toMutableList()
        var next = info.nextPage
        while (next != null && tracks.size < MAX_PLAYLIST_TRACKS) {
            val page = PlaylistInfo.getMoreItems(service, url, next)
            tracks += page.items.toTracks(source)
            next = page.nextPage
        }
        if (tracks.isEmpty()) {
            throw IOException("Playlist is empty or private")
        }
        return info.name.ifBlank { "Imported Playlist" } to tracks.distinctBy { it.id }
    }

    /**
     * Swaps a YouTube / SoundCloud page URL for a playable audio stream.
     * Uses cached stream -> InnerTube (ANDROID_VR -> IOS -> TVHTML5_SIMPLY_EMBEDDED_PLAYER) /
     * direct SoundCloud -> NewPipeExtractor fallback.
     */
    fun resolve(item: MediaItem, forceFallback: Boolean = false): MediaItem {
        val pageUrl = item.localConfiguration?.uri?.toString() ?: throw IOException("No song link")
        val useFallback = forceFallback || consumePreferFallback(pageUrl)
        if (!useFallback) {
            getCachedPage(pageUrl)?.let { cached ->
                return buildResolvedMediaItem(item, cached)
            }
        }

        val resolved = (if (!useFallback) resolveFastOnly(pageUrl) else null)
            ?: resolveViaNewPipe(pageUrl)

        cacheStream(pageUrl, resolved)
        return buildResolvedMediaItem(item, resolved)
    }

    fun invalidateStream(pageUrl: String) {
        synchronized(cacheLock) {
            val removed = pageCache.remove(pageUrl)
            if (removed != null) {
                streamCache.remove(removed.stream.url)
            }
            preferFallbackPages.remove(pageUrl)
        }
    }

    fun markPreferFallback(pageUrl: String) {
        synchronized(cacheLock) {
            preferFallbackPages.remove(pageUrl)
            while (preferFallbackPages.size >= CACHE_MAX_ENTRIES) {
                val iterator = preferFallbackPages.iterator()
                if (!iterator.hasNext()) break
                iterator.next()
                iterator.remove()
            }
            preferFallbackPages.add(pageUrl)
        }
    }

    fun streamHeadersFor(streamUrl: String): ResolvedStream? {
        val now = System.currentTimeMillis()
        synchronized(cacheLock) {
            val entry = streamCache[streamUrl] ?: return null
            if (entry.expiresAtMs <= now) {
                streamCache.remove(streamUrl)
                return null
            }
            return entry.stream
        }
    }

    fun prewarm(pageUrl: String) {
        if (getCachedPage(pageUrl) != null) return
        runCatching { resolve(MediaItem.fromUri(pageUrl)) }
    }

    /**
     * Speculative fast-only pre-resolve: tries InnerTube or direct SoundCloud ONLY.
     * Never invokes NewPipeExtractor and only updates Online's in-memory caches.
     */
    fun prewarmFastOnly(pageUrl: String): Boolean {
        if (getCachedPage(pageUrl) != null) return true
        if (isPreferFallback(pageUrl)) return false
        val resolved = runCatching { resolveFastOnly(pageUrl) }.getOrNull() ?: return false
        cacheStream(pageUrl, resolved)
        return true
    }

    fun innertubePlayerClients(): List<InnertubeClient> = listOf(
        InnertubeClient("ANDROID_VR", ANDROID_VR_CLIENT_VERSION, ANDROID_VR_USER_AGENT),
        InnertubeClient("IOS", IOS_CLIENT_VERSION, IOS_USER_AGENT),
        InnertubeClient(
            "TVHTML5_SIMPLY_EMBEDDED_PLAYER",
            TV_EMBEDDED_CLIENT_VERSION,
            TV_EMBEDDED_USER_AGENT,
            thirdPartyEmbedUrl = TV_EMBEDDED_URL,
        ),
    )

    fun buildInnertubePlayerBody(client: InnertubeClient, videoId: String): String {
        val context = JSONObject().put(
            "client",
            JSONObject()
                .put("clientName", client.clientName)
                .put("clientVersion", client.clientVersion)
        )
        client.thirdPartyEmbedUrl?.let { embedUrl ->
            context.put("thirdParty", JSONObject().put("embedUrl", embedUrl))
        }
        return JSONObject()
            .put("context", context)
            .put("videoId", videoId)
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
                (if (!isPreview) 10 else 0)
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

    internal fun clearSoundCloudClientId() {
        synchronized(soundCloudClientIdLock) {
            cachedSoundCloudClientId = null
        }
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
        var continuation: String? = null

        val primarySections = root.optJSONObject("contents")
            ?.optJSONObject("twoColumnSearchResultsRenderer")
            ?.optJSONObject("primaryContents")
            ?.optJSONObject("sectionListRenderer")
            ?.optJSONArray("contents")

        if (primarySections != null) {
            continuation = collectSearchSections(primarySections, tracks, maxTracks)
        } else {
            val commands = root.optJSONArray("onResponseReceivedCommands")
            if (commands != null) {
                for (i in 0 until commands.length()) {
                    val items = commands.optJSONObject(i)
                        ?.optJSONObject("appendContinuationItemsAction")
                        ?.optJSONArray("continuationItems") ?: continue
                    val token = collectSearchItems(items, tracks, maxTracks)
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
        maxTracks: Int,
    ): String? {
        var continuation: String? = null
        for (i in 0 until sections.length()) {
            val section = sections.optJSONObject(i) ?: continue
            val itemSection = section.optJSONObject("itemSectionRenderer")?.optJSONArray("contents")
            if (itemSection != null) {
                val token = collectSearchItems(itemSection, tracks, maxTracks)
                if (continuation == null && token != null) continuation = token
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
        maxTracks: Int,
    ): String? {
        var continuation: String? = null
        for (i in 0 until items.length()) {
            val item = items.optJSONObject(i) ?: continue
            val video = item.optJSONObject("videoRenderer")
            if (video != null && tracks.size < maxTracks) {
                parseVideoRenderer(video)?.let { tracks.add(it) }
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

    private fun parseVideoRenderer(video: JSONObject): Track? {
        val videoId = video.optString("videoId")
        if (videoId.isBlank()) return null
        val title = readInnertubeText(video.optJSONObject("title")).orEmpty()
        if (title.isBlank()) return null
        val artist = readInnertubeText(video.optJSONObject("ownerText"))
            ?: readInnertubeText(video.optJSONObject("longBylineText"))
            ?: readInnertubeText(video.optJSONObject("shortBylineText"))
            ?: ""
        val artUrl = pickInnertubeThumb(video.optJSONObject("thumbnail")?.optJSONArray("thumbnails"))
        val durationSec = parseDurationText(readInnertubeText(video.optJSONObject("lengthText")))
        return Track(
            id = videoId,
            title = title,
            artist = artist,
            url = "https://www.youtube.com/watch?v=$videoId",
            artUrl = artUrl,
            durationSec = durationSec,
            source = Track.SOURCE_YOUTUBE,
        )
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

    private fun resolveFastOnly(pageUrl: String): ResolvedStream? {
        val videoId = extractYoutubeVideoId(pageUrl)
        if (videoId != null) return resolveViaInnertube(videoId)
        if (isSoundCloudTrackUrl(pageUrl)) return resolveViaSoundCloud(pageUrl)
        return null
    }

    private fun resolveViaInnertube(videoId: String): ResolvedStream? {
        for (client in innertubePlayerClients()) {
            val body = buildInnertubePlayerBody(client, videoId)
            val json = postInnertube(INNERTUBE_PLAYER_URL, body, client.userAgent) ?: continue
            val parsed = parseInnertubePlayerJson(json, client.userAgent)
            if (parsed != null) return parsed
        }
        return null
    }

    private fun resolveViaSoundCloud(pageUrl: String): ResolvedStream? {
        val cleanUrl = pageUrl.trim().substringBefore('#')
        var usedCachedId = synchronized(soundCloudClientIdLock) { cachedSoundCloudClientId != null }
        var clientId = getOrDiscoverSoundCloudClientId() ?: return null

        val encodedUrl = URLEncoder.encode(cleanUrl, Charsets.UTF_8.name())
        var resolveResp = getHttp("$SOUNDCLOUD_RESOLVE_URL?url=$encodedUrl&client_id=$clientId", WEB_USER_AGENT, SOUNDCLOUD_MAX_BYTES)
        if (resolveResp == null) return null
        if (resolveResp.first == 401 || resolveResp.first == 403) {
            clearSoundCloudClientId()
            if (!usedCachedId) return null
            usedCachedId = false
            clientId = getOrDiscoverSoundCloudClientId() ?: return null
            resolveResp = getHttp("$SOUNDCLOUD_RESOLVE_URL?url=$encodedUrl&client_id=$clientId", WEB_USER_AGENT, SOUNDCLOUD_MAX_BYTES)
                ?: return null
            if (resolveResp.first == 401 || resolveResp.first == 403) {
                clearSoundCloudClientId()
                return null
            }
        }
        if (resolveResp.first !in 200..299) return null

        val transcoding = selectSoundCloudTranscoding(resolveResp.second) ?: return null
        val sep = if (transcoding.url.contains('?')) '&' else '?'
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

    private fun getOrDiscoverSoundCloudClientId(): String? {
        synchronized(soundCloudClientIdLock) {
            cachedSoundCloudClientId?.let { return it }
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
                return found
            }
        }
        return null
    }

    private fun getHttp(url: String, userAgent: String, maxBytes: Int): Pair<Int, String>? {
        val connection = runCatching { URL(url).openConnection() as HttpURLConnection }.getOrNull() ?: return null
        return try {
            connection.requestMethod = "GET"
            connection.connectTimeout = SOUNDCLOUD_CONNECT_TIMEOUT_MS
            connection.readTimeout = SOUNDCLOUD_READ_TIMEOUT_MS
            connection.instanceFollowRedirects = true
            connection.setRequestProperty("User-Agent", userAgent)
            val code = connection.responseCode
            val stream = if (code in 200..299) connection.inputStream else null
            val body = stream?.let { readCapped(it, maxBytes) }.orEmpty()
            code to body
        } catch (_: IOException) {
            null
        } finally {
            connection.disconnect()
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

    private fun postInnertube(endpoint: String, jsonBody: String, userAgent: String): String? {
        val connection = runCatching { URL(endpoint).openConnection() as HttpURLConnection }.getOrNull() ?: return null
        return try {
            connection.requestMethod = "POST"
            connection.connectTimeout = INNERTUBE_CONNECT_TIMEOUT_MS
            connection.readTimeout = INNERTUBE_READ_TIMEOUT_MS
            connection.doOutput = true
            connection.setRequestProperty("User-Agent", userAgent)
            connection.setRequestProperty("Content-Type", "application/json")
            connection.outputStream.use { it.write(jsonBody.toByteArray(Charsets.UTF_8)) }
            if (connection.responseCode !in 200..299) return null
            readCapped(connection.inputStream, INNERTUBE_MAX_BYTES)
        } catch (_: IOException) {
            null
        } finally {
            connection.disconnect()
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
                streamCache.remove(entry.stream.url)
                return null
            }
            return entry.stream
        }
    }

    private fun isPreferFallback(pageUrl: String): Boolean = synchronized(cacheLock) {
        pageUrl in preferFallbackPages
    }

    private fun consumePreferFallback(pageUrl: String): Boolean = synchronized(cacheLock) {
        preferFallbackPages.remove(pageUrl)
    }

    private fun cacheStream(pageUrl: String, stream: ResolvedStream) {
        val entry = CacheEntry(stream, System.currentTimeMillis() + CACHE_TTL_MS)
        synchronized(cacheLock) {
            pageCache[pageUrl] = entry
            streamCache[stream.url] = entry
        }
    }

    private fun buildResolvedMediaItem(item: MediaItem, resolved: ResolvedStream): MediaItem =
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
                connection.disconnect()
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
object YouTubeRequests : ResolvingDataSource.Resolver {
    private val postBody = byteArrayOf(0x78, 0)
    private val requestNumber = AtomicLong()

    override fun resolveDataSpec(dataSpec: DataSpec): DataSpec {
        val uri = dataSpec.uri
        if (uri.host?.endsWith("googlevideo.com") != true || uri.path?.startsWith("/videoplayback") != true) {
            return dataSpec
        }
        val url = uri.toString()
        val headers = dataSpec.httpRequestHeaders.toMutableMap()
        val cached = Online.streamHeadersFor(url)
        if (cached != null && cached.fromInnertube) {
            headers["User-Agent"] = cached.userAgent
            cached.referer?.let { headers["Referer"] = it }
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
