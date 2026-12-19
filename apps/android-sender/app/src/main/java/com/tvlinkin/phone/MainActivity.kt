package com.tvlinkin.phone

import android.Manifest
import android.app.Activity
import android.content.pm.PackageManager
import android.media.projection.MediaProjectionManager
import android.net.Uri
import android.os.Build
import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.Card
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.FilterChip
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Slider
import androidx.compose.material3.Surface
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.darkColorScheme
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.core.content.ContextCompat
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import uniffi.cast_ffi.PlayerState
import uniffi.cast_ffi.TvDevice

/** 手機發送端主畫面（規格書 Phase 3）。 */
class MainActivity : ComponentActivity() {

    private val captureLauncher = registerForActivityResult(ActivityResultContracts.StartActivityForResult()) { r ->
        val data = r.data
        if (r.resultCode == Activity.RESULT_OK && data != null) {
            MirrorService.start(this, r.resultCode, data)
        } else {
            CastController.showMessage("沒有允許螢幕錄製，所以沒有開始投射。")
        }
    }

    /** 先選影片，選完再問要不要加字幕。 */
    private var pickedVideo: Uri? = null
    private val askSubtitle = mutableStateOf(false)

    private val videoPicker = registerForActivityResult(ActivityResultContracts.OpenDocument()) { uri ->
        if (uri != null) {
            pickedVideo = uri
            askSubtitle.value = true
        }
    }

    private val subtitlePicker = registerForActivityResult(ActivityResultContracts.OpenDocument()) { uri ->
        pickedVideo?.let { CastController.castVideo(it, uri) }
        pickedVideo = null
    }

    private val permissionLauncher = registerForActivityResult(
        ActivityResultContracts.RequestMultiplePermissions(),
    ) { _ ->
        // 不管有沒有給錄音權限都繼續：沒給就只投畫面、不投聲音。
        askScreenCapture()
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        CastController.init(this)
        setContent {
            MaterialTheme(colorScheme = darkColorScheme()) {
                Surface(modifier = Modifier.fillMaxSize()) {
                    val state by CastController.state.collectAsStateWithLifecycle()
                    PhoneScreen(
                        state,
                        onStartMirror = ::startMirror,
                        onPickVideo = { videoPicker.launch(arrayOf("video/*")) },
                    )
                    if (askSubtitle.value) {
                        SubtitleDialog(
                            onPick = {
                                askSubtitle.value = false
                                subtitlePicker.launch(arrayOf("application/x-subrip", "text/*", "application/octet-stream"))
                            },
                            onSkip = {
                                askSubtitle.value = false
                                pickedVideo?.let { CastController.castVideo(it, null) }
                                pickedVideo = null
                            },
                        )
                    }
                }
            }
        }
    }

    override fun onStart() {
        super.onStart()
        CastController.startDiscovery()
    }

    override fun onStop() {
        CastController.stopDiscovery()
        super.onStop()
    }

    private fun startMirror() {
        val wanted = buildList {
            if (CastController.settings.options.audio) add(Manifest.permission.RECORD_AUDIO)
            if (Build.VERSION.SDK_INT >= 33) add(Manifest.permission.POST_NOTIFICATIONS)
        }.filter { ContextCompat.checkSelfPermission(this, it) != PackageManager.PERMISSION_GRANTED }
        if (wanted.isEmpty()) askScreenCapture() else permissionLauncher.launch(wanted.toTypedArray())
    }

    private fun askScreenCapture() {
        val mpm = getSystemService(MediaProjectionManager::class.java)
        captureLauncher.launch(mpm.createScreenCaptureIntent())
    }
}

