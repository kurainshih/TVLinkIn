package com.tvlinkin.phone

import android.media.MediaCodec
import android.media.MediaCodecList
import android.media.MediaFormat

/**
 * 把擷取到的 48 kHz 立體聲 PCM 用系統的 MediaCodec 壓成 Opus（規格書 3.3），
 * 每個輸出就是一個 Opus 封包，直接用 `sendAudio` 送出。約 128 kbps，比 PCM 省十倍以上。
 */
class OpusEncoder(sampleRate: Int, channels: Int) {
    /** 一個 Opus 封包。 */
    class Packet(val data: ByteArray, val ptsUs: Long)

    private val codec: MediaCodec = MediaCodec.createEncoderByType(MIME).apply {
        val format = MediaFormat.createAudioFormat(MIME, sampleRate, channels)
        format.setInteger(MediaFormat.KEY_BIT_RATE, BITRATE_BPS)
        configure(format, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
        start()
    }
    private val info = MediaCodec.BufferInfo()

    /** 送進一段 PCM，回傳目前已經壓好的封包（可能是空的）。 */
    fun encode(pcm: ByteArray, ptsUs: Long): List<Packet> {
        var offset = 0
        val out = mutableListOf<Packet>()
        while (offset < pcm.size) {
            val index = codec.dequeueInputBuffer(INPUT_TIMEOUT_US)
            if (index < 0) break // 編碼器塞住了，這段丟掉
            val buf = codec.getInputBuffer(index)!!
            buf.clear()
            val n = minOf(buf.remaining(), pcm.size - offset)
            buf.put(pcm, offset, n)
            codec.queueInputBuffer(index, 0, n, ptsUs, 0)
            offset += n
            drain(out)
        }
        drain(out)
        return out
    }

    private fun drain(out: MutableList<Packet>) {
        while (true) {
            val o = codec.dequeueOutputBuffer(info, 0)
            if (o < 0) {
                if (o == MediaCodec.INFO_TRY_AGAIN_LATER) return
                continue
            }
            // 開頭的 OpusHead 等設定資料不送，電視自己會產生。
            val config = info.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG != 0
            if (!config && info.size > 0) {
                val buf = codec.getOutputBuffer(o)!!
                buf.position(info.offset)
                buf.limit(info.offset + info.size)
                val data = ByteArray(info.size)
                buf.get(data)
                out += Packet(data, info.presentationTimeUs)
            }
            codec.releaseOutputBuffer(o, false)
        }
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
        private const val BITRATE_BPS = 128_000
        private const val INPUT_TIMEOUT_US = 10_000L

        /** 這支手機有沒有 Opus 編碼器（Android 10 起內建）。 */
        fun supported(): Boolean =
            MediaCodecList(MediaCodecList.REGULAR_CODECS).codecInfos.any { info ->
                info.isEncoder && info.supportedTypes.any { it.equals(MIME, ignoreCase = true) }
            }
    }
}
