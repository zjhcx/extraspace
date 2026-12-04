package io.github.tymonoman.extraspace

import android.media.MediaCodec
import android.media.MediaCodecInfo
import android.media.MediaFormat
import android.os.Build
import android.os.Process
import android.util.Log
import android.view.Surface
import java.nio.ByteBuffer
import java.util.concurrent.ConcurrentLinkedQueue
import java.util.concurrent.atomic.AtomicLong
import kotlin.concurrent.thread

/**
 * Ultra-low-latency hardware H.264 decoder with:
 *
 * 1. **Input Latest-Frame Overwrite**: socket reader deposits incoming frames into
 *    a lock-protected single-slot mailbox using three pre-allocated swapped buffers
 *    (zero steady-state GC allocations). If the decoder has not yet consumed the
 *    previous frame, the newer frame overwrites it in place so stale frames never
 *    queue behind USB bursts.
 * 2. **Output Latest-Frame Overwrite**: if multiple decoded frames become ready at
 *    the same instant, superseded output buffers are released with `render = false`
 *    and only the freshest frame is presented to SurfaceFlinger.
 * 3. **Zero-Reorder Decoder Configuration**: probes AOSP + SoC vendor low-latency
 *    picture-order extensions (Qualcomm, MediaTek, Exynos, Kirin) with automatic
 *    tiered fallback so legacy OMX codecs never crash on unsupported keys.
 * 4. **Reference Frame Invalidation (RFI)**: whenever a non-keyframe is overwritten,
 *    dropped, or arrives marked with `DISCONTINUITY`, immediately requests an IDR
 *    recovery point from the host.
 */
