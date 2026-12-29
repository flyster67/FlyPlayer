package com.flyster67.flyplayer.playback

import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import androidx.media3.common.Player
import com.flyster67.flyplayer.ui.SLEEP_FADE_MS
import com.flyster67.flyplayer.ui.SLEEP_FADE_STEPS
import com.flyster67.flyplayer.ui.SleepTimerOption
import com.flyster67.flyplayer.ui.computeSleepFadeVolume
import kotlinx.coroutines.flow.MutableStateFlow

internal data class SleepState(
    val option: SleepTimerOption = SleepTimerOption.Off,
    val remainingSec: Int = 0,
    val deadline: Long? = null,
    val expirations: Long = 0,
    val expired: Boolean = false,
) {
    fun blocksRadio(now: Long) = expired || option == SleepTimerOption.EndOfTrack ||
        (deadline != null && now >= deadline)
}

/** Main looper only. PlaybackService and the controller run in the same process. */
internal class SleepTimer(private val player: Player, private val state: MutableStateFlow<SleepState>) : Runnable {
    private val handler = Handler(Looper.getMainLooper())
    private var baseVolume: Float? = null
    private var uiVolume = 1f

    fun set(option: SleepTimerOption, expired: Boolean = false) {
        handler.removeCallbacks(this)
        val duration = option.durationMs?.takeIf { it > 0 }
        state.value = SleepState(option, deadline = duration?.plus(SystemClock.elapsedRealtime()),
            expirations = state.value.expirations + if (expired) 1 else 0, expired = expired)
        if (expired) player.pause()
        baseVolume?.let { player.volume = perceptualVolumeGain(it) }
        baseVolume = null
        if (duration != null) run()
    }

    fun onTrackEnd() {
        if (state.value.option == SleepTimerOption.EndOfTrack) set(SleepTimerOption.Off, expired = true)
    }

    fun onPlayWhenReadyChanged(ready: Boolean) {
        if (ready && state.value.expired) state.value = state.value.copy(expired = false)
        if (!ready && baseVolume != null && !state.value.expired) set(SleepTimerOption.Off)
    }

    fun changeVolume(uiVolume: Float) {
        this.uiVolume = if (uiVolume.isFinite()) uiVolume.coerceIn(0f, 1f) else 0f
        if (baseVolume != null) baseVolume = this.uiVolume else player.volume = perceptualVolumeGain(this.uiVolume)
    }

    override fun run() {
        val deadline = state.value.deadline ?: return
        val remaining = deadline - SystemClock.elapsedRealtime()
        if (remaining <= 0) {
            set(SleepTimerOption.Off, expired = true)
            return
        }
        state.value = state.value.copy(remainingSec = ((remaining + 999) / 1000).toInt())
        if (remaining <= SLEEP_FADE_MS) {
            val base = baseVolume ?: uiVolume.also { baseVolume = it }
            val interval = SLEEP_FADE_MS / SLEEP_FADE_STEPS
            player.volume = perceptualVolumeGain(computeSleepFadeVolume(base, ((SLEEP_FADE_MS - remaining) / interval).toInt(), SLEEP_FADE_STEPS))
            handler.postDelayed(this, minOf(interval, remaining))
        } else {
            handler.postDelayed(this, minOf(1_000L, remaining - SLEEP_FADE_MS))
        }
    }
}
