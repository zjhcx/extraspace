package io.github.tymonoman.extraspace

import android.annotation.SuppressLint
import android.app.KeyguardManager
import android.app.admin.DevicePolicyManager
import android.content.BroadcastReceiver
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.os.PowerManager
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
import java.net.Inet4Address
import java.net.NetworkInterface
import java.text.SimpleDateFormat
import java.util.Date
import java.util.Locale

/**
 * The screen the tablet actually shows: a full-bleed [SurfaceView] fed by
 * [VideoDecoder], with touches forwarded back to the host and bidirectional
 * lock/unlock/suspend state synchronised over `extraspace-power`.
 */
class MirrorActivity : ComponentActivity(), ConnectionManager.Callbacks {

    private lateinit var surfaceView: SurfaceView
    private lateinit var statusView: TextView
    @Volatile private var decoder: VideoDecoder? = null
    private var connection: ConnectionManager? = null
    private var camera: CameraSource? = null
    private var wakeLock: PowerManager.WakeLock? = null
    private var receiverRegistered = false
    private val main = Handler(Looper.getMainLooper())

    /** Dimensions of the incoming stream; touches are mapped into this space. */
    @Volatile private var streamWidth = 0
    @Volatile private var streamHeight = 0

    /** Synchronised host power/lock flags, feature switches, and clock offset. */
    @Volatile private var hostLocked = false
    @Volatile private var hostSuspended = false
    @Volatile private var touchEnabled = true
    @Volatile private var allowAutoSleep = true
    @Volatile private var hostClockOffsetMs = 0L

    private val screenStateReceiver = object : BroadcastReceiver() {
        override fun onReceive(context: Context?, intent: Intent?) {
            val conn = connection ?: return
            when (intent?.action) {
                Intent.ACTION_SCREEN_OFF -> {
                    conn.sendPowerEvent(
                        Protocol.PowerKind.TABLET_SLEEP,
                        locked = isKeyguardLocked(),
                        sleeping = true,
                        reason = "tablet-screen-off",
                    )
                }
                Intent.ACTION_SCREEN_ON -> {
                    conn.sendPowerEvent(
                        Protocol.PowerKind.TABLET_WAKE,
                        locked = isKeyguardLocked(),
                        sleeping = false,
                        reason = "tablet-screen-on",
                    )
                }
                Intent.ACTION_USER_PRESENT -> {
                    conn.sendPowerEvent(
                        Protocol.PowerKind.TABLET_UNLOCKED,
                        locked = false,
                        sleeping = false,
                        reason = "tablet-user-present",
                    )
                }
            }
        }
    }

