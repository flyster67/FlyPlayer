package com.flyster67.flyplayer

import com.flyster67.flyplayer.data.QrCodec
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class QrCodecTest {
    @Test
    fun roundTripAndInvalidInputs() {
        val text = "GP1:FlyPlayer playlist"
        val (width, matrix) = QrCodec.encodeQrMatrix(text)!!
        assertEquals(256, width)
        assertEquals(width * width, matrix.size)
        val pixels = IntArray(matrix.size) { if (matrix[it]) 0xFF000000.toInt() else 0xFFFFFFFF.toInt() }
        val yuv = ByteArray(matrix.size) { if (matrix[it]) 0 else 255.toByte() }
        assertEquals(text, QrCodec.decodeQrFromRgb(pixels, width, width))
        assertEquals(text, QrCodec.decodeQrFromYuv(yuv, width, width))

        assertNull(QrCodec.encodeQrMatrix(""))
        assertNull(QrCodec.encodeQrMatrix("a".repeat(QrCodec.MAX_QR_CHARS + 1)))
        assertNull(QrCodec.encodeQrMatrix(text, -1))
        val longest = "a".repeat(QrCodec.MAX_QR_CHARS)
        val (largeWidth, largeMatrix) = QrCodec.encodeQrMatrix(longest, 512)!!
        val largePixels = IntArray(largeMatrix.size) { if (largeMatrix[it]) 0xFF000000.toInt() else 0xFFFFFFFF.toInt() }
        assertEquals(longest, QrCodec.decodeQrFromRgb(largePixels, largeWidth, largeWidth))

        assertNull(QrCodec.decodeQrFromRgb(IntArray(width * width) { 0xFFFFFFFF.toInt() }, width, width))
        assertNull(QrCodec.decodeQrFromYuv(ByteArray(width * width) { 255.toByte() }, width, width))
        assertNull(QrCodec.decodeQrFromRgb(intArrayOf(), width, width))
        assertNull(QrCodec.decodeQrFromYuv(byteArrayOf(), width, width))
    }
}
