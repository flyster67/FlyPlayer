package com.flyster67.flyplayer.data

import org.json.JSONObject
import java.io.BufferedReader
import java.io.InputStreamReader
import java.net.HttpURLConnection
import java.net.URL
import java.security.SecureRandom
import java.util.concurrent.atomic.AtomicLong
import java.util.concurrent.atomic.AtomicReference
import kotlin.math.abs

const val DEFAULT_JAM_RELAY_URL = "https://ntfy.sh"
const val JAM_DRIFT_THRESHOLD_SECS = 1.5
const val JAM_CODE_PREFIX = "FPJAM-"

enum class JamRole { Idle, Host, Guest }

data class JamPayload(
    val trackUrl: String,
    val title: String,
    val artist: String,
    val source: String,
    val paused: Boolean,
    val posSecs: Double,
    val updatedAtMs: Long,
    val hostName: String,
) {
    fun toCompactJson(): String {
        val safePos = if (posSecs.isFinite()) posSecs.coerceAtLeast(0.0) else 0.0
        return JSONObject()
            .put("track_url", trackUrl)
            .put("title", title)
            .put("artist", artist)
            .put("source", source)
            .put("paused", paused)
            .put("pos_secs", safePos)
            .put("updated_at_ms", updatedAtMs.coerceAtLeast(0L))
            .put("host_name", hostName)
            .toString()
    }

    companion object {
        fun fromJson(raw: String): JamPayload? = runCatching {
            val obj = JSONObject(raw)
            val trackUrl = obj.optString("track_url").trim()
            if (trackUrl.isEmpty()) return@runCatching null
            val rawPos = obj.optDouble("pos_secs", 0.0)
            val safePos = if (rawPos.isFinite()) rawPos.coerceAtLeast(0.0) else 0.0
            JamPayload(
                trackUrl = trackUrl,
                title = obj.optString("title"),
                artist = obj.optString("artist"),
                source = obj.optString("source"),
                paused = obj.optBoolean("paused", false),
                posSecs = safePos,
                updatedAtMs = obj.optLong("updated_at_ms", 0L).coerceAtLeast(0L),
                hostName = obj.optString("host_name"),
            )
        }.getOrNull()
    }
}

sealed interface JamEvent {
    data class Connected(val code: String, val role: JamRole) : JamEvent
    data class State(val payload: JamPayload) : JamEvent
    data class Status(val message: String) : JamEvent
    data class Error(val message: String) : JamEvent
    data object Left : JamEvent
}

object Jam {
    private const val ALPHABET = "0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ"
    private const val CODE_SUFFIX_LEN = 16
    private const val MIN_SUFFIX_LEN = 8
    private const val MAX_SUFFIX_LEN = 32
    private val rng = SecureRandom()

    fun generateRoomCode(): String {
        val sb = StringBuilder(JAM_CODE_PREFIX.length + CODE_SUFFIX_LEN)
        sb.append(JAM_CODE_PREFIX)
        repeat(CODE_SUFFIX_LEN) {
            sb.append(ALPHABET[rng.nextInt(ALPHABET.length)])
        }
        return sb.toString()
    }

    fun jamTopic(code: String): String {
        val trimmed = code.trim()
        val suffix = if (trimmed.startsWith(JAM_CODE_PREFIX, ignoreCase = true)) {
            trimmed.substring(JAM_CODE_PREFIX.length)
        } else {
            trimmed
        }
        return "flyplayer-jam-${suffix.lowercase()}"
    }

    fun parseJamCode(input: String): String? {
        val trimmed = input.trim()
        if (trimmed.isEmpty()) return null

        val rawCandidate = when {
            trimmed.startsWith("flyplayer://", ignoreCase = true) -> {
                val rest = trimmed.substring("flyplayer://".length)
                val slash = rest.indexOf('/')
                if (slash < 0) return null
                val host = rest.substring(0, slash)
                if (!host.equals("jam", ignoreCase = true)) return null
                rest.substring(slash + 1)
                    .substringBefore('?')
                    .substringBefore('#')
                    .trim('/')
            }
            trimmed.startsWith("https://", ignoreCase = true) || trimmed.startsWith("http://", ignoreCase = true) -> {
                val hashIdx = trimmed.indexOf('#')
                if (hashIdx < 0) return null
                val beforeHash = trimmed.substring(0, hashIdx).substringBefore('?').trimEnd('/')
                val lowerPath = beforeHash.lowercase()
                if (!lowerPath.endsWith("/jam") && !lowerPath.endsWith("/jam.html")) return null
                trimmed.substring(hashIdx + 1).trim()
            }
            else -> trimmed
        }

        val suffix = if (rawCandidate.startsWith(JAM_CODE_PREFIX, ignoreCase = true)) {
            rawCandidate.substring(JAM_CODE_PREFIX.length)
        } else {
            rawCandidate
        }
        if (suffix.length !in MIN_SUFFIX_LEN..MAX_SUFFIX_LEN) return null
        if (!suffix.all { it in '0'..'9' || it in 'a'..'z' || it in 'A'..'Z' }) return null
        return "$JAM_CODE_PREFIX${suffix.uppercase()}"
    }