class VideoDecoder(
    private val surface: Surface,
    private val onRequestRfi: (lastGoodPtsUs: Long) -> Unit,
) {
    private class FrameBuffer(initialCapacity: Int = 512 * 1024) {
        var data = ByteArray(initialCapacity)
        var length = 0
        var ptsUs = 0L
        var flags: Short = 0

        fun copyFrom(src: ByteArray, len: Int, pts: Long, frameFlags: Short) {
            if (len > data.size) {
                data = ByteArray(len.coerceAtLeast(data.size * 2))
            }
            System.arraycopy(src, 0, data, 0, len)
            length = len
            ptsUs = pts
            flags = frameFlags
        }
    }

    private var codec: MediaCodec? = null
    @Volatile private var running = false
    private var feedThread: Thread? = null
    private var drainThread: Thread? = null

    private val slotLock = Object()
    private var freeSlot = FrameBuffer()
    private var pendingSlot: FrameBuffer? = null
    private var latchedConfig: ByteArray? = null

    /** Monotonic PTS values currently inside MediaCodec; pruned on render so skipped frames never leak. */
    private val inFlightPts = ConcurrentLinkedQueue<Long>()

    /**
     * Fixed internal stage count of legacy OMX decoders that lack `KEY_LOW_LATENCY`
     * (0 on modern low-latency codecs; ~4-5 on `OMX.MTK.VIDEO.DECODER.AVC`).
     * Subtracting the observed minimum steady pipeline depth ensures `queueDepth`
     * measures actual backlog growth rather than constant hardware pipeline stages.
     */
    @Volatile private var baselineStageDepth = Int.MAX_VALUE

    /** True backlog of unrendered frames above the hardware's fixed stage depth. */
    val queueDepth: Int
        get() {
            val raw = inFlightPts.size
            val base = baselineStageDepth
            val excess = if (base == Int.MAX_VALUE) 0 else (raw - base).coerceAtLeast(0)
            return excess + (if (pendingSlot != null) 1 else 0)
        }

    val framesDecoded = AtomicLong(0)
    val framesDropped = AtomicLong(0)
    val renderedAtUs = AtomicLong(0)
    val lastFramePtsUs = AtomicLong(0)

    @Volatile private var awaitingKeyframe = true
    private val lastRfiAtNs = AtomicLong(0)

    fun start(width: Int, height: Int, csd: ByteArray?) {
        stop()
        val (configuredCodec, modeDesc) = createConfiguredCodec(width, height, csd)
        codec = configuredCodec
        baselineStageDepth = Int.MAX_VALUE
        awaitingKeyframe = true
        running = true

        feedThread = thread(name = "xs-decode-feed") {
            Process.setThreadPriority(Process.THREAD_PRIORITY_DISPLAY)
            feedLoop()
        }
        drainThread = thread(name = "xs-decode-drain") {
            Process.setThreadPriority(Process.THREAD_PRIORITY_DISPLAY)
            drainLoop()
        }
        Log.i(TAG, "decoder started (${configuredCodec.name}) ${width}x$height mode=$modeDesc")
    }

    /**
     * Non-blocking deposit from the socket reader thread. Performs **Latest-Frame
     * Overwrite** if the previous frame has not yet been pulled by the decoder.
     */
    fun submitFrame(data: ByteArray, length: Int, ptsUs: Long, flags: Short) {
        if (!running) return
        val flagBits = flags.toInt()
        val isConfig = (flagBits and Protocol.Flags.CODEC_CONFIG.toInt()) != 0
        val isKeyframe = (flagBits and Protocol.Flags.KEYFRAME.toInt()) != 0
        val isDiscontinuous = (flagBits and Protocol.Flags.DISCONTINUITY.toInt()) != 0

        var shouldRequestRfi = false
        synchronized(slotLock) {
            if (!running) return
            if (isConfig) {
                latchedConfig = data.copyOf(length)
                slotLock.notifyAll()
                return
            }

            freeSlot.copyFrom(data, length, ptsUs, flags)
            val incoming = freeSlot
            val overwritten = pendingSlot
            if (overwritten != null) {
                // Latest-frame overwrite: recycle the superseded buffer immediately.
                freeSlot = overwritten
                framesDropped.incrementAndGet()
                if (!isKeyframe) {
                    awaitingKeyframe = true
                    shouldRequestRfi = true
                }
            } else {
                // Allocate the third swap buffer once on first contention; after that
                // freeSlot / pendingSlot / activeSlot rotate with zero allocations.
                freeSlot = reusePool ?: FrameBuffer()
                reusePool = null
            }
            pendingSlot = incoming

            if (isKeyframe) {
                awaitingKeyframe = false
                // Clear cooldown so any subsequent loss after this IDR can RFI immediately.
                lastRfiAtNs.set(0)
            } else if (isDiscontinuous || awaitingKeyframe) {
                awaitingKeyframe = true
                shouldRequestRfi = true
            }

            slotLock.notifyAll()
        }

        if (shouldRequestRfi) {
            maybeRequestRfi()
        }
    }

    private var reusePool: FrameBuffer? = FrameBuffer()

    private fun feedLoop() {
        var active = FrameBuffer()
        while (running) {
            var csdToFeed: ByteArray? = null
            var hasFrame = false

            synchronized(slotLock) {
                while (running && pendingSlot == null && latchedConfig == null) {
                    slotLock.wait(20)
                }
                if (!running) return
                csdToFeed = latchedConfig
                latchedConfig = null

                val next = pendingSlot
                if (next != null) {
                    pendingSlot = null
                    // Return our previous active buffer back to the swap pool.
                    if (reusePool == null) {
                        reusePool = active
                    } else {
                        freeSlot = active
                    }
                    active = next
                    hasFrame = true
                }
            }

            val mc = codec ?: break
            csdToFeed?.let { csd ->
                feedOne(mc, csd, csd.size, 0L, isConfig = true)
            }
            if (hasFrame) {
                val ok = feedOne(mc, active.data, active.length, active.ptsUs, isConfig = false)
                if (!ok) {
                    awaitingKeyframe = true
                    maybeRequestRfi()
                }
            }
        }
    }

    private fun feedOne(
        mc: MediaCodec,
        data: ByteArray,
        length: Int,
        ptsUs: Long,
        isConfig: Boolean,
    ): Boolean {
        return try {
            val index = mc.dequeueInputBuffer(INPUT_TIMEOUT_US)
            if (index < 0) {
                framesDropped.incrementAndGet()
                return false
            }
            mc.getInputBuffer(index)?.apply {
                clear()
                put(data, 0, length)
            }
            val codecFlags = if (isConfig) MediaCodec.BUFFER_FLAG_CODEC_CONFIG else 0
            if (!isConfig) {
                inFlightPts.add(ptsUs)
            }
            mc.queueInputBuffer(index, 0, length, ptsUs, codecFlags)
            true
        } catch (e: IllegalStateException) {
            if (running) Log.e(TAG, "decoder rejected input", e)
            false
        }
    }

    /**
     * Releases finished frames to the surface as soon as they are ready, applying
     * **Output Latest-Frame Overwrite** whenever more than one decoded frame is
     * ready so SurfaceFlinger only ever composites the freshest frame.
     */
    private fun drainLoop() {
        val info = MediaCodec.BufferInfo()
        val nextInfo = MediaCodec.BufferInfo()
        while (running) {
            val mc = codec ?: break
            try {
                var curIndex = mc.dequeueOutputBuffer(info, DRAIN_TIMEOUT_US)
                if (curIndex >= 0) {
                    var latestPts = info.presentationTimeUs
                    // Non-blocking peek for newer already-decoded frames behind curIndex.
                    while (running) {
                        val newerIndex = mc.dequeueOutputBuffer(nextInfo, 0L)
                        if (newerIndex >= 0) {
                            // Drop superseded decoded frame without rendering it.
                            mc.releaseOutputBuffer(curIndex, false)
                            curIndex = newerIndex
                            latestPts = nextInfo.presentationTimeUs
                        } else {
                            if (newerIndex == MediaCodec.INFO_OUTPUT_FORMAT_CHANGED) {
                                Log.i(TAG, "output format now ${mc.outputFormat}")
                            }
                            break
                        }
                    }

                    mc.releaseOutputBuffer(curIndex, true)
                    pruneInFlightUpTo(latestPts)
                    val remaining = inFlightPts.size
                    if (remaining < baselineStageDepth) {
                        baselineStageDepth = remaining
                    }
                    framesDecoded.incrementAndGet()
                    lastFramePtsUs.set(latestPts)
                    renderedAtUs.set(System.nanoTime() / 1000)
                } else if (curIndex == MediaCodec.INFO_OUTPUT_FORMAT_CHANGED) {
                    Log.i(TAG, "output format now ${mc.outputFormat}")
                }
            } catch (e: IllegalStateException) {
                if (running) {
                    Log.e(TAG, "decoder drain failed", e)
                    maybeRequestRfi()
                }
                break
            }
        }
    }

    private fun pruneInFlightUpTo(renderedPtsUs: Long) {
        while (true) {
            val head = inFlightPts.peek() ?: break
            if (head <= renderedPtsUs) {
                inFlightPts.poll()
            } else {
                break
            }
        }
        // Safety cap against non-monotonic timestamp resets on stream restart.
        while (inFlightPts.size > 32) {
            inFlightPts.poll()
        }
    }

    private fun maybeRequestRfi() {
        val now = System.nanoTime()
        val prev = lastRfiAtNs.get()
        if (now - prev >= RFI_COOLDOWN_NS && lastRfiAtNs.compareAndSet(prev, now)) {
            onRequestRfi(lastFramePtsUs.get())
        }
    }

    /**
     * Tiered zero-reorder decoder setup:
     * 1. AOSP `FEATURE_LowLatency` + vendor zero-reorder extensions + max operating rate;
     * 2. Standard high operating rate (`120fps` clock hint);
     * 3. Bare minimal `MediaFormat` guaranteed to work on strict legacy OMX drivers.
     */
    private fun createConfiguredCodec(
        width: Int,
        height: Int,
        csd: ByteArray?,
    ): Pair<MediaCodec, String> {
        fun baseFormat() = MediaFormat.createVideoFormat(MediaFormat.MIMETYPE_VIDEO_AVC, width, height).apply {
            csd?.let { setByteBuffer("csd-0", ByteBuffer.wrap(it)) }
        }

        val probe = MediaCodec.createDecoderByType(MediaFormat.MIMETYPE_VIDEO_AVC)
        val codecName = probe.name
        val supportsLowLatency = Build.VERSION.SDK_INT >= Build.VERSION_CODES.R &&
            runCatching {
                probe.codecInfo
                    .getCapabilitiesForType(MediaFormat.MIMETYPE_VIDEO_AVC)
                    .isFeatureSupported(MediaCodecInfo.CodecCapabilities.FEATURE_LowLatency)
            }.getOrDefault(false)
        runCatching { probe.release() }

        // Tier 1: Full zero-reorder + vendor low-latency hints.
        runCatching {
            val mc = MediaCodec.createDecoderByType(MediaFormat.MIMETYPE_VIDEO_AVC)
            try {
                val fmt = baseFormat().apply {
                    if (supportsLowLatency) {
                        setInteger(MediaFormat.KEY_LOW_LATENCY, 1)
                    }
                    setFloat(MediaFormat.KEY_OPERATING_RATE, Short.MAX_VALUE.toFloat())
                    setInteger(MediaFormat.KEY_PRIORITY, 0)
                    // SoC-specific zero-reorder-buffer extensions (Moonlight / WebRTC set).
                    val lower = codecName.lowercase()
                    when {
                        "qcom" in lower || "qti" in lower -> {
                            setInteger("vendor.qti-ext-dec-low-latency.enable", 1)
                            setInteger("vendor.qti-ext-dec-picture-order.enable", 1)
                        }
                        "mtk" in lower || "mediatek" in lower -> {
                            setInteger("vdec-lowlatency", 1)
                            setInteger("vendor.mtk-ext-dec-low-latency.enable", 1)
                        }
                        "exynos" in lower || "sec" in lower -> {
                            setInteger("vendor.rtc-ext-dec-low-latency.enable", 1)
                        }
                        "hisi" in lower || "kirin" in lower -> {
                            setInteger("vendor.hisi-ext-low-latency-video-dec.video-scene-for-low-latency-req", 1)
                            setInteger("vendor.hisi-ext-low-latency-video-dec.video-scene-for-low-latency-rdy", -1)
                        }
                    }
                }
                mc.configure(fmt, surface, null, 0)
                mc.start()
                return mc to "tier1-zero-reorder(lowLatency=$supportsLowLatency)"
            } catch (e: Exception) {
                runCatching { mc.release() }
                throw e
            }
        }

        // Tier 2: Operating-rate boost without vendor extension keys.
        runCatching {
            val mc = MediaCodec.createDecoderByType(MediaFormat.MIMETYPE_VIDEO_AVC)
            try {
                val fmt = baseFormat().apply {
                    setFloat(MediaFormat.KEY_OPERATING_RATE, 120f)
                }
                mc.configure(fmt, surface, null, 0)
                mc.start()
                return mc to "tier2-operating-rate"
            } catch (e: Exception) {
                runCatching { mc.release() }
                throw e
            }
        }

        // Tier 3: Minimal CTS format; relies on host SPS VUI max_num_reorder_frames=0.
        val fallback = MediaCodec.createDecoderByType(MediaFormat.MIMETYPE_VIDEO_AVC)
        try {
            fallback.configure(baseFormat(), surface, null, 0)
            fallback.start()
            return fallback to "tier3-sps-vui-zero-reorder"
        } catch (e: Exception) {
            runCatching { fallback.release() }
            throw e
        }
    }

    fun stop() {
        running = false
        synchronized(slotLock) {
            pendingSlot = null
            latchedConfig = null
            slotLock.notifyAll()
        }
        feedThread?.join(300)
        drainThread?.join(300)
        feedThread = null
        drainThread = null
        codec?.let {
            runCatching { it.stop() }
            runCatching { it.release() }
        }
        codec = null
        inFlightPts.clear()
    }

    private companion object {
        const val TAG = "extraspace"
        const val INPUT_TIMEOUT_US = 8_000L
        const val DRAIN_TIMEOUT_US = 16_000L
        const val RFI_COOLDOWN_NS = 80_000_000L // 80 ms
    }
}
