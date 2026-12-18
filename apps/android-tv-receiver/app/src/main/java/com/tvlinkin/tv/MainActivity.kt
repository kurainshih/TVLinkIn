package com.tvlinkin.tv

import android.os.Bundle
import android.view.SurfaceHolder
import android.view.SurfaceView
import android.view.WindowManager
import androidx.activity.ComponentActivity
import androidx.activity.compose.BackHandler
import androidx.activity.compose.setContent
import androidx.activity.viewModels
import androidx.compose.foundation.background
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.BasicTextField
import androidx.compose.foundation.verticalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.aspectRatio
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.SolidColor
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.compose.ui.viewinterop.AndroidView
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import androidx.media3.ui.PlayerView
import androidx.tv.material3.Button
import androidx.tv.material3.MaterialTheme
import androidx.tv.material3.OutlinedButton
import androidx.tv.material3.Text
import androidx.tv.material3.darkColorScheme
import uniffi.cast_ffi.PairingMode

class MainActivity : ComponentActivity() {
    private val vm: ReceiverViewModel by viewModels()

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        setContent {
            MaterialTheme(colorScheme = darkColorScheme()) {
                val state by vm.state.collectAsStateWithLifecycle()

                // 規格書 4.4：播放或鏡像期間保持螢幕常亮。
                val playing = state.nowPlaying != null
                val mirror = state.mirror
                val keepOn = playing || mirror != null
                LaunchedEffect(keepOn) {
                    if (keepOn) {
                        window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
                    } else {
                        window.clearFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
                    }
                }

                Box(Modifier.fillMaxSize().background(Color.Black)) {
                    if (mirror != null) {
                        MirrorScreen(vm, mirror)
                        BackHandler { vm.stopMirror() }
                    } else if (playing) {
                        PlayerScreen(vm)
                        BackHandler { vm.stopPlayback() }
                    } else if (state.showSettings) {
                        SettingsScreen(state, vm)
                        BackHandler { vm.openSettings(false) }
                    } else {
                        IdleScreen(state, onSettings = { vm.openSettings(true) })
                    }
                    state.pinPairing?.let { pairing ->
                        PinDialog(pairing, onCancel = { vm.cancelPinPairing() })
                        BackHandler { vm.cancelPinPairing() }
                    }
                    state.pendingRequest?.let { req ->
                        ConnectionDialog(
                            request = req,
                            onAllow = { vm.respondToRequest(true) },
                            onDeny = { vm.respondToRequest(false) },
                        )
                    }
                }
            }
        }
    }
}

/** 待機畫面：設備名稱、區網 IP 與連線狀態。 */
@Composable
private fun IdleScreen(state: ReceiverUiState, onSettings: () -> Unit) {
    Column(
        modifier = Modifier.fillMaxSize().padding(64.dp),
        verticalArrangement = Arrangement.Center,
        horizontalAlignment = Alignment.CenterHorizontally,
    ) {
        Text("TVLinkIn", fontSize = 48.sp, color = Color.White)
        Text(state.deviceName, fontSize = 28.sp, color = Color.White, modifier = Modifier.padding(top = 16.dp))
        Text(
            text = state.ipAddress?.let { "$it · 埠 ${state.controlPort}" } ?: "尚未連上區網",
            fontSize = 20.sp,
            color = Color.LightGray,
            modifier = Modifier.padding(top = 8.dp),
        )
        Text(
            text = state.connectedSender?.let { "已連線：$it，等待推送影片或鏡像畫面" }
                ?: "在電腦或手機上開啟 TVLinkIn，選擇這台電視",
            fontSize = 20.sp,
            color = Color.LightGray,
            modifier = Modifier.padding(top = 32.dp),
        )
        state.error?.let {
            Text(it, fontSize = 18.sp, color = Color(0xFFFF8A80), modifier = Modifier.padding(top = 16.dp))
        }
        Text(
            text = if (state.pairingMode == PairingMode.PIN) "新裝置連線時要輸入 PIN 碼" else "新裝置連線時會詢問是否允許",
            fontSize = 16.sp,
            color = Color.Gray,
            modifier = Modifier.padding(top = 32.dp),
        )
        OutlinedButton(onClick = onSettings, modifier = Modifier.padding(top = 16.dp)) { Text("設定") }
    }
}

