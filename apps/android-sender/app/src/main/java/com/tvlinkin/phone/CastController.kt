package com.tvlinkin.phone

import android.content.Context
import android.media.MediaCodecList
import android.net.Uri
import android.net.wifi.WifiManager
import android.provider.OpenableColumns
import android.util.Log
import java.util.concurrent.CompletableFuture
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update
import uniffi.cast_ffi.CastException
import uniffi.cast_ffi.CastSender
import uniffi.cast_ffi.ConnectedTv
import uniffi.cast_ffi.PlaybackInfo
import uniffi.cast_ffi.PlayerState
import uniffi.cast_ffi.RemoteCommand
import uniffi.cast_ffi.SenderListener
import uniffi.cast_ffi.TvDevice

/** 連線狀態。 */
sealed interface Link {
    data object Idle : Link
    data class Connecting(val name: String) : Link
    data class Connected(val tv: ConnectedTv, val codecs: List<String>) : Link
    data class Reconnecting(val tv: ConnectedTv, val codecs: List<String>) : Link
}

/** 推送到電視的影片（規格書 3.3 模式 B），手機當遙控器。 */
data class Playback(
    val title: String,
    val state: PlayerState = PlayerState.BUFFERING,
    val positionMs: Long = 0,
    val durationMs: Long? = null,
    val volume: Int = 100,
)

/** 電視要求輸入 PIN。 */
data class PinPrompt(val attemptsLeft: Int, val retry: Boolean)

data class UiState(
    val devices: List<TvDevice> = emptyList(),
    val discovering: Boolean = false,
    val link: Link = Link.Idle,
    val pin: PinPrompt? = null,
    val mirroring: Boolean = false,
    val bitrateBps: Long = 0,
    val playback: Playback? = null,
    val message: String? = null,
)

/** 鏡像服務註冊進來，接收「送關鍵影格」「改碼率」「停止」的要求。 */
interface MirrorHooks {
    fun requestKeyframe()
    fun setBitrate(bps: Int)
    fun stop(reason: String?)
}

/**
 * 全 App 共用的發送端（規格書 Phase 3）：找電視、連線、PIN 配對、自動重連都在 Rust 核心裡，
 * 這裡把結果轉成 UI 狀態，並把碼率 / 關鍵影格要求轉給 [MirrorService]。
 */
object CastController : SenderListener {
    private const val TAG = "TVLinkIn"

    private lateinit var app: Context
    lateinit var settings: PhoneSettings
        private set
    private var sender: CastSender? = null
    private var multicastLock: WifiManager.MulticastLock? = null
    private val worker = Executors.newSingleThreadExecutor { r -> Thread(r, "tvlinkin-control") }

    private val _state = MutableStateFlow(UiState())
    val state: StateFlow<UiState> = _state.asStateFlow()

    @Volatile private var pinReply: CompletableFuture<String?>? = null
    @Volatile var hooks: MirrorHooks? = null

    @Synchronized
    fun init(context: Context) {
        if (sender != null) return
        app = context.applicationContext
        settings = PhoneSettings(app)
        sender = CastSender(settings.deviceId, settings.deviceName, this)
    }

    fun sender(): CastSender = checkNotNull(sender) { "CastController.init 尚未呼叫" }

    // ---- 搜尋 ----

    fun startDiscovery() {
        if (_state.value.discovering) return
        val wifi = app.getSystemService(Context.WIFI_SERVICE) as WifiManager
        multicastLock = wifi.createMulticastLock("tvlinkin-mdns").apply {
            setReferenceCounted(false)
            acquire()
        }
        try {
            sender().startDiscovery()
            _state.update { it.copy(discovering = true) }
        } catch (e: CastException) {
            Log.w(TAG, "discovery failed", e)
            _state.update { it.copy(message = "找不到網路，請確認手機已連上 Wi-Fi。") }
        }
    }

    fun stopDiscovery() {
        sender?.stopDiscovery()
        multicastLock?.release()
        multicastLock = null
        _state.update { it.copy(discovering = false) }
    }

    // ---- 連線 ----

    fun connect(device: TvDevice) = connect(device.address, device.deviceName, device.deviceId, device.codecs)

