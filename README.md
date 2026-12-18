# TVLinkIn

區域網路影片投射與螢幕鏡像系統（Rust Core + GPUI）。完整規格見 [docs/spec.md](docs/spec.md)。

## 專案結構

| 路徑 | 內容 |
| --- | --- |
| `core/cast-protocol` | 共用協定：mDNS TXT 欄位、控制訊息（長度前綴 + JSON）、媒體封包標頭 |
| `core/cast-core` | 網路核心：mDNS 廣播與搜尋、控制通道（握手、心跳、逾時）、支援 Range 的 HTTP 影片伺服器 |
| `core/cast-ffi` | 給 Android TV 用的 UniFFI 綁定（`CastReceiver` + `ReceiverListener` 回呼） |
| `tools/cast-cli` | 開發用命令列工具 `lancast`：搜尋裝置、模擬電視、從終端機投射影片 |
| `apps/windows-sender` | Windows 發送端（GPUI + gpui-component） |
| `apps/android-tv-receiver` | Android TV 接收端（Kotlin、Compose for TV、Media3 ExoPlayer） |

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
# 終端機 B：把影片投過去，之後可輸入 play / pause / seek 90 / vol 30 / stop / quit
cargo run -p cast-cli -- cast 影片.mp4 --sub 字幕.srt
```

### Windows 發送端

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

## 第一階段進度

- [x] mDNS 自動發現（`_lancast._tcp`）
- [x] 控制通道：HELLO 握手、電視端允許或拒絕、3 秒心跳、10 秒逾時
- [x] HTTP 影片伺服器：Range、206、HEAD，只開放已登記的檔案
- [x] 投射本機影片與外掛字幕，遠端播放、暫停、跳轉、音量
- [x] Windows 發送端介面：裝置清單（含連線延遲）、拖放或選檔、遙控
- [x] Android TV 接收端：連線確認視窗、ExoPlayer 播放、回報狀態
- [x] Windows 系統匣駐留：按關閉鈕縮到系統匣，連線不中斷
- [ ] 螢幕鏡像與目前碼率顯示（第二階段）
- [ ] PIN 配對與加密（第四階段）
