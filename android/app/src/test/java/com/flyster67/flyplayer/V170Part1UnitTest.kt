package com.flyster67.flyplayer

import com.flyster67.flyplayer.data.UiSettings
import com.flyster67.flyplayer.data.UiSettingsStore
import com.flyster67.flyplayer.playback.AUTO_SLEEP_DELAY_MS
import com.flyster67.flyplayer.playback.EQ_BAND_FREQS_HZ
import com.flyster67.flyplayer.playback.EqConfig
import com.flyster67.flyplayer.playback.EqPreset
import com.flyster67.flyplayer.playback.LightSleepController
import com.flyster67.flyplayer.playback.SleepSnapshot
import com.flyster67.flyplayer.playback.perceptualVolumeGain
import org.junit.Assert.*
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config
import kotlin.math.log10
import kotlin.math.sqrt
import androidx.media3.common.Player
import androidx.media3.common.C
import androidx.media3.common.audio.AudioProcessor
import com.flyster67.flyplayer.playback.VolumeRamp
import com.flyster67.flyplayer.playback.wheelVolume
import java.nio.ByteBuffer
import java.nio.ByteOrder

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [28], manifest = Config.NONE)
class V170Part1UnitTest {
    @get:Rule val folder = TemporaryFolder()

    private class IdleHarness {
        var now = 0L
        var deadline = 0L
        var task: Runnable? = null
        var scheduled = 0
        var decodersReleased = false
        var effectsReleased = false
        var captures = 0
        val snapshot = SleepSnapshot("exact-track", 7, 123_456L)
        val controller = LightSleepController(
            schedule = { delay, runnable -> deadline = now + delay; task = runnable; scheduled++ },
            cancel = { task = null },
            capture = { captures++; snapshot },
            onEnterSleep = { decodersReleased = true; effectsReleased = true },
        )
        fun advance(millis: Long) {
            now += millis
            if (task != null && now >= deadline) {
                val fired = task
                task = null
                fired?.run()
            }
        }
        fun pause() = controller.onPlaybackStateChanged(false, false)
    }

    @Test fun pcmRampIsTwelveMillisecondsAcrossBuffersAndBothChannels() {
        for (rate in listOf(48000, 44100)) {
            val ramp = VolumeRamp()
            ramp.configure(AudioProcessor.AudioFormat(rate, 2, C.ENCODING_PCM_16BIT))
            ramp.flush()
            ramp.target = 0f
            val frames = Math.round(rate * 0.012f)
            var frame = 0
            for (count in listOf(100, frames - 99)) {
                val buffer = ByteBuffer.allocateDirect(count * 4).order(ByteOrder.nativeOrder())
                repeat(count) { buffer.putShort(30000).putShort(-30000) }
                buffer.flip()
                ramp.queueInput(buffer)
                val out = ramp.output
                repeat(count) {
                    val expected = (30000.0 * (1.0 - (++frame).toDouble() / frames)).coerceAtLeast(0.0)
                    assertEquals(expected, out.short.toDouble(), 1.0)
                    assertEquals(-expected, out.short.toDouble(), 1.0)
                }
                assertFalse(out.hasRemaining())
            }
        }
    }

    @Test fun wheelStepsAndEqEditsEnableDisabledControls() {
        assertEquals(0.51f, wheelVolume(0.5f, -5f), 0f)
        assertEquals(0.49f, wheelVolume(0.5f, 0.1f), 0f)
        assertEquals(1f, wheelVolume(1f, -1f), 0f)
        assertEquals(0f, wheelVolume(0f, 1f), 0f)
        assertEquals(0.42f, wheelVolume(0.42f, 0f), 0f)
        assertTrue(EqConfig().select(EqPreset.Rock).isActive())
        assertTrue(EqConfig().adjustBand(3, 1f).isActive())
    }

    @Test fun noOpSeekRearmsAndTerminalPlayIntentDoesNotBlockSleep() {
        for (state in listOf(Player.STATE_IDLE, Player.STATE_ENDED, Player.STATE_READY)) {
            val h = IdleHarness()
            h.pause()
            val stale = h.task!!
            h.controller.onUserActionWake()
            h.controller.observe(state, false, state != Player.STATE_READY)
            stale.run()
            assertFalse(h.controller.isSleeping)
            h.advance(AUTO_SLEEP_DELAY_MS)
            assertTrue(h.controller.isSleeping)
        }
    }

