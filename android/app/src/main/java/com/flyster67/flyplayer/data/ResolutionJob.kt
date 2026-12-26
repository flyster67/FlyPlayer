package com.flyster67.flyplayer.data

import java.io.InterruptedIOException
import java.net.HttpURLConnection
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicReference

/** One synchronous resolution, including any requests issued by NewPipe's shared downloader. */
internal class ResolutionJob {
    private val cancelled = AtomicBoolean()
    private val connection = AtomicReference<HttpURLConnection?>()

    fun cancel() {
        cancelled.set(true)
        connection.getAndSet(null)?.disconnect()
    }

    fun <T> run(block: () -> T): T {
        current.set(this)
        return try {
            ensureActive()
            block()
        } finally {
            current.remove()
        }
    }

    private fun ensureActive() {
        if (cancelled.get() || Thread.currentThread().isInterrupted) throw InterruptedIOException("Resolution cancelled")
    }

    companion object {
        private val current = ThreadLocal<ResolutionJob>()

        fun attach(http: HttpURLConnection) {
            val job = current.get() ?: return
            job.connection.set(http)
            job.ensureActive()
        }

        fun detach(http: HttpURLConnection) {
            current.get()?.connection?.compareAndSet(http, null)
            http.disconnect()
        }
    }
}
