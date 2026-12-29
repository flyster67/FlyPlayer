package com.flyster67.flyplayer.playback

import kotlin.math.abs
import kotlin.math.ln
import kotlin.math.pow
import kotlin.math.roundToInt

fun perceptualVolumeGain(v: Float): Float =
    if (!v.isFinite() || v <= 0f) 0f else 10.0.pow((v.coerceIn(0f, 1f).toDouble() - 1.0) * 2.5).toFloat()

val EQ_BAND_FREQS_HZ = intArrayOf(60, 230, 910, 3600, 14000)
const val EQ_MIN_DB = -12f
const val EQ_MAX_DB = 12f

enum class EqPreset(val label: String, val bands: List<Float>) {
    Flat("Flat", listOf(0f, 0f, 0f, 0f, 0f)),
    BassBoost("Bass Boost", listOf(6f, 4f, 0f, 0f, 1f)),
    Vocal("Vocal", listOf(-2f, 0f, 4f, 3f, 1f)),
    Rock("Rock", listOf(4f, 2f, -1f, 3f, 4f)),
    Acoustic("Acoustic", listOf(3f, 2f, 1f, 2f, 3f)),
    LateNight("Late Night", listOf(-4f, -1f, 2f, 1f, -3f)),
}

data class EqConfig(
    val enabled: Boolean = false,
    val preset: String = "Flat",
    val bands: List<Float> = listOf(0f, 0f, 0f, 0f, 0f),
    val bassBoostEnabled: Boolean = false,
    val bassBoostAmount: Int = 0,
) {
    fun clamped() = copy(
        bands = List(5) { index -> (bands.getOrNull(index) ?: 0f).let { if (it.isFinite()) it.coerceIn(EQ_MIN_DB, EQ_MAX_DB) else 0f } },
        bassBoostAmount = bassBoostAmount.coerceIn(0, 100),
    )
    fun isFlat() = bands.all { abs(it) < 1e-4f } && (!bassBoostEnabled || bassBoostAmount <= 0)
    fun isActive() = enabled && !isFlat()
    fun needsEqualizerEffect() = enabled && bands.any { abs(it) >= 1e-4f }
    fun needsBassBoostEffect() = enabled && bassBoostEnabled && bassBoostAmount > 0
    fun preampHeadroomDb() = -maxOf(0f, bands.maxOrNull() ?: 0f)

    fun mapToDeviceBands(deviceCenterFreqsHz: IntArray, minMb: Short, maxMb: Short): ShortArray {
        val config = clamped()
        return ShortArray(deviceCenterFreqsHz.size) { index ->
            val frequency = deviceCenterFreqsHz[index].coerceAtLeast(1)
            val upper = EQ_BAND_FREQS_HZ.indexOfFirst { it >= frequency }
            val gain = when {
                upper == 0 -> config.bands.first()
                upper < 0 -> config.bands.last()
                else -> {
                    val lowerHz = EQ_BAND_FREQS_HZ[upper - 1].toDouble()
                    val fraction = (ln(frequency / lowerHz) / ln(EQ_BAND_FREQS_HZ[upper] / lowerHz)).toFloat()
                    config.bands[upper - 1] + fraction * (config.bands[upper] - config.bands[upper - 1])
                }
            }
            ((gain + config.preampHeadroomDb()) * 100).roundToInt().coerceIn(minMb.toInt(), maxMb.toInt()).toShort()
        }
    }
}
