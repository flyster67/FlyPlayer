package com.flyster67.flyplayer.data

import android.graphics.Bitmap
import com.google.zxing.BarcodeFormat
import com.google.zxing.BinaryBitmap
import com.google.zxing.EncodeHintType
import com.google.zxing.PlanarYUVLuminanceSource
import com.google.zxing.RGBLuminanceSource
import com.google.zxing.common.HybridBinarizer
import com.google.zxing.qrcode.QRCodeReader
import com.google.zxing.qrcode.QRCodeWriter
import com.google.zxing.qrcode.decoder.ErrorCorrectionLevel

object QrCodec {
    const val MAX_QR_CHARS = 1500

    fun encodeQrMatrix(text: String, size: Int = 256): Pair<Int, BooleanArray>? {
        if (text.isEmpty() || text.length > MAX_QR_CHARS) return null
        return try {
            val matrix = QRCodeWriter().encode(
                text, BarcodeFormat.QR_CODE, size, size,
                mapOf(EncodeHintType.ERROR_CORRECTION to ErrorCorrectionLevel.L, EncodeHintType.MARGIN to 2),
            )
            matrix.width to BooleanArray(matrix.width * matrix.height) { i ->
                matrix.get(i % matrix.width, i / matrix.width)
            }
        } catch (_: Exception) {
            null
        }
    }

    fun encodeQrBitmap(text: String, sizePx: Int = 512): Bitmap? {
        val (w, matrix) = encodeQrMatrix(text, sizePx) ?: return null
        val pixels = IntArray(matrix.size) { if (matrix[it]) 0xFF000000.toInt() else 0xFFFFFFFF.toInt() }
        return Bitmap.createBitmap(w, w, Bitmap.Config.ARGB_8888).apply {
            setPixels(pixels, 0, w, 0, 0, w, w)
        }
    }

    fun decodeQrFromYuv(yuv: ByteArray, width: Int, height: Int): String? = try {
        val source = PlanarYUVLuminanceSource(yuv, width, height, 0, 0, width, height, false)
        QRCodeReader().decode(BinaryBitmap(HybridBinarizer(source))).text
    } catch (_: Exception) {
        null
    }

    fun decodeQrFromRgb(pixels: IntArray, width: Int, height: Int): String? = try {
        val source = RGBLuminanceSource(width, height, pixels)
        QRCodeReader().decode(BinaryBitmap(HybridBinarizer(source))).text
    } catch (_: Exception) {
        null
    }
}