    @Test fun perceptualCurveHasUniformHalfDbSteps() {
        assertEquals(0f, perceptualVolumeGain(0f), 0f)
        assertEquals(1f, perceptualVolumeGain(1f), 0f)
        for (percent in 1..100) {
            val gain = perceptualVolumeGain(percent / 100f)
            assertTrue(gain > perceptualVolumeGain((percent - 1) / 100f))
            assertEquals((percent - 100) * 0.5, 20.0 * log10(gain.toDouble()), 0.0001)
            if (percent > 1) {
                val previous = perceptualVolumeGain((percent - 1) / 100f)
                assertEquals(0.5, 20.0 * log10(gain.toDouble() / previous), 0.0001)
            }
        }
    }

    @Test fun perceptualCurveSanitizesInvalidAndOutOfRangeInputs() {
        listOf(Float.NaN, Float.NEGATIVE_INFINITY, Float.POSITIVE_INFINITY, -10f, -Float.MAX_VALUE).forEach {
            assertEquals(0f, perceptualVolumeGain(it), 0f)
        }
        assertEquals(1f, perceptualVolumeGain(1.01f), 0f)
        assertEquals(1f, perceptualVolumeGain(Float.MAX_VALUE), 0f)
    }

    @Test fun idleSleepIsSingleShotAndReleasesEffectsAndBuffersAtSixtySeconds() {
        val harness = IdleHarness()
        harness.pause()
        harness.advance(AUTO_SLEEP_DELAY_MS - 1)
        repeat(3) { harness.pause() }
        assertEquals(1, harness.scheduled)
        assertFalse(harness.controller.isSleeping)
        assertFalse(harness.effectsReleased)
        assertFalse(harness.decodersReleased)
        harness.advance(1)
        assertTrue(harness.controller.isSleeping)
        assertTrue(harness.effectsReleased)
        assertTrue(harness.decodersReleased)
        assertFalse(harness.controller.pendingSleep)
        harness.pause()
        harness.advance(AUTO_SLEEP_DELAY_MS)
        assertEquals(1, harness.captures)
    }

    @Test fun resumeAndBufferingCancelPendingSleepIncludingStaleCallbacks() {
        listOf(true to false, false to true, true to true).forEach { (playing, ready) ->
            val harness = IdleHarness()
            harness.pause()
            val stale = harness.task!!
            harness.advance(59_999)
            harness.controller.onPlaybackStateChanged(playing, ready)
            harness.advance(60_000)
            stale.run()
            assertFalse(harness.controller.pendingSleep)
            assertFalse(harness.controller.isSleeping)
            assertEquals(0, harness.captures)
        }
    }

    @Test fun wakeReturnsExactMediaIndexIdAndPositionOnce() {
        val harness = IdleHarness()
        harness.pause()
        harness.advance(60_000)
        assertEquals(harness.snapshot.mediaId, harness.controller.savedMediaId)
        assertEquals(harness.snapshot.mediaIndex, harness.controller.savedMediaIndex)
        assertEquals(harness.snapshot.positionMs, harness.controller.savedPositionMs)
        assertEquals(harness.snapshot, harness.controller.onUserActionWake())
        assertFalse(harness.controller.isSleeping)
        assertFalse(harness.controller.pendingSleep)
        assertNull(harness.controller.onUserActionWake())
    }

    @Test fun jamSuppressesAndCancelsSleepThenRearmsWhenLeaving() {
        val harness = IdleHarness()
        harness.pause()
        val stale = harness.task!!
        harness.controller.onJamActiveChanged(true)
        stale.run()
        harness.pause()
        harness.advance(120_000)
        assertFalse(harness.controller.isSleeping)
        assertFalse(harness.controller.pendingSleep)
        harness.controller.onJamActiveChanged(false)
        assertTrue(harness.controller.pendingSleep)
        harness.advance(60_000)
        assertTrue(harness.controller.isSleeping)
    }

    @Test fun disabledAutoSleepCancelsAndSuppressesUntilEnabled() {
        val harness = IdleHarness()
        harness.pause()
        val stale = harness.task!!
        harness.controller.onEnabledChanged(false)
        stale.run()
        harness.pause()
        harness.advance(120_000)
        assertFalse(harness.controller.isSleeping)
        assertFalse(harness.controller.pendingSleep)
        harness.controller.onEnabledChanged(true)
        harness.advance(60_000)
        assertTrue(harness.controller.isSleeping)
    }

    @Test fun destroyAndUserActionsCancelIdleTimer() {
        val harness = IdleHarness()
        harness.pause()
        assertNull(harness.controller.onUserActionWake())
        harness.advance(60_000)
        assertFalse(harness.controller.isSleeping)
        harness.pause()
        val stale = harness.task!!
        harness.controller.destroy()
        stale.run()
        harness.pause()
        harness.controller.onEnabledChanged(true)
        assertFalse(harness.controller.pendingSleep)
        assertFalse(harness.controller.isSleeping)
    }

