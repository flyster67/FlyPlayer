package com.flyster67.flyplayer.ui

import android.util.Log
import androidx.camera.core.CameraSelector
import androidx.camera.core.ImageAnalysis
import androidx.camera.core.Preview
import androidx.camera.lifecycle.ProcessCameraProvider
import androidx.camera.view.PreviewView
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.compose.ui.viewinterop.AndroidView
import androidx.core.content.ContextCompat
import androidx.lifecycle.compose.LocalLifecycleOwner
import com.flyster67.flyplayer.data.QrCodec
import java.util.concurrent.Executors
import java.util.concurrent.atomic.AtomicBoolean

@Composable
fun QrScannerModal(onScanned: (String) -> Unit, onClose: () -> Unit) {
    val context = LocalContext.current
    val lifecycleOwner = LocalLifecycleOwner.current
    val currentOnScanned by rememberUpdatedState(onScanned)
    val scanned = remember { AtomicBoolean(false) }
    val previewView = remember(context) {
        PreviewView(context).apply { implementationMode = PreviewView.ImplementationMode.COMPATIBLE }
    }

    DisposableEffect(previewView, lifecycleOwner) {
        val executor = Executors.newSingleThreadExecutor()
        val mainExecutor = ContextCompat.getMainExecutor(context)
        var disposed = false
        var yuvBuffer: ByteArray? = null
        var cameraProvider: ProcessCameraProvider? = null
        val preview = Preview.Builder().build().apply { setSurfaceProvider(previewView.surfaceProvider) }
        val analysis = ImageAnalysis.Builder()
            .setBackpressureStrategy(ImageAnalysis.STRATEGY_KEEP_ONLY_LATEST)
            .build()
        analysis.setAnalyzer(executor) { image ->
            try {
                if (!scanned.get()) {
                    val plane = image.planes[0]
                    val buffer = plane.buffer
                    val needed = image.width * image.height
                    val yuv = yuvBuffer?.takeIf { it.size == needed } ?: ByteArray(needed).also { yuvBuffer = it }
                    if (plane.rowStride == image.width) {
                        buffer.get(yuv)
                    } else {
                        val start = buffer.position()
                        for (row in 0 until image.height) {
                            buffer.position(start + row * plane.rowStride)
                            buffer.get(yuv, row * image.width, image.width)
                        }
                    }
                    val text = QrCodec.decodeQrFromYuv(yuv, image.width, image.height)
                    if (text != null) {
                        mainExecutor.execute {
                            if (!disposed && scanned.compareAndSet(false, true)) currentOnScanned(text)
                        }
                    }
                }
            } finally {
                image.close()
            }
        }
        val providerFuture = ProcessCameraProvider.getInstance(context)
        providerFuture.addListener({
            if (!disposed) {
                runCatching {
                    cameraProvider = providerFuture.get()
                    cameraProvider?.bindToLifecycle(lifecycleOwner, CameraSelector.DEFAULT_BACK_CAMERA, preview, analysis)
                }.onFailure { Log.w("QrScannerModal", "Unable to start camera", it) }
            }
        }, mainExecutor)
        onDispose {
            disposed = true
            analysis.clearAnalyzer()
            cameraProvider?.unbind(preview, analysis)
            executor.shutdown()
        }
    }

    GlassModal(onDismiss = onClose, maxWidth = 360.dp) {
        ModalTitle("Scan QR Code")
        AndroidView(
            factory = { previewView },
            modifier = Modifier.fillMaxWidth().height(260.dp).clip(RoundedCornerShape(12.dp)),
        )
        Text("Point camera at a FlyPlayer QR code", color = Fly.Border.a(0.66f), fontSize = 12.sp)
        GlassButton(onClick = onClose, modifier = Modifier.fillMaxWidth().height(30.dp)) {
            GlassText("Cancel")
        }
    }
}
