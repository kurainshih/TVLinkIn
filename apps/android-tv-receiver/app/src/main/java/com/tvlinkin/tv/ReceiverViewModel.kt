package com.tvlinkin.tv

import android.app.Application
import android.content.Context
import android.net.ConnectivityManager
import android.net.Uri
import android.net.wifi.WifiManager
import android.util.Log
import androidx.lifecycle.AndroidViewModel
import androidx.lifecycle.viewModelScope
import androidx.media3.common.C
import androidx.media3.common.MediaItem
import androidx.media3.common.MimeTypes
import androidx.media3.common.PlaybackException
import androidx.media3.common.Player
import androidx.media3.exoplayer.ExoPlayer
import java.net.Inet4Address
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import uniffi.cast_ffi.CastReceiver
import uniffi.cast_ffi.CastRequest
import uniffi.cast_ffi.MirrorConfig
import uniffi.cast_ffi.PairingMode
import uniffi.cast_ffi.PlayerState
import uniffi.cast_ffi.ReceiverConfig
import uniffi.cast_ffi.ReceiverListener
import uniffi.cast_ffi.RemoteCommand
import uniffi.cast_ffi.SenderInfo
import uniffi.cast_ffi.TrustedSender

/** 電視端畫面狀態。 */
data class ReceiverUiState(
    val deviceName: String = "",
    val ipAddress: String? = null,
    val controlPort: Int = 0,
    val connectedSender: String? = null,
    val pendingRequest: PendingRequest? = null,
    /** PIN 配對中，畫面上要顯示的 PIN。 */
    val pinPairing: PinPairing? = null,
    val pairingMode: PairingMode = PairingMode.CONFIRM,
    val trustedSenders: List<TrustedSender> = emptyList(),
    val showSettings: Boolean = false,
    val nowPlaying: String? = null,
    /** 即時鏡像中（第二階段）。 */
    val mirror: MirrorInfo? = null,
    val error: String? = null,
)

/** 鏡像畫面的大小（解碼器回報後會更新成實際大小）。 */
data class MirrorInfo(val session: Int, val width: Int, val height: Int, val withAudio: Boolean)

data class PendingRequest(val id: ULong, val senderName: String, val address: String)

data class PinPairing(val id: ULong, val senderName: String, val pin: String)

/**
 * 把 Rust 核心（[CastReceiver]）與 Media3 播放器接在一起。
 *
 * Rust 回呼在背景執行緒，這裡一律切回主執行緒再碰 UI 與 ExoPlayer。
 */
class ReceiverViewModel(app: Application) : AndroidViewModel(app), ReceiverListener {

    private val _state = MutableStateFlow(ReceiverUiState())
    val state: StateFlow<ReceiverUiState> = _state.asStateFlow()

    val player: ExoPlayer = ExoPlayer.Builder(app).build().apply {
        addListener(object : Player.Listener {
            override fun onPlaybackStateChanged(playbackState: Int) = reportStatus()
            override fun onIsPlayingChanged(isPlaying: Boolean) = reportStatus()
            override fun onPlayerError(error: PlaybackException) {
                Log.w(TAG, "playback error", error)
                _state.update { it.copy(error = "無法播放：${error.errorCodeName}") }
                reportStatus()
            }
        })
    }

    private var receiver: CastReceiver? = null
    private val settings = TvSettings(app)

    /** 目前的鏡像播放器；只在主執行緒讀寫。 */
    var mirrorPlayer: MirrorPlayer? = null
        private set
    private var mirrorSession = 0
    private val multicastLock: WifiManager.MulticastLock =
        (app.getSystemService(Context.WIFI_SERVICE) as WifiManager)
            .createMulticastLock("tvlinkin-mdns")
            .apply { setReferenceCounted(false) }

    init {
        start()
        // 播放中每秒回報一次進度（規格書 3.3「即時同步播放進度」）。
        viewModelScope.launch {
            while (isActive) {
                delay(1_000)
                if (player.isPlaying) reportStatus()
            }
        }
    }

