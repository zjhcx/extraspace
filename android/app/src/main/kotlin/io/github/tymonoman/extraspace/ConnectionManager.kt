package io.github.tymonoman.extraspace

import android.net.LocalServerSocket
import android.os.Build
import android.os.Handler
import android.os.HandlerThread
import android.os.Process
import android.os.SystemClock
import android.util.Log
import org.json.JSONArray
import org.json.JSONObject
import java.io.Closeable
import java.io.InputStream
import java.io.OutputStream
import java.net.DatagramPacket
import java.net.DatagramSocket
import java.net.InetSocketAddress
import java.net.ServerSocket
import java.nio.ByteBuffer
import java.nio.ByteOrder
import java.util.concurrent.atomic.AtomicBoolean
import kotlin.concurrent.thread

/**
 * Dual-stack listener accepting connections over both:
 * - **USB (`LocalServerSocket`)**: `extraspace-control/video/camera/power`, used
 *   by default via `adb forward`;
 * - **LAN TCP (`ServerSocket`)**: ports `27183..27186`, plus UDP LAN discovery
 *   responder on port `27187`, used when USB is unavailable and Experimental TCP
 *   is enabled on the host.
 */
class ConnectionManager(
    private val callbacks: Callbacks,
    private val initialPowerState: () -> Pair<Boolean, Boolean>,
) : Closeable {

    interface Callbacks {
        fun onVideoConfig(width: Int, height: Int, framerate: Int)
        fun onVideoFrame(data: ByteArray, length: Int, ptsUs: Long, flags: Short)
        fun onCameraControl(enabled: Boolean, cameraId: String, width: Int, height: Int, framerate: Int, bitrateKbps: Int)
        fun onTouchControl(enabled: Boolean)
        fun onPowerEvent(kind: Byte, event: PowerEventData)
        fun onConnected()
        fun onDisconnected(reason: String)
    }

    private class StreamConn(
        val input: InputStream,
        val output: OutputStream,
        private val raw: Closeable,
    ) : Closeable {
        override fun close() {
            runCatching { raw.close() }
        }
    }

    private val running = AtomicBoolean(false)

    private var controlUsbServer: LocalServerSocket? = null
    private var videoUsbServer: LocalServerSocket? = null
    private var cameraUsbServer: LocalServerSocket? = null
    private var powerUsbServer: LocalServerSocket? = null

    private var controlTcpServer: ServerSocket? = null
    private var videoTcpServer: ServerSocket? = null
    private var cameraTcpServer: ServerSocket? = null
    private var powerTcpServer: ServerSocket? = null
    private var discoverySocket: DatagramSocket? = null

    @Volatile private var activeControl: StreamConn? = null
    @Volatile private var activeVideo: StreamConn? = null
    @Volatile private var activeCamera: StreamConn? = null
    @Volatile private var activePower: StreamConn? = null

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

        controlUsbServer = LocalServerSocket(Protocol.Sockets.CONTROL)
        videoUsbServer = LocalServerSocket(Protocol.Sockets.VIDEO)
        cameraUsbServer = LocalServerSocket(Protocol.Sockets.CAMERA)
        powerUsbServer = LocalServerSocket(Protocol.Sockets.POWER)

        controlTcpServer = bindTcpServer(Protocol.Ports.CONTROL)
        videoTcpServer = bindTcpServer(Protocol.Ports.VIDEO)
        cameraTcpServer = bindTcpServer(Protocol.Ports.CAMERA)
        powerTcpServer = bindTcpServer(Protocol.Ports.POWER)
        discoverySocket = bindDiscoverySocket(Protocol.Ports.DISCOVERY)

        ioThread = HandlerThread("xs-control-out", Process.THREAD_PRIORITY_DISPLAY).also { it.start() }
        ioHandler = Handler(ioThread!!.looper)
        powerOutThread = HandlerThread("xs-power-out", Process.THREAD_PRIORITY_DISPLAY).also { it.start() }
        powerOutHandler = Handler(powerOutThread!!.looper)

        // USB accept loops
        thread(name = "xs-ctrl-usb") {
            Process.setThreadPriority(Process.THREAD_PRIORITY_DISPLAY)
            acceptUsbLoop(controlUsbServer) { handleControl(it) }
        }
        thread(name = "xs-vid-usb") {
            Process.setThreadPriority(Process.THREAD_PRIORITY_DISPLAY)
            acceptUsbLoop(videoUsbServer) { handleVideo(it) }
        }
        thread(name = "xs-cam-usb") { acceptUsbLoop(cameraUsbServer) { handleCamera(it) } }
        thread(name = "xs-pwr-usb") {
            Process.setThreadPriority(Process.THREAD_PRIORITY_DISPLAY)
            acceptUsbLoop(powerUsbServer) { handlePower(it) }
        }

        // TCP accept loops
        thread(name = "xs-ctrl-tcp") {
            Process.setThreadPriority(Process.THREAD_PRIORITY_DISPLAY)
            acceptTcpLoop(controlTcpServer, rxBuf = 128 * 1024) { handleControl(it) }
        }
        thread(name = "xs-vid-tcp") {
            Process.setThreadPriority(Process.THREAD_PRIORITY_DISPLAY)
            acceptTcpLoop(videoTcpServer, rxBuf = 1024 * 1024) { handleVideo(it) }
        }
        thread(name = "xs-cam-tcp") { acceptTcpLoop(cameraTcpServer, rxBuf = 256 * 1024) { handleCamera(it) } }
        thread(name = "xs-pwr-tcp") {
            Process.setThreadPriority(Process.THREAD_PRIORITY_DISPLAY)
            acceptTcpLoop(powerTcpServer, rxBuf = 64 * 1024) { handlePower(it) }
        }

        // UDP LAN discovery responder
        thread(name = "xs-lan-discover") { runDiscovery() }

        Log.i(TAG, "listening on USB abstract sockets + TCP ${Protocol.Ports.CONTROL}..${Protocol.Ports.POWER}")
    }

    private fun bindTcpServer(port: Int): ServerSocket? = runCatching {
        ServerSocket().apply {
            reuseAddress = true
            bind(InetSocketAddress(port))
        }
    }.onFailure { e ->
        Log.w(TAG, "could not bind TCP port $port", e)
    }.getOrNull()

    private fun bindDiscoverySocket(port: Int): DatagramSocket? = runCatching {
        DatagramSocket(null).apply {
            reuseAddress = true
            broadcast = true
            bind(InetSocketAddress(port))
        }
    }.onFailure { e ->
        Log.w(TAG, "could not bind UDP discovery port $port", e)
    }.getOrNull()

    private fun acceptUsbLoop(server: LocalServerSocket?, handler: (StreamConn) -> Unit) {
        val srv = server ?: return
        while (running.get()) {
            try {
                val sock = srv.accept()
                thread(name = "xs-usb-worker") {
                    Process.setThreadPriority(Process.THREAD_PRIORITY_DISPLAY)
                    handler(StreamConn(sock.inputStream, sock.outputStream, sock))
                }
            } catch (e: Exception) {
                if (running.get()) Log.d(TAG, "USB accept stopped: ${e.message}")
                break
            }
        }
    }

    private fun acceptTcpLoop(server: ServerSocket?, rxBuf: Int, handler: (StreamConn) -> Unit) {
        val srv = server ?: return
        while (running.get()) {
            try {
                val sock = srv.accept()
                runCatching {
                    sock.tcpNoDelay = true
                    sock.keepAlive = true
                    sock.receiveBufferSize = rxBuf
                }
                thread(name = "xs-tcp-worker") {
                    Process.setThreadPriority(Process.THREAD_PRIORITY_DISPLAY)
                    handler(StreamConn(sock.getInputStream(), sock.getOutputStream(), sock))
                }
            } catch (e: Exception) {
                if (running.get()) Log.d(TAG, "TCP accept stopped: ${e.message}")
                break
            }
        }
    }

    private fun runDiscovery() {
        val sock = discoverySocket ?: return
        val buf = ByteArray(256)
        while (running.get()) {
            try {
                val packet = DatagramPacket(buf, buf.size)
                sock.receive(packet)
                val req = String(packet.data, packet.offset, packet.length, Charsets.UTF_8).trim()
                if (!req.startsWith(Protocol.DISCOVERY_MAGIC)) continue
                val replyJson = JSONObject().apply {
                    put("magic", "XSPA")
                    put("protocol_version", Protocol.VERSION)
                    put("control_port", Protocol.Ports.CONTROL)
                    put("device_name", "${Build.MANUFACTURER} ${Build.MODEL}")
                }.toString().toByteArray(Charsets.UTF_8)
                val out = DatagramPacket(replyJson, replyJson.size, packet.socketAddress)
                sock.send(out)
            } catch (e: Exception) {
                if (running.get()) Log.d(TAG, "UDP discovery stopped: ${e.message}")
                break
            }
        }
    }

    // ------------------------------------------------------------- control
    private fun handleControl(conn: StreamConn) {
        val prev = activeControl
        activeControl = conn
        prev?.close()

        try {
            val reader = FrameReader(conn.input)
            val writer = FrameWriter(conn.output)
            controlWriter = writer

            sendHello(writer)
            callbacks.onConnected()

            while (running.get() && activeControl === conn) {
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
                    Protocol.ControlKind.TOUCH_CONTROL -> {
                        val json = JSONObject(String(payload))
                        callbacks.onTouchControl(json.optBoolean("enabled", true))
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
            if (running.get() && activeControl === conn) {
                Log.e(TAG, "control channel closed", e)
                activeControl = null
                controlWriter = null
                callbacks.onDisconnected(e.message ?: "control channel closed")
            }
        } finally {
            conn.close()
        }
    }

    // --------------------------------------------------------------- power
    private fun handlePower(conn: StreamConn) {
        val prev = activePower
        activePower = conn
        prev?.close()

        try {
            val reader = FrameReader(conn.input)
            val writer = FrameWriter(conn.output)
            powerWriter = writer

            val (locked, sleeping) = initialPowerState()
            writePowerFrame(writer, Protocol.PowerKind.STATE_SYNC, locked, sleeping, "tablet-initial-sync")

            while (running.get() && activePower === conn) {
                val header = reader.readHeader()
                val payload = reader.readPayload(header)
                if (header.channel != Protocol.Channel.POWER) continue
                val json = JSONObject(String(payload))
                val ev = PowerEventData(
                    unixTimeMs = json.optLong("unix_time_ms", 0L),
                    monotonicUs = json.optLong("monotonic_us", header.ptsUs),
                    locked = json.optBoolean("locked", false),
                    sleeping = json.optBoolean("sleeping", false),
                    allowSleep = json.optBoolean("allow_sleep", true),
                    reason = json.optString("reason", ""),
                )
                callbacks.onPowerEvent(header.kind, ev)
            }
        } catch (e: Exception) {
            if (running.get() && activePower === conn) {
                activePower = null
                powerWriter = null
                Log.d(TAG, "power channel closed: ${e.message}")
            }
        } finally {
            conn.close()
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
            put("allow_sleep", true)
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
    private fun handleVideo(conn: StreamConn) {
        val prev = activeVideo
        activeVideo = conn
        prev?.close()

        try {
            val reader = FrameReader(conn.input)
            var buf = ByteArray(512 * 1024)

            while (running.get() && activeVideo === conn) {
                val header = reader.readHeader()
                if (header.length > buf.size) {
                    buf = ByteArray(header.length.coerceAtLeast(buf.size * 2))
                }
                reader.readPayload(header, buf)
                callbacks.onVideoFrame(buf, header.length, header.ptsUs, header.flags)
            }
        } catch (e: Exception) {
            if (running.get() && activeVideo === conn) {
                activeVideo = null
                Log.e(TAG, "video channel closed", e)
            }
        } finally {
            conn.close()
        }
    }

    // -------------------------------------------------------------- camera
    private fun handleCamera(conn: StreamConn) {
        val prev = activeCamera
        activeCamera = conn
        prev?.close()

        try {
            cameraWriter = FrameWriter(conn.output)
            Log.i(TAG, "camera channel connected")
            while (running.get() && activeCamera === conn && conn.input.read() != -1) {
                // Hold open until peer disconnects.
            }
        } catch (e: Exception) {
            if (running.get() && activeCamera === conn) {
                activeCamera = null
                cameraWriter = null
                Log.d(TAG, "camera channel closed: ${e.message}")
            }
        } finally {
            conn.close()
        }
    }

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
            controlUsbServer,
            videoUsbServer,
            cameraUsbServer,
            powerUsbServer,
            controlTcpServer,
            videoTcpServer,
            cameraTcpServer,
            powerTcpServer,
            discoverySocket,
            activeControl,
            activeVideo,
            activeCamera,
            activePower,
        ).forEach { runCatching { it?.close() } }
        activeControl = null
        activeVideo = null
        activeCamera = null
        activePower = null
        controlWriter = null
        cameraWriter = null
        powerWriter = null
    }

    private companion object {
        const val TAG = "extraspace"
        val EMPTY_PAYLOAD = ByteArray(0)
    }
}
