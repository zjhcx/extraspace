package io.github.tymonoman.extraspace

import android.annotation.SuppressLint
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.util.Log
import android.view.MotionEvent
import android.view.SurfaceHolder
import android.view.SurfaceView
import android.view.View
import android.view.WindowManager
import android.widget.TextView
import androidx.activity.ComponentActivity
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat
import androidx.core.view.WindowInsetsControllerCompat

/**
 * The screen the tablet actually shows: a full-bleed [SurfaceView] fed by
 * [VideoDecoder], with touches forwarded back to the host.
 */
class MirrorActivity : ComponentActivity(), ConnectionManager.Callbacks {

    private lateinit var surfaceView: SurfaceView
    private lateinit var statusView: TextView
    @Volatile private var decoder: VideoDecoder? = null
    private var connection: ConnectionManager? = null
    private var camera: CameraSource? = null
    private val main = Handler(Looper.getMainLooper())

    /** Dimensions of the incoming stream; touches are mapped into this space. */
    @Volatile private var streamWidth = 0
    @Volatile private var streamHeight = 0

    private val statsTicker = object : Runnable {
        override fun run() {
            decoder?.let { d ->
                connection?.sendStats(
                    d.queueDepth,
                    d.framesDecoded.get(),
                    d.framesDropped.get(),
                    d.lastFramePtsUs.get(),
                    d.renderedAtUs.get(),
                )
            }
            main.postDelayed(this, STATS_INTERVAL_MS)
        }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        DeviceInfo.load(this)

        window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        goFullscreen()

        setContentView(R.layout.activity_mirror)
        surfaceView = findViewById(R.id.surface)
        statusView = findViewById(R.id.status)

        // Start listening on all three sockets immediately so the host never hits
        // closed abstract sockets while SurfaceFlinger is still creating the Surface.
        startConnection()

        surfaceView.holder.addCallback(object : SurfaceHolder.Callback {
            override fun surfaceCreated(holder: SurfaceHolder) {
                val d = VideoDecoder(holder.surface) { lastGoodPtsUs ->
                    connection?.sendRfi(lastGoodPtsUs)
                }
                decoder = d
                val w = streamWidth
                val h = streamHeight
                if (w > 0 && h > 0) {
                    try {
                        d.start(w, h, null)
                        // Surface recreation discards prior decoder state; request
                        // an immediate IDR + inline SPS/PPS via RFI.
                        connection?.sendRfi(0)
                    } catch (e: Exception) {
                        Log.e(TAG, "failed to start decoder on surface creation", e)
                        showStatus(getString(R.string.disconnected, e.message ?: "decoder error"))
                    }
                }
            }

            override fun surfaceChanged(holder: SurfaceHolder, format: Int, width: Int, height: Int) = Unit

            override fun surfaceDestroyed(holder: SurfaceHolder) {
                val old = decoder
                decoder = null
                old?.stop()
            }
        })
    }

    private fun startConnection() {
        if (connection != null) return
        showStatus(getString(R.string.waiting_for_host))
        connection = ConnectionManager(this).also { it.start() }
        main.postDelayed(statsTicker, STATS_INTERVAL_MS)
    }

    private fun goFullscreen() {
        WindowCompat.setDecorFitsSystemWindows(window, false)
        WindowInsetsControllerCompat(window, window.decorView).apply {
            hide(WindowInsetsCompat.Type.systemBars())
            systemBarsBehavior = WindowInsetsControllerCompat.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
        }
    }

    /** Safe to call from any thread; hops to the main thread itself. */
    private fun showStatus(text: String?) {
        main.post {
            statusView.text = text ?: ""
            statusView.visibility = if (text == null) View.GONE else View.VISIBLE
        }
    }

