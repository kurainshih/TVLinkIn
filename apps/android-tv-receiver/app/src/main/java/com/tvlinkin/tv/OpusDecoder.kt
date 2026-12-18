package com.tvlinkin.tv

import android.media.MediaCodec
import android.media.MediaCodecList
import android.media.MediaFormat
import java.nio.ByteBuffer
import java.nio.ByteOrder

/**
 * 鏡像聲音的 Opus 解碼（規格書 3.3）：每個封包是一個完整的 Opus 封包，
 * 用系統的 MediaCodec 解成 48 kHz 的 16-bit PCM，再交給 AudioTrack。
 */
class OpusDecoder(private val channels: Int) {
    /** 一段解好的聲音。 */
    class Pcm(val data: ByteArray, val ptsUs: Long)

    private val codec: MediaCodec = MediaCodec.createDecoderByType(MIME).apply {
        val format = MediaFormat.createAudioFormat(MIME, SAMPLE_RATE, channels)
        format.setByteBuffer("csd-0", opusHead(channels))
        format.setByteBuffer("csd-1", nanos(0))
        format.setByteBuffer("csd-2", nanos(SEEK_PREROLL_NS))
        configure(format, null, null, 0)
        start()
    }
    private val info = MediaCodec.BufferInfo()

    /** 送進一個 Opus 封包，回傳目前已經解好的聲音（可能是空的）。 */
    fun decode(packet: ByteArray, ptsUs: Long): List<Pcm> {
        val index = codec.dequeueInputBuffer(INPUT_TIMEOUT_US)
        if (index >= 0) {
            val buf = codec.getInputBuffer(index)!!
            buf.clear()
            buf.put(packet)
            codec.queueInputBuffer(index, 0, packet.size, ptsUs, 0)
        }
        val out = mutableListOf<Pcm>()
        while (true) {
            val o = codec.dequeueOutputBuffer(info, 0)
            if (o < 0) {
                if (o == MediaCodec.INFO_TRY_AGAIN_LATER) break
                continue // 格式變更等，繼續取
            }
            if (info.size > 0) {
                val buf = codec.getOutputBuffer(o)!!
                buf.position(info.offset)
                buf.limit(info.offset + info.size)
                val data = ByteArray(info.size)
                buf.get(data)
                out += Pcm(data, info.presentationTimeUs)
            }
            codec.releaseOutputBuffer(o, false)
        }
        return out
    }

    fun release() {
        try {
            codec.stop()
        } catch (_: Exception) {
        }
        codec.release()
    }

    companion object {
        const val MIME = MediaFormat.MIMETYPE_AUDIO_OPUS
        /** Android 的 Opus 解碼器一律輸出 48 kHz。 */
        const val SAMPLE_RATE = 48_000
        private const val SEEK_PREROLL_NS = 80_000_000L
        private const val INPUT_TIMEOUT_US = 20_000L

        /** 這台電視有沒有 Opus 解碼器。 */
        fun supported(): Boolean =
            MediaCodecList(MediaCodecList.REGULAR_CODECS).codecInfos.any { info ->
                !info.isEncoder && info.supportedTypes.any { it.equals(MIME, ignoreCase = true) }
            }

        /** RFC 7845 的 OpusHead：版本 1、沒有 pre-skip、聲道對應 0。 */
        private fun opusHead(channels: Int): ByteBuffer =
            ByteBuffer.allocate(19).order(ByteOrder.LITTLE_ENDIAN).apply {
                put("OpusHead".toByteArray(Charsets.US_ASCII))
                put(1)
                put(channels.toByte())
                putShort(0) // pre-skip
                putInt(SAMPLE_RATE)
                putShort(0) // output gain
                put(0) // mapping family
                flip()
            }

        private fun nanos(value: Long): ByteBuffer =
            ByteBuffer.allocate(8).order(ByteOrder.nativeOrder()).apply {
                putLong(value)
                flip()
            }
    }
}
