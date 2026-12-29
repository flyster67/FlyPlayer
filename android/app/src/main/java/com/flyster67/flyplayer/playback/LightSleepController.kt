package com.flyster67.flyplayer.playback

const val AUTO_SLEEP_DELAY_MS = 60_000L

data class SleepSnapshot(val mediaId: String?, val mediaIndex: Int, val positionMs: Long)

class LightSleepController(
    private val schedule: (Long, Runnable) -> Unit,
    private val cancel: () -> Unit,
    private val capture: () -> SleepSnapshot,
    private val onEnterSleep: () -> Unit,
) {
    var enabled = true
        private set
    var jamActive = false
        private set
    var isSleeping = false
        private set
    var savedMediaId: String? = null
        private set
    var savedMediaIndex = -1
        private set
    var savedPositionMs = 0L
        private set
    var pendingSleep = false
        private set
    private var playingOrBuffering = false
    private var ready = false
    private var generation = 0L
    private var destroyed = false

    private fun cancelPending() {
        generation++
        pendingSleep = false
        cancel()
    }

    private fun arm() {
        if (destroyed || !enabled || jamActive || isSleeping || playingOrBuffering || ready || pendingSleep) return
        pendingSleep = true
        val token = ++generation
        schedule(AUTO_SLEEP_DELAY_MS, Runnable {
            if (token != generation || !pendingSleep) return@Runnable
            pendingSleep = false
            if (!enabled || jamActive || playingOrBuffering || ready || isSleeping) return@Runnable
            val snapshot = capture()
            savedMediaId = snapshot.mediaId
            savedMediaIndex = snapshot.mediaIndex
            savedPositionMs = snapshot.positionMs
            isSleeping = true
            onEnterSleep()
        })
    }

    fun onPlaybackStateChanged(isPlayingOrBuffering: Boolean, playWhenReady: Boolean) {
        playingOrBuffering = isPlayingOrBuffering
        ready = playWhenReady
        if (ready || playingOrBuffering) {
            cancelPending()
            isSleeping = false
        } else arm()
    }

    fun onJamActiveChanged(active: Boolean) {
        jamActive = active
        if (active) cancelPending() else arm()
    }

    fun onEnabledChanged(enabled: Boolean) {
        this.enabled = enabled
        if (!enabled) cancelPending() else arm()
    }

    fun onUserActionWake(): SleepSnapshot? {
        cancelPending()
        if (!isSleeping) return null
        isSleeping = false
        return SleepSnapshot(savedMediaId, savedMediaIndex, savedPositionMs)
    }

    fun destroy() {
        destroyed = true
        cancelPending()
    }
}