    // ------------------------------------------------------- host callbacks
    override fun onVideoConfig(width: Int, height: Int, framerate: Int) {
        main.post {
            streamWidth = width
            streamHeight = height
            val d = decoder
            if (d != null) {
                try {
                    d.start(width, height, null)
                    Log.i(TAG, "stream configured ${width}x$height @$framerate")
                } catch (e: Exception) {
                    Log.e(TAG, "failed to configure decoder for ${width}x$height @$framerate", e)
                    showStatus(getString(R.string.disconnected, e.message ?: "decoder error"))
                }
            } else {
                Log.i(TAG, "latched video config ${width}x$height @$framerate awaiting surface")
            }
        }
    }

    override fun onVideoFrame(data: ByteArray, length: Int, ptsUs: Long, flags: Short) {
        val d = decoder ?: return
        if (streamWidth == 0) return
        d.submitFrame(data, length, ptsUs, flags)
        if (statusView.visibility == View.VISIBLE) showStatus(null)
    }

    override fun onCameraControl(
        enabled: Boolean, cameraId: String, width: Int, height: Int, framerate: Int, bitrateKbps: Int,
    ) {
        main.post {
            camera?.stop()
            camera = if (enabled) {
                CameraSource(this) { data, length, ptsUs, isConfig, isKey ->
                    connection?.sendCameraFrame(data, length, ptsUs, isConfig, isKey)
                }.also { it.start(cameraId, width, height, framerate, bitrateKbps) }
            } else {
                null
            }
        }
    }

    override fun onConnected() {
        showStatus(null)
    }

    override fun onDisconnected(reason: String) {
        Log.w(TAG, "disconnected: $reason")
        showStatus(getString(R.string.disconnected, reason))
    }

    // --------------------------------------------------------------- touch
    @SuppressLint("ClickableViewAccessibility")
    override fun onTouchEvent(event: MotionEvent): Boolean {
        val conn = connection ?: return false
        val sw = streamWidth
        val sh = streamHeight
        if (sw == 0 || sh == 0) return false

        val viewW = surfaceView.width.toFloat()
        val viewH = surfaceView.height.toFloat()
        if (viewW <= 0f || viewH <= 0f) return false
        val scale = minOf(viewW / sw, viewH / sh)
        val offsetX = (viewW - sw * scale) / 2f
        val offsetY = (viewH - sh * scale) / 2f

        fun mapX(raw: Float) = ((raw - offsetX) / scale).toDouble().coerceIn(0.0, sw - 1.0)
        fun mapY(raw: Float) = ((raw - offsetY) / scale).toDouble().coerceIn(0.0, sh - 1.0)

        when (event.actionMasked) {
            MotionEvent.ACTION_DOWN, MotionEvent.ACTION_POINTER_DOWN -> {
                val i = event.actionIndex
                conn.sendTouch(Protocol.TouchAction.DOWN, event.getPointerId(i), mapX(event.getX(i)), mapY(event.getY(i)))
            }
            MotionEvent.ACTION_MOVE -> {
                val count = event.pointerCount
                if (count == 1) {
                    conn.sendTouch(Protocol.TouchAction.MOTION, event.getPointerId(0), mapX(event.getX(0)), mapY(event.getY(0)))
                } else {
                    val batch = Array(count) { i ->
                        TouchEvent(Protocol.TouchAction.MOTION, event.getPointerId(i), mapX(event.getX(i)), mapY(event.getY(i)))
                    }
                    conn.sendTouchBatch(batch, count)
                }
            }
            MotionEvent.ACTION_UP, MotionEvent.ACTION_POINTER_UP, MotionEvent.ACTION_CANCEL -> {
                val i = event.actionIndex
                conn.sendTouch(Protocol.TouchAction.UP, event.getPointerId(i), mapX(event.getX(i)), mapY(event.getY(i)))
            }
        }
        return true
    }

    override fun onWindowFocusChanged(hasFocus: Boolean) {
        super.onWindowFocusChanged(hasFocus)
        if (hasFocus) goFullscreen()
    }

    override fun onDestroy() {
        main.removeCallbacks(statsTicker)
        camera?.stop()
        connection?.close()
        decoder?.stop()
        decoder = null
        super.onDestroy()
    }

    private companion object {
        const val TAG = "extraspace"
        const val STATS_INTERVAL_MS = 500L
    }
}