    fun jamInviteLink(code: String): String = "https://flyster67.github.io/FlyPlayer/jam#$code"

    fun normalizeRelayUrl(configured: String): String {
        val trimmed = configured.trim().trimEnd('/')
        if (trimmed.isEmpty()) return DEFAULT_JAM_RELAY_URL
        val validScheme = trimmed.startsWith("https://", ignoreCase = true) ||
            trimmed.startsWith("http://", ignoreCase = true)
        return if (validScheme) trimmed else DEFAULT_JAM_RELAY_URL
    }

    fun nowUnixMs(): Long = System.currentTimeMillis()

    fun computeTargetPosition(payload: JamPayload, nowMs: Long): Double {
        val base = if (payload.posSecs.isFinite()) payload.posSecs.coerceAtLeast(0.0) else 0.0
        if (payload.paused) return base
        val elapsedSecs = (nowMs - payload.updatedAtMs).coerceAtLeast(0L) / 1000.0
        val target = base + elapsedSecs
        return if (target.isFinite()) target.coerceAtLeast(0.0) else base
    }

    fun shouldNudgeSeek(currentPos: Double, targetPos: Double): Boolean {
        if (!currentPos.isFinite() || !targetPos.isFinite()) return false
        return abs(currentPos - targetPos) > JAM_DRIFT_THRESHOLD_SECS
    }

    fun parseNtfyEventLine(line: String): JamPayload? {
        val trimmed = line.trim()
        if (trimmed.isEmpty()) return null
        val obj = runCatching { JSONObject(trimmed) }.getOrNull() ?: return null
        val event = obj.optString("event")
        if (event != "message") return null
        val message = obj.optString("message")
        if (message.isBlank()) return null
        return JamPayload.fromJson(message)
    }
}

class JamClient {
    private val generation = AtomicLong(0L)
    private val roleRef = AtomicReference(JamRole.Idle)
    private val codeRef = AtomicReference<String?>(null)
    private val relayRef = AtomicReference(DEFAULT_JAM_RELAY_URL)
    private val callbackRef = AtomicReference<((JamEvent) -> Unit)?>(null)
    @Volatile
    private var activeConn: HttpURLConnection? = null

    fun role(): JamRole = roleRef.get()
    fun roomCode(): String? = codeRef.get()
    fun isActive(): Boolean = roleRef.get() != JamRole.Idle

    fun host(relayUrl: String, onEvent: (JamEvent) -> Unit): String {
        leave()
        val gen = generation.incrementAndGet()
        val normalizedRelay = Jam.normalizeRelayUrl(relayUrl)
        val code = Jam.generateRoomCode()
        relayRef.set(normalizedRelay)
        codeRef.set(code)
        roleRef.set(JamRole.Host)
        callbackRef.set(onEvent)
        if (generation.get() == gen) {
            onEvent(JamEvent.Connected(code, JamRole.Host))
            onEvent(JamEvent.Status("Hosting $code"))
        }
        return code
    }

