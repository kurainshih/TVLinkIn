# TVLinkIn

區域網路影片投射與螢幕鏡像系統（Rust Core + GPUI）。完整規格見 [docs/spec.md](docs/spec.md)。

## 專案結構

| 路徑 | 內容 |
| --- | --- |
| `core/cast-protocol` | 共用協定：mDNS TXT 欄位、控制訊息（長度前綴 + JSON）、媒體封包標頭 |
| `core/cast-core` | 網路核心：mDNS 廣播與搜尋、控制通道（握手、心跳、逾時）、支援 Range 的 HTTP 影片伺服器 |
| `core/cast-mirror` | 鏡像用的畫面縮放與轉色（BT.709）、H.264 編碼執行緒（OpenH264）、硬體編碼輸出的 Annex-B 分包、聲音分包 |
| `core/cast-ffi` | 給 Android 用的 UniFFI 綁定：電視端 `CastReceiver`、手機端 `CastSender` |
| `tools/cast-cli` | 開發用命令列工具 `lancast`：搜尋裝置、模擬電視、從終端機投射影片、測試鏡像 |
| `apps/windows-sender` | Windows 發送端（GPUI + gpui-component） |
| `apps/android-tv-receiver` | Android TV 接收端（Kotlin、Compose for TV、Media3 ExoPlayer） |
| `apps/android-sender` | Android 手機發送端（Kotlin、Compose、MediaProjection + MediaCodec） |

## 建置

需要最新的 Rust stable（GPUI 用到較新的語言功能，舊版會編譯失敗，可用 `rustup update stable` 更新）。

```sh
cargo test                 # 協定、核心、FFI 與 CLI（不含 Windows 介面）
cargo run -p cast-cli -- scan
```

### 不用電視試跑整段流程

```sh
# 終端機 A：模擬一台電視
cargo run -p cast-cli -- receive --name "測試電視"
# 想試 PIN 配對就加 --pin，電視端會印出 4 位數 PIN，發送端會要你輸入
# 終端機 B：把影片投過去，之後可輸入 play / pause / seek 90 / vol 30 / stop / quit
cargo run -p cast-cli -- cast 影片.mp4 --sub 字幕.srt
```

鏡像也可以不用電視測試：

```sh
# 終端機 A：模擬電視，把收到的畫面存成 H.264
cargo run -p cast-cli -- receive --no-mdns --port 47000 --dump 收到的畫面.h264
# 終端機 B：用測試畫面與 440Hz 測試音鏡像 10 秒
cargo run --release -p cast-cli -- mirror --addr 127.0.0.1:47000 --secs 10
ffprobe 收到的畫面.h264
```

### Windows 發送端

Opus 聲音壓縮會一起編譯 libopus，需要 CMake（Visual Studio 的「C++ 桌面開發」已內含）。
沒有 CMake 時可加 `--no-default-features` 略過 Opus。

```sh
cargo run -p windows-sender --release
```

### Android TV 接收端

需要 Android SDK、NDK 與 `cargo-ndk`：

```sh
rustup target add aarch64-linux-android armv7-linux-androideabi
cargo install cargo-ndk
cd apps/android-tv-receiver
./gradlew assembleDebug
```

Gradle 會先用 cargo-ndk 編出 `libcast_ffi.so`，再用 uniffi-bindgen 產生 Kotlin 綁定。

### Android 手機發送端

需求同上，手機要 Android 10 以上（擷取播放中的聲音需要 Android 10）：

```sh
cd apps/android-sender
./gradlew assembleDebug
```

## 第一階段進度

- [x] mDNS 自動發現（`_lancast._tcp`）
- [x] 控制通道：HELLO 握手、電視端允許或拒絕、3 秒心跳、10 秒逾時
- [x] HTTP 影片伺服器：Range、206、HEAD，只開放已登記的檔案
- [x] 投射本機影片與外掛字幕，遠端播放、暫停、跳轉、音量
- [x] Windows 發送端介面：裝置清單（含連線延遲）、拖放或選檔、遙控
- [x] Android TV 接收端：連線確認視窗、ExoPlayer 播放、回報狀態
- [x] Windows 系統匣駐留：按關閉鈕縮到系統匣，連線不中斷
- [x] PIN 配對（第四階段）

## 第二階段進度

- [x] 協定：`START_MIRROR` / `MIRROR_READY` / `STOP_MIRROR` / `REQUEST_IDR`，電腦主動連到電視的媒體埠（不用開 Windows 防火牆）
- [x] Windows 擷取整個螢幕或單一視窗（Windows Graphics Capture），可選解析度、30/60 FPS、碼率，鏡像中顯示實際 FPS 與碼率
- [x] 電腦聲音一起傳（WASAPI loopback，16-bit PCM 或 Opus）
- [x] H.264 編碼（OpenH264 軟體編碼）
- [x] Android TV：MediaCodec 低延遲硬體解碼、AudioTrack 播放、返回鍵結束鏡像
- [x] 顯示卡硬體編碼（NVENC / Quick Sync / AMF，經 Media Foundation），不能用時自動改用 OpenH264
- [x] HEVC（顯示卡與電視都支援時可選），選 HEVC 時可鏡像 4K
- [x] Opus 聲音壓縮（可在「聲音格式」選 Opus，約 128 kbps；預設仍是延遲最低的 PCM，電視不支援時自動改回 PCM）

## 第三階段進度

- [x] Android 手機 App：自動找電視或手動輸入位址
- [x] MediaProjection 擷取畫面，MediaCodec 硬體編碼（H.264，手機和電視都支援時可選 HEVC），720p / 1080p、30 / 60 FPS
- [x] 擷取手機正在播放的聲音（AudioPlaybackCapture）
- [x] 旋轉手機時自動換方向、通知列可以停止投射
- [x] 聲音可選 Opus 壓縮（手機和電視都支援時）
- [x] 推送手機裡的影片（可加字幕），手機當遙控器：播放、暫停、跳轉、音量

## 第四階段進度

- [x] 配對：電視可選「按允許」或「輸入 PIN 碼」，配對後雙方記住 Token，下次直接連
- [x] 電視設定頁：改設備名稱、換配對方式、移除已配對的設備
- [x] 斷線重連：心跳逾時或連線中斷時，30 秒內自動重連並接續鏡像
- [x] 動態碼率：電視回報丟掉的影格，發送端自動調降或回升碼率
- [x] 影音同步：電視以聲音時鐘決定每張影格的顯示時間