@Composable
private fun PhoneScreen(state: UiState, onStartMirror: () -> Unit, onPickVideo: () -> Unit) {
    Column(
        modifier = Modifier
            .fillMaxSize()
            .verticalScroll(rememberScrollState())
            .padding(20.dp),
        verticalArrangement = Arrangement.spacedBy(16.dp),
    ) {
        Text("TVLinkIn", fontSize = 28.sp, fontWeight = FontWeight.Bold)
        Text("把手機畫面或影片投到電視", color = MaterialTheme.colorScheme.onSurfaceVariant)

        state.message?.let { msg ->
            Card(modifier = Modifier.fillMaxWidth()) {
                Row(modifier = Modifier.padding(12.dp), verticalAlignment = Alignment.CenterVertically) {
                    Text(msg, modifier = Modifier.weight(1f))
                    TextButton(onClick = CastController::dismissMessage) { Text("知道了") }
                }
            }
        }

        when (val link = state.link) {
            Link.Idle -> DeviceList(state)
            is Link.Connecting -> Busy("正在連線到 ${link.name}…（電視上可能會要你按允許）", cancel = false)
            is Link.Reconnecting -> Busy("和 ${link.tv.deviceName} 的連線中斷，正在重新連線…", cancel = true)
            is Link.Connected -> ConnectedPanel(state, link, onStartMirror, onPickVideo)
        }
    }

    state.pin?.let { PinDialog(it) }
}

@Composable
private fun DeviceList(state: UiState) {
    Text("同一個 Wi-Fi 上的電視", fontSize = 18.sp, fontWeight = FontWeight.SemiBold)
    if (state.devices.isEmpty()) {
        Row(verticalAlignment = Alignment.CenterVertically) {
            if (state.discovering) {
                CircularProgressIndicator(modifier = Modifier.size(20.dp), strokeWidth = 2.dp)
                Spacer(Modifier.width(12.dp))
            }
            Text("正在搜尋…請確認電視已打開 TVLinkIn。", color = MaterialTheme.colorScheme.onSurfaceVariant)
        }
    }
    state.devices.sortedBy { it.deviceName }.forEach { DeviceCard(it) }

    Spacer(Modifier.height(8.dp))
    Text("找不到電視？", fontSize = 16.sp, fontWeight = FontWeight.SemiBold)
    var address by remember { mutableStateOf("") }
    OutlinedTextField(
        value = address,
        onValueChange = { address = it },
        label = { Text("電視畫面上的位址:埠") },
        placeholder = { Text("192.168.1.20:41234") },
        singleLine = true,
        keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Uri),
        modifier = Modifier.fillMaxWidth(),
    )
    OutlinedButton(onClick = { CastController.connectManual(address) }, enabled = address.isNotBlank()) {
        Text("用位址連線")
    }
}