    fun publish(payload: JamPayload) {
        if (roleRef.get() != JamRole.Host) return
        val code = codeRef.get() ?: return
        val gen = generation.get()
        val endpoint = "${relayRef.get()}/${Jam.jamTopic(code)}"
        val bodyBytes = payload.toCompactJson().toByteArray(Charsets.UTF_8)
        val cb = callbackRef.get()

        Thread({
            if (generation.get() != gen) return@Thread
            val conn = runCatching { URL(endpoint).openConnection() as HttpURLConnection }.getOrNull()
                ?: return@Thread
            try {
                conn.requestMethod = "POST"
                conn.connectTimeout = HTTP_TIMEOUT_MS
                conn.readTimeout = HTTP_TIMEOUT_MS
                conn.doOutput = true
                conn.setRequestProperty("Content-Type", "application/json")
                conn.outputStream.use { it.write(bodyBytes) }
                val status = conn.responseCode
                if (generation.get() == gen && status !in 200..299) {
                    cb?.invoke(JamEvent.Error("Relay HTTP $status"))
                }
            } catch (e: Exception) {
                if (generation.get() == gen) {
                    cb?.invoke(JamEvent.Error(e.message ?: "Publish failed"))
                }
            } finally {
                runCatching { conn.disconnect() }
            }
        }, "flyplayer-jam-publish").apply {
            isDaemon = true
            start()
        }
    }

    fun join(input: String, relayUrl: String, onEvent: (JamEvent) -> Unit): Result<String> {
        val code = Jam.parseJamCode(input)
            ?: return Result.failure(IllegalArgumentException("Invalid Jam code or link"))
        leave()
        val gen = generation.incrementAndGet()
        val normalizedRelay = Jam.normalizeRelayUrl(relayUrl)
        val streamUrl = "$normalizedRelay/${Jam.jamTopic(code)}/json?since=1"

        relayRef.set(normalizedRelay)
        codeRef.set(code)
        roleRef.set(JamRole.Guest)
        callbackRef.set(onEvent)
        onEvent(JamEvent.Connected(code, JamRole.Guest))
        onEvent(JamEvent.Status("Connecting to $code..."))

        Thread({
            var backoffMs = INITIAL_BACKOFF_MS
            while (generation.get() == gen) {
                var conn: HttpURLConnection? = null
                try {
                    conn = (URL(streamUrl).openConnection() as HttpURLConnection).apply {
                        requestMethod = "GET"
                        connectTimeout = HTTP_TIMEOUT_MS
                        readTimeout = STREAM_READ_TIMEOUT_MS
                        setRequestProperty("Accept", "application/x-ndjson, application/json")
                    }
                    activeConn = conn
                    if (generation.get() != gen) break
                    val status = conn.responseCode
                    if (status !in 200..299) {
                        if (generation.get() == gen) {
                            onEvent(JamEvent.Status("Relay HTTP $status, retrying..."))
                        }
                    } else {
                        backoffMs = INITIAL_BACKOFF_MS
                        if (generation.get() == gen) {
                            onEvent(JamEvent.Status("Joined $code"))
                        }
                        BufferedReader(InputStreamReader(conn.inputStream, Charsets.UTF_8)).use { reader ->
                            while (generation.get() == gen) {
                                val line = reader.readLine() ?: break
                                val payload = Jam.parseNtfyEventLine(line)
                                if (payload != null && generation.get() == gen) {
                                    onEvent(JamEvent.State(payload))
                                }
                            }
                        }
                    }
                } catch (e: Exception) {
                    if (generation.get() == gen) {
                        onEvent(JamEvent.Status("Reconnecting (${e.message ?: "disconnected"})..."))
                    }
                } finally {
                    if (activeConn === conn) activeConn = null
                    runCatching { conn?.disconnect() }
                }
                if (generation.get() != gen) break
                try {
                    Thread.sleep(backoffMs)
                } catch (_: InterruptedException) {
                    break
                }
                backoffMs = (backoffMs * 2).coerceAtMost(MAX_BACKOFF_MS)
            }
        }, "flyplayer-jam-guest").apply {
            isDaemon = true
            start()
        }

        return Result.success(code)
    }

    fun leave() {
        val wasActive = roleRef.getAndSet(JamRole.Idle) != JamRole.Idle
        generation.incrementAndGet()
        codeRef.set(null)
        val cb = callbackRef.getAndSet(null)
        val conn = activeConn
        activeConn = null
        if (conn != null) {
            Thread({ runCatching { conn.disconnect() } }, "flyplayer-jam-close").apply {
                isDaemon = true
                start()
            }
        }
        if (wasActive) {
            cb?.invoke(JamEvent.Left)
        }
    }

    companion object {
        private const val HTTP_TIMEOUT_MS = 5_000
        private const val STREAM_READ_TIMEOUT_MS = 75_000
        private const val INITIAL_BACKOFF_MS = 1_000L
        private const val MAX_BACKOFF_MS = 5_000L
    }
}