    /** 手動輸入電視畫面上顯示的「位址 · 埠」。 */
    fun connectManual(address: String) {
        val addr = address.trim().replace(" ", "").replace("·埠", ":").replace("·", ":")
        if (!Regex("^[0-9.]+:[0-9]{1,5}$").matches(addr)) {
            _state.update { it.copy(message = "請照電視畫面輸入，例如 192.168.1.20:41234。") }
            return
        }
        connect(addr, addr, null, listOf("h264"))
    }

    private fun connect(address: String, name: String, tvId: String?, codecs: List<String>) {
        if (_state.value.link !is Link.Idle) return
        _state.update { it.copy(link = Link.Connecting(name), message = null) }
        worker.execute {
            try {
                val tv = sender().connect(address, tvId?.let { settings.token(it) })
                settings.setToken(tv.deviceId, tv.token)
                // 握手時電視就會說它支援哪些格式；舊版電視沒說時才用掃描結果。
                val known = tv.codecs.ifEmpty {
                    _state.value.devices.firstOrNull { it.deviceId == tv.deviceId }?.codecs ?: codecs
                }
                _state.update { it.copy(link = Link.Connected(tv, known), pin = null) }
            } catch (e: CastException) {
                Log.w(TAG, "connect failed", e)
                _state.update { it.copy(link = Link.Idle, pin = null, message = connectError(e)) }
            }
        }
    }

    fun disconnect() {
        hooks?.stop(null)
        worker.execute { sender().disconnect() }
        _state.update { it.copy(link = Link.Idle, mirroring = false, playback = null) }
    }

    // ---- 推送影片 ----

    /** 把手機上的影片（和選用的字幕）推到電視播放。 */
    fun castVideo(video: Uri, subtitle: Uri?) {
        if (_state.value.mirroring) hooks?.stop(null)
        worker.execute {
            val resolver = app.contentResolver
            val name = displayName(video) ?: "影片.mp4"
            try {
                // 兩個檔案都開好才交出去；detachFd 之後由 Rust 核心負責關閉。
                val videoPfd = resolver.openFileDescriptor(video, "r")
                    ?: throw IllegalStateException("cannot open video")
                val subPfd = try {
                    subtitle?.let { resolver.openFileDescriptor(it, "r") }
                } catch (e: Exception) {
                    videoPfd.close()
                    throw e
                }
                val subName = subtitle?.let { displayName(it) ?: "字幕.srt" }
                sender().castFile(videoPfd.detachFd(), name, subPfd?.detachFd(), subName, 0uL)
                _state.update { it.copy(playback = Playback(title = name), message = null) }
            } catch (e: Exception) {
                Log.w(TAG, "cast failed", e)
                _state.update { it.copy(message = "無法推送這個檔案（${e.message}）。") }
            }
        }
    }

    fun play() = command(RemoteCommand.Play)
    fun pause() = command(RemoteCommand.Pause)
    fun seek(positionMs: Long) {
        _state.update { s -> s.copy(playback = s.playback?.copy(positionMs = positionMs)) }
        command(RemoteCommand.Seek(positionMs.coerceAtLeast(0).toULong()))
    }
    fun setVolume(volume: Int) {
        _state.update { s -> s.copy(playback = s.playback?.copy(volume = volume)) }
        command(RemoteCommand.SetVolume(volume.coerceIn(0, 100).toUByte()))
    }

    /** 停止播放，電視回到待機畫面。 */
    fun stopCast() {
        _state.update { it.copy(playback = null) }
        worker.execute { sender().stopCast() }
    }

    private fun command(cmd: RemoteCommand) {
        worker.execute { sender().sendCommand(cmd) }
    }

    private fun displayName(uri: Uri): String? = try {
        app.contentResolver.query(uri, arrayOf(OpenableColumns.DISPLAY_NAME), null, null, null)?.use { c ->
            if (c.moveToFirst()) c.getString(0) else null
        }
    } catch (e: Exception) {
        null
    }

    fun submitPin(pin: String?) {
        _state.update { it.copy(pin = null) }
        pinReply?.complete(pin)
    }

    fun dismissMessage() = _state.update { it.copy(message = null) }

