package io.github.tymonoman.extraspace

import java.io.DataInputStream
import java.io.IOException
import java.io.InputStream
import java.io.OutputStream
import java.nio.ByteBuffer
import java.nio.ByteOrder

/**
 * Wire protocol, mirroring `xs-proto` on the host.
 *
 * Both sides must agree byte for byte. The magic number in every header means a
 * mismatch fails loudly on the first frame instead of quietly decoding garbage,
 * so if you change anything here, change `crates/xs-proto/src/lib.rs` too.
 */
object Protocol {
    /** Reads as the ASCII bytes `XSPA` little-endian. */
    const val MAGIC: Int = 0x41505358
    const val HEADER_LEN: Int = 20
    const val MAX_PAYLOAD: Int = 16 * 1024 * 1024
    const val VERSION: Int = 2
    const val DISCOVERY_MAGIC = "XSPA_DISCOVER"

    object Ports {
        const val CONTROL = 27183
        const val VIDEO = 27184
        const val CAMERA = 27185
        const val POWER = 27186
        const val DISCOVERY = 27187
    }

    object Channel {
        const val CONTROL: Byte = 0
        const val TOUCH: Byte = 1
        const val VIDEO_DOWN: Byte = 2
        const val CAMERA_UP: Byte = 3
        const val POWER: Byte = 4
    }

    object Flags {
        const val KEYFRAME: Short = 1
        const val CODEC_CONFIG: Short = 2
        const val INTRA_REFRESH: Short = 4
        const val DISCONTINUITY: Short = 8
    }

    object ControlKind {
        const val HELLO: Byte = 0
        const val VIDEO_CONFIG: Byte = 1
        const val STATS: Byte = 2
        const val CAMERA_CONTROL: Byte = 3
        const val PING: Byte = 4
        const val PONG: Byte = 5
        const val ERROR: Byte = 6
        const val RFI: Byte = 7
        const val TOUCH_CONTROL: Byte = 8
    }

    object TouchAction {
        const val DOWN: Byte = 0
        const val MOTION: Byte = 1
        const val UP: Byte = 2
    }

    object PowerKind {
        const val STATE_SYNC: Byte = 0
        const val HOST_LOCKED: Byte = 1
        const val HOST_UNLOCKED: Byte = 2
        const val HOST_SUSPEND: Byte = 3
        const val HOST_RESUME: Byte = 4
        const val TABLET_SLEEP: Byte = 5
        const val TABLET_WAKE: Byte = 6
        const val TABLET_LOCKED: Byte = 7
        const val TABLET_UNLOCKED: Byte = 8
    }

    /** Abstract socket names; must match `sockets` in `xs-transport`. */
    object Sockets {
        const val CONTROL = "extraspace-control"
        const val VIDEO = "extraspace-video"
        const val CAMERA = "extraspace-camera"
        const val POWER = "extraspace-power"
    }
}

data class PowerEventData(
    val unixTimeMs: Long,
    val monotonicUs: Long,
    val locked: Boolean,
    val sleeping: Boolean,
    val allowSleep: Boolean,
    val reason: String,
)

data class FrameHeader(
    val channel: Byte,
    val kind: Byte,
    val flags: Short,
    val length: Int,
    val ptsUs: Long,
)

class ProtocolException(message: String) : IOException(message)

/** Reads length-prefixed frames from a stream. Not thread-safe; one per socket. */
class FrameReader(input: InputStream) {
    private val stream = DataInputStream(input.buffered(128 * 1024))
    private val headerBuf = ByteArray(Protocol.HEADER_LEN)
    private val headerView = ByteBuffer.wrap(headerBuf).order(ByteOrder.LITTLE_ENDIAN)

    fun readHeader(): FrameHeader {
        stream.readFully(headerBuf)
        headerView.clear()
        val magic = headerView.int
        if (magic != Protocol.MAGIC) {
            throw ProtocolException(
                "bad magic 0x${magic.toUInt().toString(16)} - host/app protocol mismatch " +
                    "or a desynced stream"
            )
        }
        val channel = headerView.get()
        val kind = headerView.get()
        val flags = headerView.short
        val length = headerView.int
        val ptsUs = headerView.long
        if (length < 0 || length > Protocol.MAX_PAYLOAD) {
            throw ProtocolException("payload of $length bytes is out of range")
        }
        return FrameHeader(channel, kind, flags, length, ptsUs)
    }

    /** Reads a payload into [dest], which must be at least [FrameHeader.length] long. */
    fun readPayload(header: FrameHeader, dest: ByteArray) {
        if (header.length > 0) stream.readFully(dest, 0, header.length)
    }

    fun readPayload(header: FrameHeader): ByteArray {
        val buf = ByteArray(header.length)
        readPayload(header, buf)
        return buf
    }
}

/** Writes frames to a stream. Synchronised: several producers share one socket. */
class FrameWriter(output: OutputStream) {
    private val stream = output.buffered(64 * 1024)
    private val headerBuf = ByteArray(Protocol.HEADER_LEN)
    private val headerView = ByteBuffer.wrap(headerBuf).order(ByteOrder.LITTLE_ENDIAN)

    @Synchronized
    fun write(
        channel: Byte,
        kind: Byte,
        flags: Short,
        ptsUs: Long,
        payload: ByteArray,
        length: Int = payload.size,
        flush: Boolean = true,
    ) {
        headerView.clear()
        headerView.putInt(Protocol.MAGIC)
        headerView.put(channel)
        headerView.put(kind)
        headerView.putShort(flags)
        headerView.putInt(length)
        headerView.putLong(ptsUs)
        stream.write(headerBuf)
        if (length > 0) stream.write(payload, 0, length)
        if (flush) stream.flush()
    }

    @Synchronized
    fun flush() {
        stream.flush()
    }
}

/**
 * A single touch point. Fixed 21-byte encoding rather than JSON: these arrive at
 * up to 240 Hz per finger and parse/allocation cost matters.
 */
data class TouchEvent(val action: Byte, val slot: Int, val x: Double, val y: Double) {
    fun encodeInto(dest: ByteArray, view: ByteBuffer) {
        view.clear()
        view.put(action)
        view.putInt(slot)
        view.putDouble(x)
        view.putDouble(y)
    }

    companion object {
        const val TOUCH_PAYLOAD_LEN = 21
    }
}