    @Test fun eqBypassesFlatAndDisabledAndSeparatesEffectNeeds() {
        listOf(EqConfig(), EqConfig(enabled = true), EqConfig(bands = EqPreset.Rock.bands,
            bassBoostEnabled = true, bassBoostAmount = 70)).forEach {
            assertFalse(it.isActive())
            assertFalse(it.needsEqualizerEffect())
            assertFalse(it.needsBassBoostEffect())
        }
        val bassOnly = EqConfig(enabled = true, bassBoostEnabled = true, bassBoostAmount = 50)
        assertTrue(bassOnly.isActive())
        assertFalse(bassOnly.needsEqualizerEffect())
        assertTrue(bassOnly.needsBassBoostEffect())
        val bandsOnly = EqConfig(enabled = true, bands = EqPreset.Rock.bands)
        assertTrue(bandsOnly.needsEqualizerEffect())
        assertFalse(bandsOnly.needsBassBoostEffect())
        assertFalse(EqConfig(enabled = true, bands = List(5) { 0.00001f }).isActive())
    }

    @Test fun eqPresetsAndHeadroomMatchSpecifications() {
        assertArrayEquals(intArrayOf(60, 230, 910, 3600, 14000), EQ_BAND_FREQS_HZ)
        assertEquals(listOf("Flat", "Bass Boost", "Vocal", "Rock", "Acoustic", "Late Night"), EqPreset.entries.map { it.label })
        val expected = listOf(
            listOf(0f, 0f, 0f, 0f, 0f), listOf(6f, 4f, 0f, 0f, 1f),
            listOf(-2f, 0f, 4f, 3f, 1f), listOf(4f, 2f, -1f, 3f, 4f),
            listOf(3f, 2f, 1f, 2f, 3f), listOf(-4f, -1f, 2f, 1f, -3f),
        )
        EqPreset.entries.forEachIndexed { index, preset ->
            assertEquals(expected[index], preset.bands)
            assertEquals(-maxOf(0f, preset.bands.max()), EqConfig(bands = preset.bands).preampHeadroomDb(), 0f)
        }
        assertEquals(0f, EqConfig(bands = List(5) { -4f }).preampHeadroomDb(), 0f)
    }

    @Test fun eqClampsPadsAndMapsDeviceBandsInLogFrequencyWithHeadroom() {
        val malformed = EqConfig(bands = listOf(Float.NaN, -99f, 99f), bassBoostAmount = 101).clamped()
        assertEquals(listOf(0f, -12f, 12f, 0f, 0f), malformed.bands)
        assertEquals(100, malformed.bassBoostAmount)
        assertEquals(0, malformed.copy(bassBoostAmount = -1).clamped().bassBoostAmount)
        val config = EqConfig(enabled = true, bands = listOf(6f, 0f, -12f, 3f, 6f))
        assertArrayEquals(shortArrayOf(0, -600, -1200, -300, 0), config.mapToDeviceBands(EQ_BAND_FREQS_HZ, -1200, 1200))
        assertArrayEquals(shortArrayOf(0, 0), config.mapToDeviceBands(intArrayOf(0, 99_999), -1200, 1200))
        val midpoint = sqrt(60.0 * 230.0).toInt()
        assertEquals(-300.0, config.mapToDeviceBands(intArrayOf(midpoint), -1200, 1200)[0].toDouble(), 3.0)
        assertArrayEquals(shortArrayOf(-500), config.mapToDeviceBands(intArrayOf(910), -500, 500))
        assertEquals(0, config.mapToDeviceBands(intArrayOf(), -500, 500).size)
    }

    @Test fun settingsRoundTripAllAudioFieldsAndLoadLegacyDefaults() {
        val file = folder.newFile("settings.json")
        file.writeText("{}")
        val store = UiSettingsStore(file)
        assertTrue(store.load().autoSleep)
        assertEquals(EqConfig(), store.load().toEqConfig())
        val custom = UiSettings(autoSleep = false, eqEnabled = true, eqPreset = "Custom",
            eqBands = listOf(-12f, 2.25f, -1.5f, 12f, 0.5f), bassBoostEnabled = true, bassBoostAmount = 73)
        assertTrue(store.save(custom).isSuccess)
        assertEquals(custom, store.load())
        assertTrue(store.save(custom.copy(autoSleep = true)).isSuccess)
        assertEquals(custom.copy(autoSleep = true), store.load())
    }
}
