package com.tvlinkin.phone

import android.Manifest
import android.annotation.SuppressLint
import android.app.Activity
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.content.pm.ServiceInfo
import android.content.res.Configuration
import android.hardware.display.DisplayManager
import android.hardware.display.VirtualDisplay
import android.media.AudioAttributes
import android.media.AudioFormat
import android.media.AudioPlaybackCaptureConfiguration
import android.media.AudioRecord
import android.media.MediaCodec
import android.media.MediaCodecInfo
import android.media.MediaFormat
import android.media.projection.MediaProjection
import android.media.projection.MediaProjectionManager
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.HandlerThread
import android.os.IBinder
import android.util.Log
import android.view.Surface
import android.view.WindowManager
import androidx.core.content.ContextCompat
import kotlin.math.max
import kotlin.math.roundToInt
import uniffi.cast_ffi.MirrorRequest

/**
 * 手機畫面鏡像（規格書 Phase 3）：MediaProjection → VirtualDisplay → MediaCodec 硬體編碼，
 * 聲音用 AudioPlaybackCapture 擷取 48 kHz 立體聲 PCM，一起交給 Rust 核心送到電視。
 */
class MirrorService : Service(), MirrorHooks {

    private lateinit var thread: HandlerThread
    private lateinit var handler: Handler
    private var projection: MediaProjection? = null
    private var display: VirtualDisplay? = null
    private var encoder: Encoder? = null
    private var audio: AudioPump? = null
    private var options = MirrorOptions()
    private var landscape = false
    @Volatile private var stopping = false

    /** 所有時間戳的共同起點（微秒，與 System.nanoTime 同一個時鐘）。 */
    private val baseUs = System.nanoTime() / 1000

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onCreate() {
        super.onCreate()
        CastController.init(this)
        thread = HandlerThread("tvlinkin-mirror").apply { start() }
        handler = Handler(thread.looper)
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        when (intent?.action) {
            ACTION_STOP -> {
                stop(null)
                return START_NOT_STICKY
            }
            ACTION_START -> {
                if (projection != null) return START_NOT_STICKY
                // Android 14 起必須先進入前景，才能取得 MediaProjection。
                startForegroundCompat()
                val code = intent.getIntExtra(EXTRA_CODE, Activity.RESULT_CANCELED)
                val data = intentData(intent)
                if (data == null) {
                    stop("沒有取得螢幕錄製權限。")
                    return START_NOT_STICKY
                }
                val mpm = getSystemService(MediaProjectionManager::class.java)
                val p = try {
                    mpm.getMediaProjection(code, data)
                } catch (e: Exception) {
                    Log.w(TAG, "getMediaProjection failed", e)
                    null
                }
                if (p == null) {
                    stop("沒有取得螢幕錄製權限。")
                    return START_NOT_STICKY
                }
                p.registerCallback(object : MediaProjection.Callback() {
                    override fun onStop() {
                        stop(null)
                    }
                }, handler)
                projection = p
                options = CastController.settings.options
                CastController.hooks = this
                handler.post { startPipeline() }
            }
        }
        return START_NOT_STICKY
    }

    @Suppress("DEPRECATION")
    private fun intentData(intent: Intent): Intent? =
        if (Build.VERSION.SDK_INT >= 33) {
            intent.getParcelableExtra(EXTRA_DATA, Intent::class.java)
        } else {
            intent.getParcelableExtra(EXTRA_DATA)
        }

    override fun onConfigurationChanged(newConfig: Configuration) {
        super.onConfigurationChanged(newConfig)
        // 旋轉手機：照新方向重新開始編碼，電視那邊也會換成新的尺寸。
        handler.post {
            if (projection != null && !stopping && screenIsLandscape() != landscape) restartVideo()
        }
    }

    // ---- 管線 ----