    private fun start() {
        val app = getApplication<Application>()
        val name = settings.deviceName
        multicastLock.acquire()
        try {
            val r = CastReceiver(
                ReceiverConfig(
                    deviceId = settings.deviceId,
                    deviceName = name,
                    codecs = listOf("h264", "hevc", "aac") + (if (OpusDecoder.supported()) listOf("opus") else emptyList()),
                    maxRes = "3840x2160@60",
                    controlPort = 0u,
                    advertise = true,
                    pairingMode = settings.pairingMode,
                    trustedSenders = settings.trustedSenders,
                ),
                this,
            )
            receiver = r
            _state.update {
                it.copy(
                    deviceName = name,
                    ipAddress = localIpv4(app),
                    controlPort = r.controlPort().toInt(),
                    pairingMode = settings.pairingMode,
                    trustedSenders = settings.trustedSenders,
                    error = null,
                )
            }
        } catch (e: Exception) {
            Log.e(TAG, "failed to start receiver", e)
            _state.update { it.copy(deviceName = name, error = "無法啟動接收服務：${e.message}") }
        }
    }

    // ---- 使用者操作 ----

    fun respondToRequest(accept: Boolean) {
        val pending = _state.value.pendingRequest ?: return
        _state.update { it.copy(pendingRequest = null) }
        receiver?.respondConnection(pending.id, accept)
    }

    /** 在電視上取消 PIN 配對。 */
    fun cancelPinPairing() {
        val pairing = _state.value.pinPairing ?: return
        _state.update { it.copy(pinPairing = null) }
        receiver?.respondConnection(pairing.id, false)
    }

    // ---- 設定頁 ----

    fun openSettings(open: Boolean) {
        _state.update { it.copy(showSettings = open) }
    }

    fun setPairingMode(mode: PairingMode) {
        settings.pairingMode = mode
        receiver?.setPairingMode(mode)
        _state.update { it.copy(pairingMode = mode) }
    }

    /** 忘記某台發送端：下次要重新按允許或輸入 PIN。 */
    fun forgetSender(deviceId: String) {
        settings.removeTrusted(deviceId)
        syncTrusted()
    }

    fun forgetAllSenders() {
        settings.trustedSenders = emptyList()
        syncTrusted()
    }

    /** 改名後重新啟動接收服務，讓區網上的名稱跟著更新。 */
    fun renameDevice(name: String) {
        settings.deviceName = name
        if (settings.deviceName == _state.value.deviceName) return
        disconnect()
        receiver?.shutdown()
        receiver?.destroy()
        receiver = null
        start()
    }

    private fun syncTrusted() {
        val list = settings.trustedSenders
        receiver?.setTrustedSenders(list)
        _state.update { it.copy(trustedSenders = list) }
    }

    fun stopPlayback() {
        player.stop()
        player.clearMediaItems()
        _state.update { it.copy(nowPlaying = null) }
        reportStatus()
    }

    fun disconnect() {
        stopPlayback()
        endMirror()
        receiver?.disconnect()
    }

    /** 電視端按返回鍵：結束鏡像並通知電腦。 */
    fun stopMirror() {
        receiver?.stopMirror()
        endMirror()
    }

    // ---- ReceiverListener（背景執行緒） ----

    override fun onConnectionRequest(requestId: ULong, sender: SenderInfo) {
        onMain {
            _state.update {
                it.copy(pendingRequest = PendingRequest(requestId, sender.deviceName, sender.address))
            }
        }
    }

    override fun onPinPairing(requestId: ULong, sender: SenderInfo, pin: String) {
        onMain { _state.update { it.copy(pinPairing = PinPairing(requestId, sender.deviceName, pin)) } }
    }

    override fun onRequestFinished(requestId: ULong) {
        onMain {
            _state.update {
                it.copy(
                    pendingRequest = it.pendingRequest?.takeIf { r -> r.id != requestId },
                    pinPairing = it.pinPairing?.takeIf { p -> p.id != requestId },
                )
            }
        }
    }

    override fun onPaired(sender: TrustedSender) {
        onMain {
            settings.addTrusted(sender)
            _state.update { it.copy(trustedSenders = settings.trustedSenders) }
        }
    }

    override fun onConnected(sender: SenderInfo) {
        onMain { _state.update { it.copy(connectedSender = sender.deviceName, error = null) } }
    }

    override fun onCastMedia(request: CastRequest) {
        onMain { play(request) }
    }

    override fun onRemoteCommand(command: RemoteCommand) {
        onMain {
            when (command) {
                is RemoteCommand.Play -> player.play()
                is RemoteCommand.Pause -> player.pause()
                is RemoteCommand.Seek -> player.seekTo(command.positionMs.toLong())
                is RemoteCommand.Stop -> stopPlayback()
                is RemoteCommand.SetVolume -> player.volume = command.volume.toInt() / 100f
            }
            reportStatus()
        }
    }

    override fun onMirrorStart(config: MirrorConfig) {
        onMain { beginMirror(config) }
    }