@Composable
private fun DeviceCard(device: TvDevice) {
    Card(
        modifier = Modifier
            .fillMaxWidth()
            .clickable { CastController.connect(device) },
    ) {
        Column(modifier = Modifier.padding(16.dp)) {
            Text(device.deviceName, fontSize = 18.sp, fontWeight = FontWeight.Medium)
            Text(
                "${device.address} · 最高 ${device.maxRes}",
                fontSize = 13.sp,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }
    }
}

@Composable
private fun Busy(text: String, cancel: Boolean) {
    Row(verticalAlignment = Alignment.CenterVertically) {
        CircularProgressIndicator(modifier = Modifier.size(24.dp), strokeWidth = 2.dp)
        Spacer(Modifier.width(12.dp))
        Text(text, modifier = Modifier.weight(1f))
    }
    if (cancel) {
        OutlinedButton(onClick = CastController::disconnect) { Text("不等了，中斷連線") }
    }
}

@Composable
private fun ConnectedPanel(
    state: UiState,
    link: Link.Connected,
    onStartMirror: () -> Unit,
    onPickVideo: () -> Unit,
) {
    Card(modifier = Modifier.fillMaxWidth()) {
        Column(modifier = Modifier.padding(16.dp)) {
            Text("已連線", color = MaterialTheme.colorScheme.primary)
            Text(link.tv.deviceName, fontSize = 22.sp, fontWeight = FontWeight.SemiBold)
        }
    }

    if (state.mirroring) {
        Text("正在投射到 ${link.tv.deviceName}", fontSize = 18.sp)
        if (state.bitrateBps > 0) {
            Text(
                "目前碼率 %.1f Mbps（網路變慢時會自動降低）".format(state.bitrateBps / 1_000_000.0),
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }
        Button(onClick = { CastController.hooks?.stop(null) }, modifier = Modifier.fillMaxWidth()) {
            Text("停止投射")
        }
    } else if (state.playback != null) {
        RemotePanel(state.playback)
    } else {
        MirrorOptionsPanel()
        Button(onClick = onStartMirror, modifier = Modifier.fillMaxWidth()) { Text("開始投射手機畫面") }
        OutlinedButton(onClick = onPickVideo, modifier = Modifier.fillMaxWidth()) { Text("播放手機裡的影片") }
    }
    OutlinedButton(onClick = CastController::disconnect, modifier = Modifier.fillMaxWidth()) {
        Text("中斷連線")
    }
}

@Composable
private fun MirrorOptionsPanel() {
    var opts by remember { mutableStateOf(CastController.settings.options) }
    fun save(o: MirrorOptions) {
        opts = o
        CastController.settings.options = o
    }
    val hevcOk = remember { CastController.hevcAvailable() }
    val opusOk = remember { CastController.opusAvailable() }

    Text("畫質", fontWeight = FontWeight.SemiBold)
    Choices(listOf(1280 to "720p", 1920 to "1080p"), opts.longSide) { save(opts.copy(longSide = it)) }
    Text("每秒影格", fontWeight = FontWeight.SemiBold)
    Choices(listOf(30 to "30 fps", 60 to "60 fps"), opts.fps) { save(opts.copy(fps = it)) }
    Text("碼率上限", fontWeight = FontWeight.SemiBold)
    Choices(listOf(4 to "4 Mbps", 6 to "6 Mbps", 10 to "10 Mbps", 16 to "16 Mbps"), opts.bitrateMbps) {
        save(opts.copy(bitrateMbps = it))
    }
    Text("影像編碼", fontWeight = FontWeight.SemiBold)
    Choices(
        if (hevcOk) listOf(false to "H.264", true to "HEVC（省流量）") else listOf(false to "H.264"),
        opts.hevc && hevcOk,
    ) { save(opts.copy(hevc = it)) }
    if (!hevcOk) {
        Text(
            "這支手機或這台電視不支援 HEVC 硬體編碼，會用 H.264。",
            fontSize = 13.sp,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
    }
    Row(verticalAlignment = Alignment.CenterVertically) {
        Column(modifier = Modifier.weight(1f)) {
            Text("一起投射聲音", fontWeight = FontWeight.SemiBold)
            Text(
                "影片和遊戲的聲音會從電視播出（需要允許錄音權限）。",
                fontSize = 13.sp,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }
        Switch(checked = opts.audio, onCheckedChange = { save(opts.copy(audio = it)) })
    }
    if (opts.audio) {
        Text("聲音格式", fontWeight = FontWeight.SemiBold)
        Choices(
            if (opusOk) listOf(false to "PCM（延遲最低）", true to "Opus（省流量）") else listOf(false to "PCM（延遲最低）"),
            opts.opus && opusOk,
        ) { save(opts.copy(opus = it)) }
        if (!opusOk) {
            Text(
                "這支手機或這台電視不支援 Opus，聲音會用 PCM。",
                fontSize = 13.sp,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }
    }
}

/** 推送影片時的遙控器：播放 / 暫停、進度、音量、停止。 */
@Composable
private fun RemotePanel(p: Playback) {
    Text(p.title, fontSize = 18.sp, fontWeight = FontWeight.SemiBold)
    Text(
        when (p.state) {
            PlayerState.BUFFERING -> "電視正在載入…"
            PlayerState.PLAYING -> "播放中"
            PlayerState.PAUSED -> "已暫停"
            PlayerState.ENDED -> "播完了"
            PlayerState.ERROR -> "電視無法播放這個檔案"
            PlayerState.IDLE -> "等待電視開始播放"
        },
        color = MaterialTheme.colorScheme.onSurfaceVariant,
    )
    val duration = p.durationMs ?: 0L
    // 拖動時先顯示手指位置，放開才送出跳轉。
    var dragging by remember { mutableStateOf<Float?>(null) }
    if (duration > 0) {
        val shown = dragging ?: (p.positionMs.toFloat() / duration).coerceIn(0f, 1f)
        Slider(
            value = shown,
            onValueChange = { dragging = it },
            onValueChangeFinished = {
                dragging?.let { CastController.seek((it * duration).toLong()) }
                dragging = null
            },
        )
        Text(
            "${formatTime((shown * duration).toLong())} / ${formatTime(duration)}",
            fontSize = 13.sp,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
    }
    Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
        OutlinedButton(onClick = { CastController.seek(p.positionMs - 10_000) }) { Text("倒退 10 秒") }
        if (p.state == PlayerState.PLAYING) {
            Button(onClick = CastController::pause) { Text("暫停") }
        } else {
            Button(onClick = CastController::play) { Text("播放") }
        }
        OutlinedButton(onClick = { CastController.seek(p.positionMs + 10_000) }) { Text("快轉 10 秒") }
    }
    var volume by remember { mutableFloatStateOf(p.volume.toFloat()) }
    Text("音量 ${volume.toInt()}", fontWeight = FontWeight.SemiBold)
    Slider(
        value = volume,
        onValueChange = { volume = it },
        onValueChangeFinished = { CastController.setVolume(volume.toInt()) },
        valueRange = 0f..100f,
    )
    Button(onClick = CastController::stopCast, modifier = Modifier.fillMaxWidth()) { Text("停止播放") }
}

private fun formatTime(ms: Long): String {
    val s = (ms / 1000).coerceAtLeast(0)
    return if (s >= 3600) {
        "%d:%02d:%02d".format(s / 3600, s / 60 % 60, s % 60)
    } else {
        "%d:%02d".format(s / 60, s % 60)
    }
}

@Composable
private fun SubtitleDialog(onPick: () -> Unit, onSkip: () -> Unit) {
    AlertDialog(
        onDismissRequest = onSkip,
        title = { Text("要加字幕嗎？") },
        text = { Text("可以選一個 .srt、.ass 或 .vtt 字幕檔一起播放。") },
        confirmButton = { TextButton(onClick = onPick) { Text("選字幕") } },
        dismissButton = { TextButton(onClick = onSkip) { Text("不用") } },
    )
}

@Composable
private fun <T> Choices(items: List<Pair<T, String>>, selected: T, onPick: (T) -> Unit) {
    Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
        items.forEach { (value, label) ->
            FilterChip(selected = value == selected, onClick = { onPick(value) }, label = { Text(label) })
        }
    }
}

@Composable
private fun PinDialog(prompt: PinPrompt) {
    var pin by remember(prompt) { mutableStateOf("") }
    AlertDialog(
        onDismissRequest = { CastController.submitPin(null) },
        title = { Text("輸入電視上的 PIN 碼") },
        text = {
            Column {
                Text(
                    if (prompt.retry) {
                        "PIN 碼不對，請再試一次（還剩 ${prompt.attemptsLeft} 次）。"
                    } else {
                        "電視畫面上會顯示 4 位數字。"
                    },
                )
                Spacer(Modifier.height(12.dp))
                OutlinedTextField(
                    value = pin,
                    onValueChange = { v -> pin = v.filter(Char::isDigit).take(4) },
                    singleLine = true,
                    keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.NumberPassword),
                    textStyle = MaterialTheme.typography.headlineMedium,
                )
            }
        },
        confirmButton = {
            TextButton(onClick = { CastController.submitPin(pin) }, enabled = pin.length == 4) { Text("確定") }
        },
        dismissButton = {
            TextButton(onClick = { CastController.submitPin(null) }) { Text("取消") }
        },
    )
}