    private fun startPipeline() {
        val p = projection ?: return
        val size = captureSize()
        landscape = size.width > size.height
        val audioOk = options.audio && ContextCompat.checkSelfPermission(
            this, Manifest.permission.RECORD_AUDIO,
        ) == PackageManager.PERMISSION_GRANTED
        val mime = if (options.hevc && CastController.hevcAvailable()) MIME_HEVC else MIME_AVC
        val bitrate = options.bitrateMbps * 1_000_000
        // Opus 編碼器先建好；建不起來就照舊送 PCM。
        val opus = if (audioOk && options.opus && CastController.opusAvailable()) {
            try {
                OpusEncoder(SAMPLE_RATE, CHANNELS)
            } catch (e: Exception) {
                Log.w(TAG, "opus encoder unavailable", e)
                null
            }
        } else {
            null
        }

        // 先請電視準備好（會阻塞到電視開好媒體通道），再開始編碼，第一張影格就能送到。
        try {
            CastController.sender().startMirror(request(size, mime, bitrate, audioOk, opus != null))
        } catch (e: Exception) {
            Log.w(TAG, "startMirror failed", e)
            opus?.release()
            stop("電視沒有回應投射要求。")
            return
        }
        val enc = try {
            Encoder(size, mime, bitrate, options.fps)
        } catch (e: Exception) {
            Log.w(TAG, "encoder failed", e)
            opus?.release()
            stop("這支手機無法用這個畫質編碼，請把畫質調低再試一次。")
            return
        }
        encoder = enc
        display = p.createVirtualDisplay(
            "TVLinkIn",
            size.width,
            size.height,
            resources.displayMetrics.densityDpi,
            DisplayManager.VIRTUAL_DISPLAY_FLAG_AUTO_MIRROR,
            enc.surface,
            null,
            handler,
        )
        if (audioOk) {
            audio = AudioPump(p, opus).also { it.start() }
        }
        CastController.setMirroring(true, bitrate.toLong())
        refreshNotification(this)
    }

    private fun restartVideo() {
        val old = encoder ?: return
        val size = captureSize()
        landscape = size.width > size.height
        val mime = old.mime
        val bitrate = old.bitrate
        try {
            CastController.sender().startMirror(
                request(size, mime, bitrate, audio != null, audio?.opus != null),
            )
        } catch (e: Exception) {
            Log.w(TAG, "restart mirror failed", e)
            stop("旋轉畫面後電視沒有回應。")
            return
        }
        val enc = try {
            Encoder(size, mime, bitrate, options.fps)
        } catch (e: Exception) {
            stop("旋轉畫面後無法重新編碼。")
            return
        }
        display?.resize(size.width, size.height, resources.displayMetrics.densityDpi)
        display?.surface = enc.surface
        encoder = enc
        old.release()
    }

    private fun request(size: Size, mime: String, bitrate: Int, withAudio: Boolean, opus: Boolean) = MirrorRequest(
        width = size.width.toUInt(),
        height = size.height.toUInt(),
        fps = options.fps.toUInt(),
        videoMime = mime,
        bitrateBps = bitrate.toUInt(),
        audioSampleRate = if (withAudio) SAMPLE_RATE.toUInt() else null,
        audioChannels = if (withAudio) CHANNELS.toUByte() else null,
        audioMime = if (!withAudio) null else if (opus) OpusEncoder.MIME else "audio/raw",
    )

    private data class Size(val width: Int, val height: Int)

    @Suppress("DEPRECATION")
    private fun screenIsLandscape(): Boolean {
        val wm = getSystemService(WindowManager::class.java)
        return if (Build.VERSION.SDK_INT >= 30) {
            val b = wm.maximumWindowMetrics.bounds
            b.width() > b.height()
        } else {
            val m = android.util.DisplayMetrics()
            wm.defaultDisplay.getRealMetrics(m)
            m.widthPixels > m.heightPixels
        }
    }

    /** 依手機螢幕比例，把長邊縮到 720p / 1080p，寬高都對齊 16。 */
    @Suppress("DEPRECATION")
    private fun captureSize(): Size {
        val wm = getSystemService(WindowManager::class.java)
        val (w, h) = if (Build.VERSION.SDK_INT >= 30) {
            val b = wm.maximumWindowMetrics.bounds
            b.width() to b.height()
        } else {
            val m = android.util.DisplayMetrics()
            wm.defaultDisplay.getRealMetrics(m)
            m.widthPixels to m.heightPixels
        }
        val scale = minOf(1.0, options.longSide.toDouble() / max(w, h))
        fun align(v: Double) = max(16, (v / 16).roundToInt() * 16)
        return Size(align(w * scale), align(h * scale))
    }