/** 規格書 3.2：PIN 配對時顯示 4 位數 PIN。 */
@Composable
private fun PinDialog(pairing: PinPairing, onCancel: () -> Unit) {
    val cancelFocus = remember { FocusRequester() }
    Box(Modifier.fillMaxSize().background(Color(0xCC000000)), contentAlignment = Alignment.Center) {
        Column(
            modifier = Modifier
                .width(600.dp)
                .background(Color(0xFF1F2A44), RoundedCornerShape(16.dp))
                .padding(40.dp),
            horizontalAlignment = Alignment.CenterHorizontally,
        ) {
            Text("「${pairing.senderName}」想要投射到這台電視", fontSize = 24.sp, color = Color.White)
            Text("請在該裝置上輸入下面的 PIN 碼", fontSize = 18.sp, color = Color.LightGray, modifier = Modifier.padding(top = 8.dp))
            Text(
                pairing.pin.toCharArray().joinToString(" "),
                fontSize = 72.sp,
                color = Color.White,
                modifier = Modifier.padding(vertical = 24.dp),
            )
            OutlinedButton(onClick = onCancel, modifier = Modifier.focusRequester(cancelFocus)) { Text("取消") }
        }
    }
    LaunchedEffect(pairing.id) { cancelFocus.requestFocus() }
}

/** 電視設定頁：名稱、配對方式、已配對的裝置。 */
@Composable
private fun SettingsScreen(state: ReceiverUiState, vm: ReceiverViewModel) {
    var name by remember(state.deviceName) { mutableStateOf(state.deviceName) }
    val firstFocus = remember { FocusRequester() }
    Column(
        modifier = Modifier.fillMaxSize().padding(horizontal = 96.dp, vertical = 48.dp).verticalScroll(rememberScrollState()),
        verticalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        Text("設定", fontSize = 40.sp, color = Color.White)

        SectionTitle("電視名稱")
        Text("發送端掃描時看到的名稱", fontSize = 16.sp, color = Color.Gray)
        Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(16.dp)) {
            BasicTextField(
                value = name,
                onValueChange = { name = it.take(40) },
                singleLine = true,
                textStyle = TextStyle(color = Color.White, fontSize = 22.sp),
                cursorBrush = SolidColor(Color.White),
                modifier = Modifier
                    .width(420.dp)
                    .background(Color(0xFF2B3550), RoundedCornerShape(8.dp))
                    .padding(horizontal = 16.dp, vertical = 12.dp)
                    .focusRequester(firstFocus),
            )
            Button(onClick = { vm.renameDevice(name) }, enabled = name.isNotBlank() && name.trim() != state.deviceName) {
                Text("儲存名稱")
            }
        }

        SectionTitle("新裝置的配對方式")
        Row(horizontalArrangement = Arrangement.spacedBy(16.dp)) {
            ChoiceButton("詢問允許或拒絕", state.pairingMode == PairingMode.CONFIRM) {
                vm.setPairingMode(PairingMode.CONFIRM)
            }
            ChoiceButton("輸入 4 位數 PIN 碼", state.pairingMode == PairingMode.PIN) {
                vm.setPairingMode(PairingMode.PIN)
            }
        }
        Text("配對過的裝置下次會自動連上，不用再確認。", fontSize = 16.sp, color = Color.Gray)

        SectionTitle("已配對的裝置")
        if (state.trustedSenders.isEmpty()) {
            Text("目前沒有", fontSize = 18.sp, color = Color.LightGray)
        } else {
            state.trustedSenders.forEach { sender ->
                Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(16.dp)) {
                    Text(sender.deviceName.ifBlank { sender.deviceId }, fontSize = 20.sp, color = Color.White, modifier = Modifier.width(420.dp))
                    OutlinedButton(onClick = { vm.forgetSender(sender.deviceId) }) { Text("移除") }
                }
            }
            OutlinedButton(onClick = { vm.forgetAllSenders() }) { Text("全部移除") }
        }

        Button(onClick = { vm.openSettings(false) }, modifier = Modifier.padding(top = 24.dp)) { Text("返回") }
    }
    LaunchedEffect(Unit) { firstFocus.requestFocus() }
}

