package io.github.tymonoman.extraspace

import android.net.LocalServerSocket
import android.net.LocalSocket
import android.os.Build
import android.os.Handler
import android.os.HandlerThread
import android.os.Process
import android.os.SystemClock
import android.util.Log
import org.json.JSONArray
import org.json.JSONObject
import java.io.Closeable
import java.nio.ByteBuffer
import java.nio.ByteOrder
import java.util.concurrent.atomic.AtomicBoolean
import kotlin.concurrent.thread

/**
 * Owns the four abstract unix sockets the host connects to:
 * - `extraspace-control`: handshake, video/camera config, stats, ping/pong, touch, RFI
 * - `extraspace-video`: H.264 stream from host
 * - `extraspace-camera`: H.264 stream from tablet camera
 * - `extraspace-power`: independent bidirectional lock/unlock/suspend/resume & time sync
 *
 * Each server loops `accept()` while [running] is true so USB re-enumeration across
 * host suspend/resume reconnects cleanly without restarting `MirrorActivity`.
 */
class ConnectionManager(
    private val callbacks: Callbacks,
    private val initialPowerState: () -> Pair<Boolean, Boolean>,
) : Closeable {

    interface Callbacks {
        /** Host has sent the stream parameters; set up the decoder. */
        fun onVideoConfig(width: Int, height: Int, framerate: Int)
        /** One access unit arrived from the video socket. */
        fun onVideoFrame(data: ByteArray, length: Int, ptsUs: Long, flags: Short)
        /** Host asked us to start or stop the camera. */
        fun onCameraControl(enabled: Boolean, cameraId: String, width: Int, height: Int, framerate: Int, bitrateKbps: Int)
        /** Host sent a lock/unlock/suspend/resume event on the dedicated power channel. */
        fun onPowerEvent(kind: Byte, event: PowerEventData)
        fun onConnected()
        fun onDisconnected(reason: String)
    }

    private val running = AtomicBoolean(false)
    private var controlServer: LocalServerSocket? = null
    private var videoServer: LocalServerSocket? = null
    private var cameraServer: LocalServerSocket? = null
    private var powerServer: LocalServerSocket? = null

    @Volatile private var controlSocket: LocalSocket? = null
    @Volatile private var videoSocket: LocalSocket? = null
    @Volatile private var cameraSocket: LocalSocket? = null
    @Volatile private var powerSocket: LocalSocket? = null

    @Volatile private var controlWriter: FrameWriter? = null
    @Volatile private var cameraWriter: FrameWriter? = null
    @Volatile private var powerWriter: FrameWriter? = null

    private var ioThread: HandlerThread? = null
    private var ioHandler: Handler? = null
    private var powerOutThread: HandlerThread? = null
    private var powerOutHandler: Handler? = null

    private val touchScratch = ByteArray(TouchEvent.TOUCH_PAYLOAD_LEN)
    private val touchScratchView = ByteBuffer.wrap(touchScratch).order(ByteOrder.LITTLE_ENDIAN)

    fun start() {
        if (!running.compareAndSet(false, true)) return
        controlServer = LocalServerSocket(Protocol.Sockets.CONTROL)
        videoServer = LocalServerSocket(Protocol.Sockets.VIDEO)
        cameraServer = LocalServerSocket(Protocol.Sockets.CAMERA)
        powerServer = LocalServerSocket(Protocol.Sockets.POWER)

        ioThread = HandlerThread("xs-control-out", Process.THREAD_PRIORITY_DISPLAY).also { it.start() }
        ioHandler = Handler(ioThread!!.looper)
        powerOutThread = HandlerThread("xs-power-out", Process.THREAD_PRIORITY_DISPLAY).also { it.start() }
        powerOutHandler = Handler(powerOutThread!!.looper)

        thread(name = "xs-control") {
            Process.setThreadPriority(Process.THREAD_PRIORITY_DISPLAY)
            runControl()
        }
        thread(name = "xs-video") {
            Process.setThreadPriority(Process.THREAD_PRIORITY_DISPLAY)
            runVideo()
        }
        thread(name = "xs-camera") { runCamera() }
        thread(name = "xs-power") {
            Process.setThreadPriority(Process.THREAD_PRIORITY_DISPLAY)
            runPower()
        }
        Log.i(TAG, "listening on all four sockets")
    }

    // ------------------------------------------------------------- control
    private fun runControl() {
        while (running.get()) {
            try {
                val socket = controlServer!!.accept()
                runCatching { controlSocket?.close() }
                controlSocket = socket
                val reader = FrameReader(socket.inputStream)
                val writer = FrameWriter(socket.outputStream)
                controlWriter = writer

                sendHello(writer)
                callbacks.onConnected()

                while (running.get()) {
                    val header = reader.readHeader()
                    val payload = reader.readPayload(header)
                    when (header.kind) {
                        Protocol.ControlKind.VIDEO_CONFIG -> {
                            val json = JSONObject(String(payload))
                            callbacks.onVideoConfig(
                                json.getInt("width"),
                                json.getInt("height"),
                                json.getInt("framerate"),
                            )
                        }
                        Protocol.ControlKind.CAMERA_CONTROL -> {
                            val json = JSONObject(String(payload))
                            callbacks.onCameraControl(
                                json.getBoolean("enabled"),
                                json.optString("camera_id", "0"),
                                json.optInt("width", 1920),
                                json.optInt("height", 1080),
                                json.optInt("framerate", 30),
                                json.optInt("bitrate_kbps", 8000),
                            )
                        }
                        Protocol.ControlKind.PING -> {
                            writer.write(
                                Protocol.Channel.CONTROL, Protocol.ControlKind.PONG,
                                0, header.ptsUs, EMPTY_PAYLOAD,
                            )
                        }
                        else -> Log.w(TAG, "unhandled control kind ${header.kind}")
                    }
                }
            } catch (e: Exception) {
                if (running.get()) {
                    Log.e(TAG, "control channel closed", e)
                    callbacks.onDisconnected(e.message ?: "control channel closed")
                }
            }
        }
    }

    // --------------------------------------------------------------- power
    private fun runPower() {
        while (running.get()) {
            try {
                val socket = powerServer!!.accept()
                runCatching { powerSocket?.close() }
                powerSocket = socket
                val reader = FrameReader(socket.inputStream)
                val writer = FrameWriter(socket.outputStream)
                powerWriter = writer

                val (locked, sleeping) = initialPowerState()
                writePowerFrame(writer, Protocol.PowerKind.STATE_SYNC, locked, sleeping, "tablet-initial-sync")

                while (running.get()) {
                    val header = reader.readHeader()
                    val payload = reader.readPayload(header)
                    if (header.channel != Protocol.Channel.POWER) continue
                    val json = JSONObject(String(payload))
                    val ev = PowerEventData(
                        unixTimeMs = json.optLong("unix_time_ms", 0L),
                        monotonicUs = json.optLong("monotonic_us", header.ptsUs),
                        locked = json.optBoolean("locked", false),
                        sleeping = json.optBoolean("sleeping", false),
                        reason = json.optString("reason", ""),
                    )
                    callbacks.onPowerEvent(header.kind, ev)
                }
            } catch (e: Exception) {
                if (running.get()) {
                    Log.d(TAG, "power channel closed: ${e.message}")
                }
            }
        }
    }

    fun sendPowerEvent(kind: Byte, locked: Boolean, sleeping: Boolean, reason: String) {
        val handler = powerOutHandler ?: return
        handler.postAtFrontOfQueue {
            val writer = powerWriter ?: return@postAtFrontOfQueue
            try {
                writePowerFrame(writer, kind, locked, sleeping, reason)
            } catch (e: Exception) {
                Log.w(TAG, "could not send power event kind=$kind", e)
            }
        }
    }

    private fun writePowerFrame(
        writer: FrameWriter,
        kind: Byte,
        locked: Boolean,
        sleeping: Boolean,
        reason: String,
    ) {
        val nowMs = System.currentTimeMillis()
        val monoUs = SystemClock.elapsedRealtimeNanos() / 1000L
        val json = JSONObject().apply {
            put("unix_time_ms", nowMs)
            put("monotonic_us", monoUs)
            put("locked", locked)
            put("sleeping", sleeping)
            put("reason", reason)
        }
        val bytes = json.toString().toByteArray()
        writer.write(Protocol.Channel.POWER, kind, 0, monoUs, bytes, bytes.size, flush = true)
    }

    private fun sendHello(writer: FrameWriter) {
        val json = JSONObject().apply {
            put("protocol_version", Protocol.VERSION)
            put("device_name", "${Build.MANUFACTURER} ${Build.MODEL}")
            put("android_release", Build.VERSION.RELEASE)
            put("width", DeviceInfo.width)
            put("height", DeviceInfo.height)
            put("density_dpi", DeviceInfo.densityDpi)
            put("refresh_rate", DeviceInfo.refreshRate)
            put("cameras", JSONArray().apply {
                DeviceInfo.cameras.forEach { cam ->
                    put(JSONObject().apply {
                        put("id", cam.id)
                        put("facing", cam.facing)
                        put("max_width", cam.maxWidth)
                        put("max_height", cam.maxHeight)
                    })
                }
            })
        }
        writer.write(
            Protocol.Channel.CONTROL, Protocol.ControlKind.HELLO,
            0, 0, json.toString().toByteArray(),
        )
        Log.i(TAG, "sent hello: ${DeviceInfo.width}x${DeviceInfo.height} @${DeviceInfo.refreshRate}")
    }

    /** Sends a batch of touch events off the UI thread with a single socket flush. */
    fun sendTouchBatch(events: Array<TouchEvent>, count: Int) {
        val handler = ioHandler ?: return
        handler.post {
            val writer = controlWriter ?: return@post
            val nowUs = System.nanoTime() / 1000
            try {
                for (i in 0 until count) {
                    events[i].encodeInto(touchScratch, touchScratchView)
                    writer.write(
                        Protocol.Channel.TOUCH,
                        0,
                        0,
                        nowUs,
                        touchScratch,
                        TouchEvent.TOUCH_PAYLOAD_LEN,
                        flush = (i == count - 1),
                    )
                }
            } catch (e: Exception) {
                Log.w(TAG, "could not send touch", e)
            }
        }
    }

    fun sendTouch(action: Byte, slot: Int, x: Double, y: Double) {
        val handler = ioHandler ?: return
        handler.post {
            val writer = controlWriter ?: return@post
            touchScratchView.clear()
            touchScratchView.put(action)
            touchScratchView.putInt(slot)
            touchScratchView.putDouble(x)
            touchScratchView.putDouble(y)
            try {
                writer.write(
                    Protocol.Channel.TOUCH,
                    0,
                    0,
                    System.nanoTime() / 1000,
                    touchScratch,
                    TouchEvent.TOUCH_PAYLOAD_LEN,
                )
            } catch (e: Exception) {
                Log.w(TAG, "could not send touch", e)
            }
        }
    }

    /** Sends an urgent Reference Frame Invalidation (RFI) request to the host. */
    fun sendRfi(lastGoodPtsUs: Long) {
        val handler = ioHandler ?: return
        handler.postAtFrontOfQueue {
            val writer = controlWriter ?: return@postAtFrontOfQueue
            try {
                writer.write(
                    Protocol.Channel.CONTROL,
                    Protocol.ControlKind.RFI,
                    0,
                    lastGoodPtsUs,
                    EMPTY_PAYLOAD,
                )
                Log.d(TAG, "sent RFI (lastGoodPtsUs=$lastGoodPtsUs)")
            } catch (e: Exception) {
                Log.w(TAG, "could not send RFI", e)
            }
        }
    }

    /** Periodic health report that drives the host's adaptive bitrate controller. */
    fun sendStats(queueDepth: Int, decoded: Long, dropped: Long, lastPtsUs: Long, renderedAtUs: Long) {
        val handler = ioHandler ?: return
        handler.post {
            val writer = controlWriter ?: return@post
            val json = JSONObject().apply {
                put("decode_queue_depth", queueDepth)
                put("frames_decoded", decoded)
                put("frames_dropped", dropped)
                put("last_frame_pts_us", lastPtsUs)
                put("rendered_at_us", renderedAtUs)
            }
            try {
                writer.write(
                    Protocol.Channel.CONTROL, Protocol.ControlKind.STATS,
                    0, System.nanoTime() / 1000, json.toString().toByteArray(),
                )
            } catch (e: Exception) {
                Log.w(TAG, "could not send stats", e)
            }
        }
    }

    // --------------------------------------------------------------- video
    private fun runVideo() {
        while (running.get()) {
            try {
                val socket = videoServer!!.accept()
                runCatching { videoSocket?.close() }
                videoSocket = socket
                val reader = FrameReader(socket.inputStream)
                var buf = ByteArray(512 * 1024)

                while (running.get()) {
                    val header = reader.readHeader()
                    if (header.length > buf.size) {
                        buf = ByteArray(header.length.coerceAtLeast(buf.size * 2))
                    }
                    reader.readPayload(header, buf)
                    callbacks.onVideoFrame(buf, header.length, header.ptsUs, header.flags)
                }
            } catch (e: Exception) {
                if (running.get()) {
                    Log.e(TAG, "video channel closed", e)
                }
            }
        }
    }

    // -------------------------------------------------------------- camera
    private fun runCamera() {
        while (running.get()) {
            try {
                val socket = cameraServer!!.accept()
                runCatching { cameraSocket?.close() }
                cameraSocket = socket
                cameraWriter = FrameWriter(socket.outputStream)
                Log.i(TAG, "camera channel connected")
                val input = socket.inputStream
                while (running.get() && input.read() != -1) {
                    // Hold open until peer disconnects.
                }
            } catch (e: Exception) {
                if (running.get()) Log.d(TAG, "camera channel closed: ${e.message}")
            }
        }
    }

    /** Sends one encoded camera access unit to the host. */
    fun sendCameraFrame(data: ByteArray, length: Int, ptsUs: Long, isConfig: Boolean, isKeyframe: Boolean) {
        val writer = cameraWriter ?: return
        var flags = 0
        if (isConfig) flags = flags or Protocol.Flags.CODEC_CONFIG.toInt()
        if (isKeyframe) flags = flags or Protocol.Flags.KEYFRAME.toInt()
        try {
            writer.write(Protocol.Channel.CAMERA_UP, 0, flags.toShort(), ptsUs, data, length)
        } catch (e: Exception) {
            Log.w(TAG, "could not send camera frame", e)
        }
    }

    override fun close() {
        running.set(false)
        ioThread?.quitSafely()
        ioThread = null
        ioHandler = null
        powerOutThread?.quitSafely()
        powerOutThread = null
        powerOutHandler = null
        listOf<Closeable?>(
            controlServer,
            videoServer,
            cameraServer,
            powerServer,
            controlSocket,
            videoSocket,
            cameraSocket,
            powerSocket,
        ).forEach { runCatching { it?.close() } }
        controlWriter = null
        cameraWriter = null
        powerWriter = null
    }

    private companion object {
        const val TAG = "extraspace"
        val EMPTY_PAYLOAD = ByteArray(0)
    }
}