    /** 硬體 HEVC 編碼器存在、而且電視也說支援時才能選 HEVC。 */
    fun hevcAvailable(): Boolean {
        val tvCodecs = (state.value.link as? Link.Connected)?.codecs ?: return false
        if (tvCodecs.none { it.equals("hevc", true) || it.equals("h265", true) }) return false
        return MediaCodecList(MediaCodecList.REGULAR_CODECS).codecInfos.any { info ->
            info.isEncoder && info.isHardwareAccelerated &&
                info.supportedTypes.any { it.equals("video/hevc", true) }
        }
    }

    /** 手機有 Opus 編碼器、而且電視也說支援時才能選 Opus。 */
    fun opusAvailable(): Boolean {
        val tvCodecs = (state.value.link as? Link.Connected)?.codecs ?: return false
        return tvCodecs.any { it.equals("opus", true) } && OpusEncoder.supported()
    }

    // ---- 給 MirrorService ----

    internal fun setMirroring(on: Boolean, bitrateBps: Long = 0) =
        // 電視開始鏡像時會停掉正在播的影片。
        _state.update { it.copy(mirroring = on, bitrateBps = bitrateBps, playback = if (on) null else it.playback) }

    internal fun showMessage(text: String) = _state.update { it.copy(message = text) }

    // ---- SenderListener（背景執行緒） ----

    override fun onDeviceFound(device: TvDevice) {
        _state.update { s -> s.copy(devices = s.devices.filter { it.deviceId != device.deviceId } + device) }
    }

    override fun onDeviceLost(deviceId: String) {
        _state.update { s -> s.copy(devices = s.devices.filter { it.deviceId != deviceId }) }
    }

    override fun onPinRequired(attemptsLeft: UByte, retry: Boolean): String? {
        val reply = CompletableFuture<String?>()
        pinReply = reply
        _state.update { it.copy(pin = PinPrompt(attemptsLeft.toInt(), retry)) }
        return try {
            reply.get(90, TimeUnit.SECONDS)
        } catch (e: Exception) {
            _state.update { it.copy(pin = null) }
            null
        } finally {
            pinReply = null
        }
    }

    override fun onKeyframeRequest() {
        hooks?.requestKeyframe()
    }

    override fun onBitrateChange(bitrateBps: UInt) {
        hooks?.setBitrate(bitrateBps.toInt())
        _state.update { it.copy(bitrateBps = bitrateBps.toLong()) }
    }

    override fun onReconnecting() {
        _state.update { s ->
            val l = s.link
            if (l is Link.Connected) s.copy(link = Link.Reconnecting(l.tv, l.codecs)) else s
        }
        MirrorService.refreshNotification(app)
    }

    override fun onReconnected() {
        _state.update { s ->
            val l = s.link
            if (l is Link.Reconnecting) s.copy(link = Link.Connected(l.tv, l.codecs)) else s
        }
        hooks?.requestKeyframe()
        MirrorService.refreshNotification(app)
    }

    override fun onPlaybackStatus(info: PlaybackInfo) {
        _state.update { s ->
            val p = s.playback ?: return@update s
            s.copy(
                playback = p.copy(
                    state = info.state,
                    positionMs = info.positionMs.toLong(),
                    durationMs = info.durationMs?.toLong(),
                    volume = info.volume.toInt(),
                ),
            )
        }
    }

    override fun onMirrorStop(reason: String) {
        hooks?.stop(mirrorStopText(reason))
    }

    override fun onDisconnected(reason: String) {
        hooks?.stop(null)
        _state.update {
            it.copy(
                link = Link.Idle,
                mirroring = false,
                playback = null,
                pin = null,
                message = "和電視的連線中斷了（$reason）。",
            )
        }
    }

    private fun connectError(e: CastException): String = when (e) {
        is CastException.PinRequired -> "已取消配對。"
        is CastException.Rejected -> "電視拒絕了連線（${e.reason}）。"
        is CastException.Network -> "連不上電視，請確認兩台設備在同一個 Wi-Fi。（${e.detail}）"
        is CastException.Discovery -> "搜尋電視時出錯：${e.detail}"
        is CastException.ShutDown -> "連線已關閉。"
    }

    private fun mirrorStopText(reason: String): String? = when (reason) {
        "stopped", "restarted" -> null
        else -> "電視結束了投射（$reason）。"
    }
}
