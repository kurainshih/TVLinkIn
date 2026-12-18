package com.tvlinkin.tv

import android.media.AudioAttributes
import android.media.AudioFormat
import android.media.AudioTimestamp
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
 * - 影像：從 Rust 取 Annex-B 封包，直接餵給 MediaCodec 硬體解碼。
 * - 聲音：16-bit PCM 直接交給低延遲的 AudioTrack；Opus 先用 [OpusDecoder] 解成 PCM。
 * - 影音同步（規格書 Phase 4，±30 ms）：以聲音實際播到的時間點當時鐘，
 *   用 `releaseOutputBuffer(index, renderTimeNs)` 讓每張畫面在對應的聲音播出時才顯示。
 *   沒有聲音時解完立刻顯示，延遲最低。聲音緩衝堆太多時丟掉一些，避免越拖越慢。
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

    /** 聲音時鐘：在 [clockNanos]（System.nanoTime）時，喇叭正在播 [clockPtsUs] 的聲音。 */
    private class AudioClock(val clockPtsUs: Long, val clockNanos: Long)

    @Volatile private var audioClock: AudioClock? = null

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
            val frame = receiver.nextVideoFrame(VIDEO_POLL_MS)
            if (frame == null) {
                drain(codec, info)
                continue
            }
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
                index >= 0 -> codec.releaseOutputBuffer(index, renderTimeNs(info.presentationTimeUs))
                index == MediaCodec.INFO_OUTPUT_FORMAT_CHANGED -> reportSize(codec.outputFormat)
                else -> return
            }
        }
    }

    /** 這張畫面應該在什麼時候顯示（System.nanoTime）。 */
    private fun renderTimeNs(ptsUs: Long): Long {
        val now = System.nanoTime()
        val clock = audioClock ?: return now
        // 聲音時鐘太舊（例如聲音斷了）就不等，直接顯示。
        if (now - clock.clockNanos > CLOCK_STALE_NS) return now
        val target = clock.clockNanos + (ptsUs - clock.clockPtsUs) * 1_000
        val wait = target - now
        return when {
            // 已經晚了：馬上顯示，不丟畫面。
            wait <= 0 -> now
            // 要等太久代表時間對不上（例如發送端重開），不要讓畫面卡住。
            wait > MAX_VIDEO_WAIT_NS -> now
            else -> target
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

    private fun runAudio(rate: Int, channels: Int) {
        val opus = if (config.audioMime == OpusDecoder.MIME) {
            try {
                OpusDecoder(channels)
            } catch (e: Exception) {
                Log.w(TAG, "cannot create Opus decoder", e)
                return
            }
        } else {
            null
        }
        try {
            playAudio(if (opus != null) OpusDecoder.SAMPLE_RATE else rate, channels, opus)
        } finally {
            opus?.release()
        }
    }

    private fun playAudio(sampleRate: Int, channels: Int, opus: OpusDecoder?) {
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
            val bytesPerFrame = channels * 2
            val ts = AudioTimestamp()
            var framesWritten = 0L
            var dropping = false
            while (running) {
                val frame: MediaFrame = receiver.nextAudioFrame(POLL_MS) ?: continue
                // Opus 就算要丟也得先解，解碼器的狀態才會連續。
                val chunks = opus?.decode(frame.data, frame.timestampUs.toLong())
                    ?: listOf(OpusDecoder.Pcm(frame.data, frame.timestampUs.toLong()))
                for (pcm in chunks) {
                    val played = playedFrames(track, ts)
                    val buffered = framesWritten - played
                    // 緩衝超過上限就丟，降回下限才繼續寫，讓延遲維持在低檔。
                    if (buffered > sampleRate * MAX_AUDIO_BUFFER_MS / 1000) dropping = true
                    if (dropping && buffered <= sampleRate * TARGET_AUDIO_BUFFER_MS / 1000) dropping = false
                    if (dropping) continue
                    track.write(pcm.data, 0, pcm.data.size, AudioTrack.WRITE_BLOCKING)
                    framesWritten += pcm.data.size / bytesPerFrame
                    updateClock(track, ts, pcm, bytesPerFrame, sampleRate, framesWritten)
                }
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

    /** 喇叭已經播出的樣本數。 */
    private fun playedFrames(track: AudioTrack, ts: AudioTimestamp): Long =
        if (track.getTimestamp(ts)) {
            // 時間戳之後又過了一點時間，補上這段已經播掉的量。
            ts.framePosition + (System.nanoTime() - ts.nanoTime) * track.sampleRate / 1_000_000_000L
        } else {
            track.playbackHeadPosition.toLong() and 0xFFFFFFFFL
        }

    /** 依剛寫進去的封包，推算現在喇叭正在播的時間點。 */
    private fun updateClock(
        track: AudioTrack,
        ts: AudioTimestamp,
        pcm: OpusDecoder.Pcm,
        bytesPerFrame: Int,
        sampleRate: Int,
        framesWritten: Long,
    ) {
        val now = System.nanoTime()
        val endPtsUs = pcm.ptsUs + pcm.data.size / bytesPerFrame * 1_000_000L / sampleRate
        val pending = (framesWritten - playedFrames(track, ts)).coerceAtLeast(0)
        val playingPts = endPtsUs - pending * 1_000_000L / sampleRate
        audioClock = AudioClock(playingPts, now)
    }

    companion object {
        private const val TAG = "TVLinkIn"
        private const val POLL_MS: UInt = 100u
        private const val VIDEO_POLL_MS: UInt = 10u
        /** 聲音緩衝超過這個量就開始丟。 */
        private const val MAX_AUDIO_BUFFER_MS = 150
        /** 丟到剩這個量再繼續寫。 */
        private const val TARGET_AUDIO_BUFFER_MS = 60
        private const val CLOCK_STALE_NS = 300_000_000L
        private const val MAX_VIDEO_WAIT_NS = 250_000_000L
    }
}
