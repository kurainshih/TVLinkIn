package com.tvlinkin.tv

import android.os.Bundle
import android.view.WindowManager
import androidx.activity.ComponentActivity
import androidx.activity.compose.BackHandler
import androidx.activity.compose.setContent
import androidx.activity.viewModels
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.remember
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.graphics.Color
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

class MainActivity : ComponentActivity() {
    private val vm: ReceiverViewModel by viewModels()

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        setContent {
            MaterialTheme(colorScheme = darkColorScheme()) {
                val state by vm.state.collectAsStateWithLifecycle()

                // 規格書 4.4：播放期間保持螢幕常亮。
                val playing = state.nowPlaying != null
                LaunchedEffect(playing) {
                    if (playing) {
                        window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
                    } else {
                        window.clearFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
                    }
                }

                Box(Modifier.fillMaxSize().background(Color.Black)) {
                    if (playing) {
                        PlayerScreen(vm)
                        BackHandler { vm.stopPlayback() }
                    } else {
                        IdleScreen(state)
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
private fun IdleScreen(state: ReceiverUiState) {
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
            text = state.connectedSender?.let { "已連線：$it，等待推送影片" }
                ?: "在電腦或手機上開啟 TVLinkIn，選擇這台電視",
            fontSize = 20.sp,
            color = Color.LightGray,
            modifier = Modifier.padding(top = 32.dp),
        )
        state.error?.let {
            Text(it, fontSize = 18.sp, color = Color(0xFFFF8A80), modifier = Modifier.padding(top = 16.dp))
        }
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