    override fun onMirrorStop(reason: String) {
        onMain {
            Log.i(TAG, "mirror stopped: $reason")
            endMirror()
        }
    }

    override fun onDisconnected(reason: String) {
        onMain {
            Log.i(TAG, "sender disconnected: $reason")
            stopPlayback()
            endMirror()
            _state.update { it.copy(connectedSender = null, pendingRequest = null) }
        }
    }

    // ---- 內部 ----

    private fun play(request: CastRequest) {
        // 推送影片時結束鏡像，並告訴發送端停止編碼。
        if (mirrorPlayer != null) stopMirror()
        val item = MediaItem.Builder()
            .setUri(request.url)
            .setMediaMetadata(
                androidx.media3.common.MediaMetadata.Builder().setTitle(request.title).build()
            )
            .apply {
                request.subtitleUrl?.let { url ->
                    setSubtitleConfigurations(
                        listOf(
                            MediaItem.SubtitleConfiguration.Builder(Uri.parse(url))
                                .setMimeType(subtitleMime(url))
                                .setSelectionFlags(C.SELECTION_FLAG_DEFAULT)
                                .build()
                        )
                    )
                }
            }
            .build()
        player.setMediaItem(item, request.startPositionMs.toLong())
        player.prepare()
        player.playWhenReady = true
        _state.update { it.copy(nowPlaying = request.title, error = null) }
    }

    private fun beginMirror(config: MirrorConfig) {
        val r = receiver ?: return
        // 鏡像優先：先停掉正在播的影片。
        if (_state.value.nowPlaying != null) stopPlayback()
        mirrorPlayer?.release()
        mirrorPlayer = MirrorPlayer(r, config) { w, h ->
            onMain { _state.update { s -> s.copy(mirror = s.mirror?.copy(width = w, height = h)) } }
        }
        _state.update {
            it.copy(
                mirror = MirrorInfo(
                    ++mirrorSession,
                    config.width.toInt(),
                    config.height.toInt(),
                    withAudio = config.audioSampleRate != null,
                ),
                error = null,
            )
        }
    }

    private fun endMirror() {
        val player = mirrorPlayer ?: return
        mirrorPlayer = null
        // release() 會等背景執行緒結束（最多約 100 ms），放到背景做。
        viewModelScope.launch(Dispatchers.IO) { player.release() }
        _state.update { it.copy(mirror = null) }
    }

    private fun reportStatus() {
        val r = receiver ?: return
        val state = when {
            player.playerError != null -> PlayerState.ERROR
            player.playbackState == Player.STATE_IDLE -> PlayerState.IDLE
            player.playbackState == Player.STATE_BUFFERING -> PlayerState.BUFFERING
            player.playbackState == Player.STATE_ENDED -> PlayerState.ENDED
            player.isPlaying -> PlayerState.PLAYING
            else -> PlayerState.PAUSED
        }
        val duration = player.duration.takeIf { it != C.TIME_UNSET && it >= 0 }?.toULong()
        r.reportStatus(
            state,
            player.currentPosition.coerceAtLeast(0).toULong(),
            duration,
            (player.volume * 100).toInt().coerceIn(0, 100).toUByte(),
        )
    }

    private fun onMain(block: () -> Unit) {
        viewModelScope.launch(Dispatchers.Main) { block() }
    }

    override fun onCleared() {
        mirrorPlayer?.release()
        mirrorPlayer = null
        receiver?.shutdown()
        receiver?.destroy()
        receiver = null
        player.release()
        multicastLock.release()
    }

    companion object {
        private const val TAG = "TVLinkIn"

        private fun subtitleMime(url: String): String = when {
            url.endsWith(".srt", ignoreCase = true) -> MimeTypes.APPLICATION_SUBRIP
            url.endsWith(".ass", ignoreCase = true) || url.endsWith(".ssa", ignoreCase = true) ->
                MimeTypes.TEXT_SSA
            url.endsWith(".vtt", ignoreCase = true) -> MimeTypes.TEXT_VTT
            else -> MimeTypes.APPLICATION_SUBRIP
        }

        private fun localIpv4(context: Context): String? {
            val cm = context.getSystemService(ConnectivityManager::class.java) ?: return null
            val props = cm.getLinkProperties(cm.activeNetwork) ?: return null
            return props.linkAddresses
                .map { it.address }
                .firstOrNull { it is Inet4Address && !it.isLoopbackAddress }
                ?.hostAddress
        }
    }
}
