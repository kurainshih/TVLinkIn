package com.tvlinkin.tv

import android.media.AudioAttributes
import android.media.AudioFormat
import android.media.AudioTrack
import android.media.MediaCodec
import android.media.MediaFormat
import android.os.Build
import android.util.Log
import android.view.Surface
import uniffi.cast_ffi.CastReceiver
import uniffi.cast_ffi.MediaFrame
import uniffi.cast_ffi.MirrorConfig

/**
 * 即時鏡像播放（規格書 4.4）：
 * - 影像：從 Rust 取 Annex-B 封包，直接餵給 MediaCodec 硬體解碼，解完立刻畫到 Surface。
 * - 聲音：16-bit PCM 交給低延遲的 AudioTrack。
 *
 * 兩條都是背景執行緒，用 `nextVideoFrame` / `nextAudioFrame` 的逾時輪詢，
 * 所以 [release] 之後最多 100 ms 就會結束。
 */
class MirrorPlayer(
    private val receiver: CastReceiver,
    private val config: MirrorConfig,
    /** 解碼器回報實際畫面大小時呼叫（背景執行緒）。 */
    private val onVideoSize: (Int, Int) -> Unit,
) {
    @Volatile private var running = true
    private var videoThread: Thread? = null
    private val audioThread: Thread? = config.audioSampleRate?.let { rate ->
        Thread({ runAudio(rate.toInt(), (config.audioChannels ?: 2u).toInt()) }, "mirror-audio")
            .apply { start() }
    }

    /** 最近一次的 SPS/PPS；重建解碼器時要先送它。 */
    @Volatile private var lastCodecConfig: ByteArray? = null

    @Synchronized
    fun attach(surface: Surface) {
        detach()
        val thread = Thread({ runVideo(surface) }, "mirror-video")
        videoThread = thread
        thread.start()
    }

    @Synchronized
    fun detach() {
        val thread = videoThread ?: return
        videoThread = null
        thread.interrupt()
        thread.join(1_000)
    }

    fun release() {
        running = false
        detach()
        audioThread?.join(1_000)
    }

    // ---- 影像 ----

    private fun runVideo(surface: Surface) {
        // 解碼器出錯時（例如解析度改變後硬體不支援）重建一次再試。
        while (running && !Thread.currentThread().isInterrupted) {
            var codec: MediaCodec? = null
            try {
                codec = createDecoder(surface)
                decodeLoop(codec)
            } catch (e: InterruptedException) {
                return
            } catch (e: Exception) {
                Log.w(TAG, "video decoder failed, restarting", e)
                try {
                    Thread.sleep(200)
                } catch (_: InterruptedException) {
                    return
                }
            } finally {
                try {
                    codec?.stop()
                } catch (_: Exception) {
                }
                codec?.release()
            }
        }
    }

    private fun decodeLoop(codec: MediaCodec) {
        val info = MediaCodec.BufferInfo()
        var waitingKeyframe = true
        // 新的解碼器：先補上次的 SPS/PPS，並請發送端馬上送關鍵影格。
        lastCodecConfig?.let {
            queue(codec, it, 0, MediaCodec.BUFFER_FLAG_CODEC_CONFIG)
            receiver.requestKeyframe()
        }
        while (running && !Thread.currentThread().isInterrupted) {
            val frame = receiver.nextVideoFrame(POLL_MS) ?: continue
            if (frame.codecConfig) {
                lastCodecConfig = frame.data
                queue(codec, frame.data, frame.timestampUs.toLong(), MediaCodec.BUFFER_FLAG_CODEC_CONFIG)
                continue
            }
            if (waitingKeyframe && !frame.keyframe) continue
            waitingKeyframe = false
            val flags = if (frame.keyframe) MediaCodec.BUFFER_FLAG_KEY_FRAME else 0
            queue(codec, frame.data, frame.timestampUs.toLong(), flags)
            drain(codec, info)
        }
    }

    private fun createDecoder(surface: Surface): MediaCodec {
        val format = MediaFormat.createVideoFormat(
            config.videoMime,
            config.width.toInt(),
            config.height.toInt(),
        ).apply {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                setInteger(MediaFormat.KEY_LOW_LATENCY, 1)
            }
            setInteger(MediaFormat.KEY_PRIORITY, 0) // 即時
            setInteger(MediaFormat.KEY_OPERATING_RATE, config.fps.toInt().coerceAtLeast(30))
        }
        val codec = MediaCodec.createDecoderByType(config.videoMime)
        codec.configure(format, surface, null, 0)
        codec.start()
        return codec
    }

    private fun queue(codec: MediaCodec, data: ByteArray, ptsUs: Long, flags: Int) {
        val info = MediaCodec.BufferInfo()
        while (true) {
            val index = codec.dequeueInputBuffer(10_000)
            if (index >= 0) {
                val buf = codec.getInputBuffer(index) ?: return
                buf.clear()
                if (data.size > buf.capacity()) {
                    Log.w(TAG, "frame ${data.size} B larger than input buffer ${buf.capacity()} B")
                    codec.queueInputBuffer(index, 0, 0, ptsUs, 0)
                    return
                }
                buf.put(data)
                codec.queueInputBuffer(index, 0, data.size, ptsUs, flags)
                return
            }
            // 輸入滿了：先把輸出拿掉才有位子。
            drain(codec, info)
            if (Thread.currentThread().isInterrupted) throw InterruptedException()
        }
    }

    private fun drain(codec: MediaCodec, info: MediaCodec.BufferInfo) {
        while (true) {
            val index = codec.dequeueOutputBuffer(info, 0)
            when {
                index >= 0 -> codec.releaseOutputBuffer(index, true)
                index == MediaCodec.INFO_OUTPUT_FORMAT_CHANGED -> reportSize(codec.outputFormat)
                else -> return
            }
        }
    }

    private fun reportSize(format: MediaFormat) {
        var w = format.getInteger(MediaFormat.KEY_WIDTH)
        var h = format.getInteger(MediaFormat.KEY_HEIGHT)
        if (format.containsKey("crop-right") && format.containsKey("crop-left")) {
            w = format.getInteger("crop-right") - format.getInteger("crop-left") + 1
        }
        if (format.containsKey("crop-bottom") && format.containsKey("crop-top")) {
            h = format.getInteger("crop-bottom") - format.getInteger("crop-top") + 1
        }
        if (w > 0 && h > 0) onVideoSize(w, h)
    }

    // ---- 聲音 ----

    private fun runAudio(sampleRate: Int, channels: Int) {
        val mask = if (channels == 1) AudioFormat.CHANNEL_OUT_MONO else AudioFormat.CHANNEL_OUT_STEREO
        val minBuffer = AudioTrack.getMinBufferSize(sampleRate, mask, AudioFormat.ENCODING_PCM_16BIT)
        // 至少 40 ms，避免斷音；再多就是延遲。
        val bytesPer10Ms = sampleRate / 100 * channels * 2
        val track = try {
            AudioTrack.Builder()
                .setAudioAttributes(
                    AudioAttributes.Builder()
                        .setUsage(AudioAttributes.USAGE_MEDIA)
                        .setContentType(AudioAttributes.CONTENT_TYPE_MOVIE)
                        .build()
                )
                .setAudioFormat(
                    AudioFormat.Builder()
                        .setSampleRate(sampleRate)
                        .setChannelMask(mask)
                        .setEncoding(AudioFormat.ENCODING_PCM_16BIT)
                        .build()
                )
                .setBufferSizeInBytes(maxOf(minBuffer, bytesPer10Ms * 4))
                .setTransferMode(AudioTrack.MODE_STREAM)
                .setPerformanceMode(AudioTrack.PERFORMANCE_MODE_LOW_LATENCY)
                .build()
        } catch (e: Exception) {
            Log.w(TAG, "cannot create AudioTrack", e)
            return
        }
        try {
            track.play()
            while (running) {
                val frame: MediaFrame = receiver.nextAudioFrame(POLL_MS) ?: continue
                track.write(frame.data, 0, frame.data.size, AudioTrack.WRITE_BLOCKING)
            }
        } catch (e: Exception) {
            Log.w(TAG, "audio playback failed", e)
        } finally {
            try {
                track.stop()
            } catch (_: Exception) {
            }
            track.release()
        }
    }

    companion object {
        private const val TAG = "TVLinkIn"
        private const val POLL_MS: UInt = 100u
    }
}