    private val statsTicker = object : Runnable {
        override fun run() {
            if (!hostLocked && !hostSuspended) {
                decoder?.let { d ->
                    connection?.sendStats(
                        d.queueDepth,
                        d.framesDecoded.get(),
                        d.framesDropped.get(),
                        d.lastFramePtsUs.get(),
                        d.renderedAtUs.get(),
                    )
                }
            }
            main.postDelayed(this, STATS_INTERVAL_MS)
        }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        setShowWhenLocked(true)
        setTurnScreenOn(true)
        DeviceInfo.load(this)

        window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        goFullscreen()

        setContentView(R.layout.activity_mirror)
        surfaceView = findViewById(R.id.surface)
        statusView = findViewById(R.id.status)

        registerScreenStateReceiver()
        startConnection()

        surfaceView.holder.addCallback(object : SurfaceHolder.Callback {
            override fun surfaceCreated(holder: SurfaceHolder) {
                val d = VideoDecoder(holder.surface) { lastGoodPtsUs ->
                    if (!hostLocked && !hostSuspended) {
                        connection?.sendRfi(lastGoodPtsUs)
                    }
                }
                decoder = d
                val w = streamWidth
                val h = streamHeight
                if (w > 0 && h > 0) {
                    try {
                        d.start(w, h, null)
                        if (!hostLocked && !hostSuspended) {
                            connection?.sendRfi(0)
                        }
                    } catch (e: Exception) {
                        Log.e(TAG, "failed to start decoder on surface creation", e)
                        showStatus(getString(R.string.disconnected, e.message ?: getString(R.string.decoder_error)))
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

    private fun registerScreenStateReceiver() {
        if (receiverRegistered) return
        val filter = IntentFilter().apply {
            addAction(Intent.ACTION_SCREEN_OFF)
            addAction(Intent.ACTION_SCREEN_ON)
            addAction(Intent.ACTION_USER_PRESENT)
        }
        registerReceiver(screenStateReceiver, filter)
        receiverRegistered = true
    }

    private fun isKeyguardLocked(): Boolean {
        val km = getSystemService(KeyguardManager::class.java)
        return km?.isKeyguardLocked == true
    }

    private fun isDeviceInteractive(): Boolean {
        val pm = getSystemService(PowerManager::class.java)
        return pm?.isInteractive != false
    }

    private fun detectLanIp(): String? = runCatching {
        val ifaces = NetworkInterface.getNetworkInterfaces()?.toList().orEmpty()
        val sorted = ifaces.sortedBy { iface ->
            when {
                iface.name.startsWith("wlan") -> 0
                iface.name.startsWith("eth") -> 1
                else -> 2
            }
        }
        for (iface in sorted) {
            if (!iface.isUp || iface.isLoopback) continue
            for (addr in iface.inetAddresses) {
                if (addr is Inet4Address && !addr.isLoopbackAddress && addr.isSiteLocalAddress) {
                    return@runCatching addr.hostAddress
                }
            }
        }
        null
    }.getOrNull()

    private fun waitingPrompt(): String {
        val ip = detectLanIp()
        return if (!ip.isNullOrEmpty()) {
            getString(R.string.waiting_for_host_with_ip, ip)
        } else {
            getString(R.string.waiting_for_host)
        }
    }

    private fun startConnection() {
        if (connection != null) return
        showStatus(waitingPrompt())
        connection = ConnectionManager(this) {
            Pair(isKeyguardLocked(), !isDeviceInteractive())
        }.also { it.start() }
        main.postDelayed(statsTicker, STATS_INTERVAL_MS)
    }

    private fun goFullscreen() {
        WindowCompat.setDecorFitsSystemWindows(window, false)
        WindowInsetsControllerCompat(window, window.decorView).apply {
            hide(WindowInsetsCompat.Type.systemBars())
            systemBarsBehavior = WindowInsetsControllerCompat.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
        }
    }

    private fun setKeepScreenOnFlag(enabled: Boolean) {
        if (enabled) {
            window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        } else {
            window.clearFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        }
    }

    private fun setWindowBrightness(brightness: Float) {
        val lp = window.attributes
        if (lp.screenBrightness != brightness) {
            lp.screenBrightness = brightness
            window.attributes = lp
        }
    }

    @Suppress("DEPRECATION")
    private fun pulseWakeLock() {
        val pm = getSystemService(PowerManager::class.java) ?: return
        if (pm.isInteractive) return
        releaseWakeLock()
        val wl = pm.newWakeLock(
            PowerManager.SCREEN_BRIGHT_WAKE_LOCK or
                PowerManager.ACQUIRE_CAUSES_WAKEUP or
                PowerManager.ON_AFTER_RELEASE,
            "extraspace:host-wakeup",
        )
        wl.setReferenceCounted(false)
        wl.acquire(3_000L)
        wakeLock = wl
    }

    private fun releaseWakeLock() {
        runCatching {
            wakeLock?.let { if (it.isHeld) it.release() }
        }
        wakeLock = null
    }

    private fun trySleepDevice() {
        runCatching {
            val dpm = getSystemService(DevicePolicyManager::class.java) ?: return
            val admin = ComponentName(this, SleepAdminReceiver::class.java)
            if (dpm.isAdminActive(admin) || dpm.activeAdmins?.isNotEmpty() == true) {
                dpm.lockNow()
            }
        }
    }

    private fun formatHostTime(eventUnixMs: Long): String {
        val ts = if (eventUnixMs > 0L) eventUnixMs else (System.currentTimeMillis() + hostClockOffsetMs)
        return SimpleDateFormat("HH:mm:ss", Locale.getDefault()).format(Date(ts))
    }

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
                    showStatus(getString(R.string.disconnected, e.message ?: getString(R.string.decoder_error)))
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
        if (!hostLocked && !hostSuspended && statusView.visibility == View.VISIBLE) {
            showStatus(null)
        }
    }

    override fun onTouchControl(enabled: Boolean) {
        touchEnabled = enabled
        Log.i(TAG, "touch input forwarding enabled=$enabled")
    }

    override fun onPowerEvent(kind: Byte, event: PowerEventData) {
        if (event.unixTimeMs > 0L) {
            hostClockOffsetMs = event.unixTimeMs - System.currentTimeMillis()
        }
        allowAutoSleep = event.allowSleep
        main.post {
            val timeStr = formatHostTime(event.unixTimeMs)
            Log.i(
                TAG,
                "power event kind=$kind locked=${event.locked} sleeping=${event.sleeping} " +
                    "allowSleep=${event.allowSleep} hostTime=$timeStr reason=${event.reason}",
            )

            when {
                kind == Protocol.PowerKind.HOST_SUSPEND || event.sleeping -> {
                    hostSuspended = true
                    hostLocked = event.locked
                    surfaceView.alpha = 0f
                    releaseWakeLock()
                    showStatus(getString(R.string.host_sleeping_status, timeStr))
                    if (event.allowSleep) {
                        setKeepScreenOnFlag(false)
                        setWindowBrightness(0.0f)
                        trySleepDevice()
                    } else {
                        setKeepScreenOnFlag(true)
                        setWindowBrightness(WindowManager.LayoutParams.BRIGHTNESS_OVERRIDE_NONE)
                    }
                }

                kind == Protocol.PowerKind.HOST_LOCKED || event.locked -> {
                    hostSuspended = false
                    hostLocked = true
                    surfaceView.alpha = 0f
                    releaseWakeLock()
                    showStatus(getString(R.string.host_locked_status, timeStr))
                    if (event.allowSleep) {
                        setKeepScreenOnFlag(false)
                        setWindowBrightness(0.0f)
                        trySleepDevice()
                    } else {
                        setKeepScreenOnFlag(true)
                        setWindowBrightness(WindowManager.LayoutParams.BRIGHTNESS_OVERRIDE_NONE)
                    }
                }

                else -> {
                    hostSuspended = false
                    hostLocked = false
                    pulseWakeLock()
                    setKeepScreenOnFlag(true)
                    setWindowBrightness(WindowManager.LayoutParams.BRIGHTNESS_OVERRIDE_NONE)
                    surfaceView.alpha = 1f
                    showStatus(null)
                    goFullscreen()
                    connection?.sendRfi(0)
                }
            }
        }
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
        main.post {
            if (!hostLocked && !hostSuspended) {
                surfaceView.alpha = 1f
                showStatus(null)
            }
        }
    }

    override fun onDisconnected(reason: String) {
        if (hostSuspended) {
            Log.i(TAG, "socket closed while host suspended ($reason); awaiting host resume")
            return
        }
        Log.w(TAG, "disconnected: $reason")
        val localised = when (reason) {
            "control channel closed", "video channel closed" -> getString(R.string.host_closed_connection)
            else -> reason
        }
        val ipSuffix = detectLanIp()?.let { "\n\nIP: $it" } ?: ""
        showStatus(getString(R.string.disconnected, localised) + ipSuffix)
    }

    // --------------------------------------------------------------- touch
    @SuppressLint("ClickableViewAccessibility")
    override fun onTouchEvent(event: MotionEvent): Boolean {
        if (!touchEnabled || hostLocked || hostSuspended) return true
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
        if (receiverRegistered) {
            runCatching { unregisterReceiver(screenStateReceiver) }
            receiverRegistered = false
        }
        releaseWakeLock()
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