    // ---- MirrorHooks（Rust 背景執行緒呼叫） ----

    override fun requestKeyframe() {
        encoder?.requestKeyframe()
    }

    override fun setBitrate(bps: Int) {
        encoder?.setBitrate(bps)
    }

    override fun stop(reason: String?) {
        if (stopping) return
        stopping = true
        handler.post {
            if (CastController.hooks === this) CastController.hooks = null
            audio?.stop()
            audio = null
            display?.release()
            display = null
            encoder?.release()
            encoder = null
            projection?.stop()
            projection = null
            try {
                CastController.sender().stopMirror()
            } catch (e: Exception) {
                Log.w(TAG, "stopMirror failed", e)
            }
            CastController.setMirroring(false)
            reason?.let { CastController.showMessage(it) }
            stopForeground(STOP_FOREGROUND_REMOVE)
            stopSelf()
        }
    }

    override fun onDestroy() {
        if (!stopping) stop(null)
        thread.quitSafely()
        super.onDestroy()
    }

    // ---- 通知 ----

    private fun startForegroundCompat() {
        startForeground(NOTIFICATION_ID, notification(this), ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PROJECTION)
    }

    // ---- 影像編碼 ----

    private inner class Encoder(size: Size, val mime: String, bitrateBps: Int, fps: Int) {
        private val codec: MediaCodec = MediaCodec.createEncoderByType(mime)
        val surface: Surface
        @Volatile var bitrate: Int = bitrateBps
            private set
        @Volatile private var running = true
        private var config: ByteArray? = null
        private val drain: Thread

        init {
            val format = MediaFormat.createVideoFormat(mime, size.width, size.height).apply {
                setInteger(MediaFormat.KEY_COLOR_FORMAT, MediaCodecInfo.CodecCapabilities.COLOR_FormatSurface)
                setInteger(MediaFormat.KEY_BIT_RATE, bitrateBps)
                setInteger(MediaFormat.KEY_FRAME_RATE, fps)
                setInteger(MediaFormat.KEY_I_FRAME_INTERVAL, 2)
                // 畫面沒變時仍每 100 ms 重送上一張，電視才不會以為斷線。
                setLong(MediaFormat.KEY_REPEAT_PREVIOUS_FRAME_AFTER, 100_000)
                setInteger(MediaFormat.KEY_PRIORITY, 0)
                setInteger(MediaFormat.KEY_MAX_B_FRAMES, 0)
                if (Build.VERSION.SDK_INT >= 30) setInteger(MediaFormat.KEY_LOW_LATENCY, 1)
                if (supportsCbr(mime)) {
                    setInteger(MediaFormat.KEY_BITRATE_MODE, MediaCodecInfo.EncoderCapabilities.BITRATE_MODE_CBR)
                }
            }
            codec.configure(format, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
            surface = codec.createInputSurface()
            codec.start()
            drain = Thread({ drainLoop() }, "tvlinkin-encoder").apply { start() }
        }

        private fun supportsCbr(mime: String): Boolean = try {
            codec.codecInfo.getCapabilitiesForType(mime).encoderCapabilities
                .isBitrateModeSupported(MediaCodecInfo.EncoderCapabilities.BITRATE_MODE_CBR)
        } catch (e: Exception) {
            false
        }

        private fun drainLoop() {
            val info = MediaCodec.BufferInfo()
            val sender = CastController.sender()
            while (running) {
                val index = try {
                    codec.dequeueOutputBuffer(info, 10_000)
                } catch (e: IllegalStateException) {
                    break
                }
                if (index < 0) continue
                val buf = codec.getOutputBuffer(index)
                if (buf != null && info.size > 0) {
                    val bytes = ByteArray(info.size)
                    buf.position(info.offset)
                    buf.get(bytes, 0, info.size)
                    val ts = (info.presentationTimeUs - baseUs).coerceAtLeast(0).toULong()
                    when {
                        info.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG != 0 -> {
                            config = bytes
                            sender.sendVideo(bytes, ts, false, true)
                        }
                        info.flags and MediaCodec.BUFFER_FLAG_KEY_FRAME != 0 -> {
                            // 每張關鍵影格前補送 SPS/PPS，電視中途重開也能馬上解碼。
                            config?.let { sender.sendVideo(it, ts, false, true) }
                            sender.sendVideo(bytes, ts, true, false)
                        }
                        else -> sender.sendVideo(bytes, ts, false, false)
                    }
                }
                try {
                    codec.releaseOutputBuffer(index, false)
                } catch (e: IllegalStateException) {
                    break
                }
            }
        }

        fun requestKeyframe() {
            if (!running) return
            try {
                codec.setParameters(Bundle().apply { putInt(MediaCodec.PARAMETER_KEY_REQUEST_SYNC_FRAME, 0) })
            } catch (e: IllegalStateException) {
                Log.w(TAG, "request sync frame failed", e)
            }
        }

        fun setBitrate(bps: Int) {
            if (!running) return
            bitrate = bps
            try {
                codec.setParameters(Bundle().apply { putInt(MediaCodec.PARAMETER_KEY_VIDEO_BITRATE, bps) })
                CastController.setMirroring(true, bps.toLong())
            } catch (e: IllegalStateException) {
                Log.w(TAG, "set bitrate failed", e)
            }
        }

        fun release() {
            running = false
            drain.join(500)
            try {
                codec.stop()
            } catch (e: IllegalStateException) {
                // 已經停了
            }
            codec.release()
            surface.release()
        }
    }

    // ---- 聲音擷取 ----

    private inner class AudioPump(projection: MediaProjection, val opus: OpusEncoder?) {
        private val record: AudioRecord?
        @Volatile private var running = true
        private var worker: Thread? = null

        init {
            record = createRecord(projection)
        }

        // 呼叫前已在 startPipeline 檢查過 RECORD_AUDIO 權限。
        @SuppressLint("MissingPermission")
        private fun createRecord(projection: MediaProjection): AudioRecord? =
            try {
                val capture = AudioPlaybackCaptureConfiguration.Builder(projection)
                    .addMatchingUsage(AudioAttributes.USAGE_MEDIA)
                    .addMatchingUsage(AudioAttributes.USAGE_GAME)
                    .addMatchingUsage(AudioAttributes.USAGE_UNKNOWN)
                    .build()
                val format = AudioFormat.Builder()
                    .setEncoding(AudioFormat.ENCODING_PCM_16BIT)
                    .setSampleRate(SAMPLE_RATE)
                    .setChannelMask(AudioFormat.CHANNEL_IN_STEREO)
                    .build()
                val min = AudioRecord.getMinBufferSize(
                    SAMPLE_RATE, AudioFormat.CHANNEL_IN_STEREO, AudioFormat.ENCODING_PCM_16BIT,
                )
                AudioRecord.Builder()
                    .setAudioFormat(format)
                    .setBufferSizeInBytes(max(min, CHUNK_BYTES * 8))
                    .setAudioPlaybackCaptureConfig(capture)
                    .build()
            } catch (e: Exception) {
                Log.w(TAG, "audio capture unavailable", e)
                null
            }

        fun start() {
            val r = record ?: return
            if (r.state != AudioRecord.STATE_INITIALIZED) return
            r.startRecording()
            worker = Thread({ loop(r) }, "tvlinkin-audio").apply { start() }
        }

        private fun loop(r: AudioRecord) {
            val sender = CastController.sender()
            val chunk = ByteArray(CHUNK_BYTES)
            var anchorUs = -1L
            var frames = 0L
            while (running) {
                var filled = 0
                while (filled < CHUNK_BYTES && running) {
                    val n = r.read(chunk, filled, CHUNK_BYTES - filled)
                    if (n <= 0) break
                    filled += n
                }
                if (filled < CHUNK_BYTES) continue
                val nowUs = System.nanoTime() / 1000 - baseUs
                // 以讀到的樣本數推算時間戳，偏離實際時間超過 50 ms 才重新對齊。
                var ts = anchorUs + frames * 1_000_000 / SAMPLE_RATE
                if (anchorUs < 0 || kotlin.math.abs(ts - (nowUs - CHUNK_US)) > 50_000) {
                    anchorUs = nowUs - CHUNK_US
                    frames = 0
                    ts = anchorUs
                }
                frames += CHUNK_FRAMES
                val pts = ts.coerceAtLeast(0)
                if (opus == null) {
                    sender.sendAudio(chunk.copyOf(), pts.toULong())
                } else {
                    for (packet in opus.encode(chunk, pts)) {
                        sender.sendAudio(packet.data, packet.ptsUs.coerceAtLeast(0).toULong())
                    }
                }
            }
        }

        fun stop() {
            running = false
            worker?.join(500)
            record?.let {
                try {
                    it.stop()
                } catch (e: IllegalStateException) {
                    // 沒在錄
                }
                it.release()
            }
            opus?.release()
        }
    }

    companion object {
        private const val TAG = "TVLinkIn"
        const val ACTION_START = "com.tvlinkin.phone.START"
        const val ACTION_STOP = "com.tvlinkin.phone.STOP"
        const val EXTRA_CODE = "code"
        const val EXTRA_DATA = "data"
        private const val CHANNEL_ID = "mirror"
        private const val NOTIFICATION_ID = 1

        private const val MIME_AVC = "video/avc"
        private const val MIME_HEVC = "video/hevc"
        private const val SAMPLE_RATE = 48_000
        private const val CHANNELS = 2
        private const val CHUNK_FRAMES = SAMPLE_RATE / 100 // 10 ms
        private const val CHUNK_BYTES = CHUNK_FRAMES * CHANNELS * 2
        private const val CHUNK_US = 10_000L

        fun start(context: Context, resultCode: Int, data: Intent) {
            val i = Intent(context, MirrorService::class.java)
                .setAction(ACTION_START)
                .putExtra(EXTRA_CODE, resultCode)
                .putExtra(EXTRA_DATA, data)
            ContextCompat.startForegroundService(context, i)
        }

        fun stop(context: Context) {
            context.startService(Intent(context, MirrorService::class.java).setAction(ACTION_STOP))
        }

        /** 連線狀態改變時更新通知文字（只在投射中才有通知）。 */
        fun refreshNotification(context: Context) {
            if (!CastController.state.value.mirroring) return
            context.getSystemService(NotificationManager::class.java)
                .notify(NOTIFICATION_ID, notification(context))
        }

        private fun notification(context: Context): Notification {
            val nm = context.getSystemService(NotificationManager::class.java)
            if (nm.getNotificationChannel(CHANNEL_ID) == null) {
                nm.createNotificationChannel(
                    NotificationChannel(CHANNEL_ID, "螢幕投射", NotificationManager.IMPORTANCE_LOW),
                )
            }
            val text = when (val link = CastController.state.value.link) {
                is Link.Connected -> "正在投射至 ${link.tv.deviceName}"
                is Link.Reconnecting -> "和 ${link.tv.deviceName} 的連線中斷，正在重新連線…"
                else -> "正在準備投射…"
            }
            val open = PendingIntent.getActivity(
                context, 0,
                Intent(context, MainActivity::class.java).addFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP),
                PendingIntent.FLAG_IMMUTABLE,
            )
            val stop = PendingIntent.getService(
                context, 1,
                Intent(context, MirrorService::class.java).setAction(ACTION_STOP),
                PendingIntent.FLAG_IMMUTABLE,
            )
            return Notification.Builder(context, CHANNEL_ID)
                .setSmallIcon(R.drawable.ic_cast)
                .setContentTitle("TVLinkIn")
                .setContentText(text)
                .setContentIntent(open)
                .setOngoing(true)
                .addAction(Notification.Action.Builder(null as android.graphics.drawable.Icon?, "停止", stop).build())
                .build()
        }
    }
}