@Composable
private fun SectionTitle(text: String) {
    Text(text, fontSize = 24.sp, color = Color.White, modifier = Modifier.padding(top = 24.dp))
}

@Composable
private fun ChoiceButton(label: String, selected: Boolean, onClick: () -> Unit) {
    if (selected) {
        Button(onClick = onClick) { Text("✓ $label") }
    } else {
        OutlinedButton(onClick = onClick) { Text(label) }
    }
}

/** 規格書 3.2：初次連線時的「允許 / 拒絕」確認框。 */
@Composable
private fun ConnectionDialog(request: PendingRequest, onAllow: () -> Unit, onDeny: () -> Unit) {
    val allowFocus = remember { FocusRequester() }
    Box(Modifier.fillMaxSize().background(Color(0xAA000000)), contentAlignment = Alignment.Center) {
        Column(
            modifier = Modifier
                .width(560.dp)
                .background(Color(0xFF1F2A44), RoundedCornerShape(16.dp))
                .padding(32.dp),
            horizontalAlignment = Alignment.CenterHorizontally,
        ) {
            Text("「${request.senderName}」想要投射到這台電視", fontSize = 24.sp, color = Color.White)
            Text(request.address, fontSize = 16.sp, color = Color.LightGray, modifier = Modifier.padding(top = 8.dp))
            Row(Modifier.padding(top = 24.dp), horizontalArrangement = Arrangement.spacedBy(16.dp)) {
                Button(onClick = onAllow, modifier = Modifier.focusRequester(allowFocus)) { Text("允許") }
                OutlinedButton(onClick = onDeny) { Text("拒絕") }
            }
        }
    }
    LaunchedEffect(request.id) { allowFocus.requestFocus() }
}

/** Media3 播放畫面，遙控器方向鍵可叫出內建控制列。 */
@Composable
private fun PlayerScreen(vm: ReceiverViewModel) {
    AndroidView(
        modifier = Modifier.fillMaxSize(),
        factory = { ctx ->
            PlayerView(ctx).apply {
                player = vm.player
                useController = true
                keepScreenOn = true
                requestFocus()
            }
        },
    )
}

/**
 * 即時鏡像畫面：依畫面比例置中，上下或左右補黑邊。
 * Surface 建立後才開始解碼，Surface 消失（例如切到別的 App）就停止解碼。
 */
@Composable
private fun MirrorScreen(vm: ReceiverViewModel, mirror: MirrorInfo) {
    val ratio = if (mirror.width > 0 && mirror.height > 0) {
        mirror.width.toFloat() / mirror.height
    } else {
        16f / 9f
    }
    Box(Modifier.fillMaxSize().background(Color.Black), contentAlignment = Alignment.Center) {
        // 每次新的鏡像都換一個 SurfaceView，確保新的播放器拿得到 Surface。
        key(mirror.session) {
            AndroidView(
                modifier = Modifier.aspectRatio(ratio),
                factory = { ctx ->
                    SurfaceView(ctx).apply {
                        keepScreenOn = true
                        holder.addCallback(object : SurfaceHolder.Callback {
                            override fun surfaceCreated(holder: SurfaceHolder) {
                                vm.mirrorPlayer?.attach(holder.surface)
                            }

                            override fun surfaceChanged(holder: SurfaceHolder, format: Int, width: Int, height: Int) = Unit

                            override fun surfaceDestroyed(holder: SurfaceHolder) {
                                vm.mirrorPlayer?.detach()
                            }
                        })
                    }
                },
            )
        }
    }
}
