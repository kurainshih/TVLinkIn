# 區域網路影片投射與螢幕鏡像系統規格書（Rust Core + GPUI 架構）

## 1. 專案概述與架構目標

本系統旨在建立一套區域網路優先（LAN-First）、低延遲、高畫質的跨平台投射與鏡像解決方案。系統以 Rust 作為跨平台核心基底，負責所有網路探索、連線信令、影音封包傳輸與本地媒體伺服；Windows 發送端採用純 Rust + GPUI 打造原生 GPU 加速介面，Android 端則拆分為發送端（手機）與接收端（Android TV），透過 UniFFI 呼叫同一套 Rust 核心。

### 核心設計原則

- **單一核心、多端共用**：網路協定、設備探索、傳輸控制與檔案推流邏輯全部集中於 Rust (cast-core)，避免在 Windows 與 Android 重複實作。
- **硬體加速優先**：影像擷取、編碼與解碼一律交由各平台原生硬體 API 處理，Rust 不做耗費 CPU 的軟體轉碼。
- **雙模式支援**：同時支援 **「即時螢幕鏡像（Mirroring）」與「本地影片推流（Casting）」**，兼顧操作泛用性與 4K HDR 原畫質看片體驗。
- **零 IPC 負擔（Windows 端）**：透過 GPUI 直接在 Rust 內部連結 cast-core，無須 WebView2 與前後端序列化開銷。

## 2. 系統整體架構與 Workspace 規劃

建議採用 Monorepo 管理，透過 UniFFI 將 Rust 核心封裝為 Kotlin 綁定供 Android 雙端使用，Windows 端則直接以 Cargo path dependency 引用核心 crate。

```
lan-cast-workspace/
├── core/
│   ├── cast-protocol/       # 封包格式定義、信令結構 (Protobuf / Serde)
│   ├── cast-core/           # Rust 核心邏輯 (mDNS, 傳輸層, HTTP Range Server, 狀態機)
│   └── cast-ffi/            # UniFFI 介面層，專供 Android 雙端產出 Kotlin/JNI 綁定
├── apps/
│   ├── windows-sender/      # Windows 發送端 (純 Rust + GPUI + WGC/WASAPI)
│   ├── android-sender/      # Android 手機發送端 (Kotlin + MediaProjection + MediaCodec)
│   └── android-tv-receiver/ # Android TV 接收端 (Kotlin + SurfaceView/MediaCodec + Media3)
└── docs/                    # 協定文件與測試腳本
```

### 職責分工矩陣

| 模組層級 | 負責語言 / 技術 | 核心職責 |
| --- | --- | --- |
| 共享核心層 (cast-core) | Rust | 區域網路 mDNS 探索與廣播、信令交握、低延遲串流傳輸（QUIC/TCP）、影音封包拆組裝、內網 HTTP Range 檔案伺服器、斷線重連機制 |
| Windows 發送端 | Rust + GPUI | 原生 GPU 加速 UI、桌面/視窗擷取（WGC/DXGI）、系統音訊擷取（WASAPI Loopback）、硬體編碼、與 cast-core 零 IPC 狀態連動 |
| Android 發送端 | Kotlin + UniFFI | 手機螢幕錄製授權（MediaProjection）、內部音訊擷取、MediaCodec 硬體編碼、前景服務保活、手機端操作 UI |
| Android TV 接收端 | Kotlin + UniFFI | 電視端 D-Pad 介面、MediaCodec + SurfaceView 低延遲鏡像渲染、AudioTrack 音訊輸出、Media3 影片推流播放 |

## 3. 核心功能規格

### 3.1 區域網路自動探索 (LAN Discovery)

- 協定：mDNS / DNS-SD（Rust 使用 mdns-sd crate）。
- 服務類型：`_lancast._tcp.local.`
- 廣播資訊（TXT Record）：
  - `id`：設備唯一識別碼（UUID）
  - `name`：電視顯示名稱（如 客廳 Android TV）
  - `ver`：協定版本號
  - `codecs`：支援的硬解格式（如 h264,hevc,opus,aac）
  - `max_res`：最高支援解析度（如 3840x2160@60）

### 3.2 連線與配對機制

- **探索即連線**：發送端掃描到同網段電視後列出清單，點擊即可發起連線。
- **簡易安全確認**：初次連線時，Android TV 畫面彈出 4 位數 PIN 碼或「允許 / 拒絕」確認框；確認後發送端保存 Token，後續連線免重複驗證。

### 3.3 雙投射模式

#### 模式 A：即時螢幕鏡像 (Screen Mirroring)

- **適用情境**：投射 Windows 桌面、瀏覽器、手機 App、遊戲或任何即時畫面。
- **資料流向**：發送端硬體擷取 ➔ 硬體編碼為裸串流（H.264 / HEVC NAL Units + Opus 音訊） ➔ 傳入 Rust 核心打包傳輸 ➔ TV 端 Rust 解包 ➔ 直接餵入 MediaCodec 渲染至 SurfaceView。
- **動態調控**：支援接收端回報掉幀或解碼錯誤時，通知發送端立即送出關鍵幀（IDR Frame）或動態下調位元率（Bitrate）。

#### 模式 B：本地影片推流 (Local Media Casting)

- **適用情境**：播放 Windows 硬碟或 Android 手機裡的本地影片檔（MP4 / MKV 等）。
- **資料流向**：發送端 Rust 核心啟動內網 HTTP Server（支援 HTTP Range 標頭以利拖拉進度條，並支援外掛 SRT/ASS 字幕 URL） ➔ 透過控制通道將 URL 推給 TV ➔ TV 端直接使用 Media3 (ExoPlayer) 串流播放。
- **遙控功能**：發送端轉為遙控器，透過控制通道發送 Play、Pause、Seek、Volume 與 Stop 指令，並即時同步播放進度。

## 4. 各端點詳細技術規格

### 4.1 Rust 核心層 (cast-core & cast-ffi)

- **非同步執行期**：tokio。
- **傳輸層**：優先採用 QUIC (quinn) 或 TCP（關閉 Nagle 演算法 TCP_NODELAY）。
  - 建議 MVP 階段先用 TCP + 自訂二進位封包（內網環境下穩定、實作簡單、不易因路由器 UDP 限制掉包），進階版再切換或並存 QUIC。
- **本地媒體伺服器**：axum 或 hyper，實作檔案串流與 206 Partial Content 支援。
- **FFI 效能要求**：影音封包透過 `Vec<u8>` 或零拷貝緩衝區傳遞，避免在 FFI 邊界進行無謂的字串序列化或多次記憶體複製。

### 4.2 Windows 發送端 (windows-sender)

- **UI 框架**：GPUI（直接由 GPU 渲染介面，啟動快、記憶體佔用低、不依賴系統 WebView2）。
- **UI 元件庫**：搭配 gpui-component（提供下拉選單、滑桿、按鈕、清單與主題系統），減少基礎控制項開發成本。
- **版本鎖定**：由於 GPUI 處於快速演進期，建議於 Cargo.toml 明確鎖定 gpui 與 gpui-component 的相容版本或特定 Git Commit。
- **原生對話框與系統匣**：搭配 rfd（Rusty File Dialogs）選取本地影片與字幕檔；搭配 tray-icon 支援縮小至 Windows 系統匣背景駐留。
- **非同步執行期橋接（GPUI ⬌ Tokio）**：
  - cast-core 運行於 tokio runtime，GPUI 使用自身的事件迴圈與 Executor（`cx.spawn`）。
  - 透過 async-channel / flume（或 gpui-tokio）建立雙向橋接：cast-core 掃描到的設備清單、連線狀態與播放進度直接推播更新 GPUI 的 Entity 狀態，觸發介面重繪。
- **畫面擷取**：使用 windows-rs 呼叫 Windows.Graphics.Capture (WGC)（支援單一視窗或整個螢幕擷取）或 DXGI Desktop Duplication。
- **音訊擷取**：使用 WASAPI Loopback 擷取系統混音輸出。
- **硬體編碼**：透過 Windows Media Foundation 或 FFmpeg 呼叫 NVENC / QSV / AMF，輸出 Low-Latency、Zero-B-Frames 的 H.264 / HEVC 串流。
- **介面功能規劃**：
  - **設備清單面板**：即時顯示 mDNS 掃描到的 Android TV 列表與連線狀態（延遲、目前碼率）。
  - **鏡像設定區**：選擇擷取來源（全螢幕 / 指定視窗）、解析度、FPS（30/60）、編碼格式（H.264/HEVC）與目標碼率滑桿。
  - **推流遙控區**：支援拖放（Drag & Drop）本地影片檔直接推播至電視，並提供播放/暫停、進度條拖拉與音量控制。

### 4.3 Android 手機發送端 (android-sender)

- **系統需求**：Android 10 (API 29) 以上（以完整支援 AudioPlaybackCapture）。
- **畫面擷取**：透過 MediaProjectionManager 取得使用者授權，建立 VirtualDisplay 並直接輸出至 MediaCodec 的 Input Surface。
- **音訊擷取**：使用 AudioPlaybackCaptureConfiguration 內錄系統音訊（註：受 DRM 保護或宣告禁止錄音的 App 如 Netflix 會自動靜音，屬系統限制）。
- **編碼設定**：MediaCodec 啟用 `KEY_LOW_LATENCY`（API 30+），設定 `KEY_I_FRAME_INTERVAL`（如 1~2 秒）與 CBR/VBR 碼率控制。
- **背景保活**：投射期間必須啟動 Foreground Service（類型設為 `mediaProjection`），並在通知欄顯示「正在投射至 [電視名稱]」與快速停止按鈕，避免系統殺掉背景進程。

### 4.4 Android TV 接收端 (android-tv-receiver)

- **系統需求**：Android TV 9.0 (API 28) 以上。
- **UI 規範**：使用 Jetpack Compose for TV，完整支援遙控器方向鍵（D-Pad）焦點導航。待機畫面顯示設備名稱、區網 IP 與連線狀態。
- **鏡像解碼器**：
  - 影像：Rust 收到封包後透過 Callback 傳給 Kotlin，寫入低延遲模式配置的 MediaCodec（直接綁定全螢幕 SurfaceView 渲染，不經過播放器緩衝）。
  - 音訊：透過 AudioTrack（`PERFORMANCE_MODE_LOW_LATENCY`）直接播放解碼後的 PCM 音訊。
- **推流播放器**：整合 AndroidX Media3 (ExoPlayer)，支援硬體解碼、外掛字幕載入與遙控器進度控制。
- **螢幕常亮**：播放或鏡像期間啟用 `FLAG_KEEP_SCREEN_ON`，防止電視進入休眠或螢幕保護程式。

## 5. 網路傳輸協定設計

系統劃分為兩個邏輯通道：**控制通道（Control Channel）** 與 **媒體通道（Media Channel）**。

### 5.1 控制通道（JSON / Protobuf）

負責低頻、可靠的控制訊息交換：

- `HELLO` / `HELLO_ACK`：交換版本、設備名稱、支援編碼與解析度。
- `START_MIRROR`：指定目標解析度（如 1920x1080）、FPS（60）、編碼格式（H264）、目標碼率（如 12 Mbps）。
- `REQUEST_IDR`：接收端偵測到封包異常或畫面花屏時，要求發送端立即補發關鍵幀。
- `CAST_MEDIA`：發送本地影片 URL、字幕 URL、檔名與媒體長度。
- `PLAYBACK_CTRL`：`PLAY` / `PAUSE` / `SEEK(ms)` / `STOP` / `SET_VOLUME(0..100)`。
- `HEARTBEAT`：每 3 秒一次心跳，逾時 10 秒自動判定斷線並釋放資源。

### 5.2 媒體通道（自訂二進位封包格式）

專為鏡像模式設計，極簡標頭（共 16 Bytes）以降低解析開銷：

| 欄位名稱 | 長度 | 說明 |
| --- | --- | --- |
| Magic | 2 Bytes | 固定值 `0x4C43` ("LC")，用於封包校驗 |
| StreamType | 1 Byte | `0x01`: Video, `0x02`: Audio |
| Flags | 1 Byte | Bit 0: Keyframe (IDR), Bit 1: Codec Config (SPS/PPS) |
| Timestamp | 8 Bytes | 64-bit 無號整數，微秒（µs）級 PTS，用於影音同步 |
| PayloadLen | 4 Bytes | 32-bit 無號整數，後方影音資料的位元組長度 |
| Payload | N Bytes | 裸編碼資料（Annex-B H.264/HEVC NAL Units 或 Opus Frame） |

## 6. 非功能性需求與效能指標

| 指標項目 | 目標規格 |
| --- | --- |
| 端到端延遲（鏡像模式） | 區網 5GHz Wi-Fi / 有線網路下 小於 80ms（理想值 30~50ms） |
| 畫質與幀率 | 鏡像模式穩定支援 1080p@60fps（可選 4K@30/60fps HEVC）；推流模式支援 4K HDR 原畫質直出 |
| 影音同步誤差 | 控制在 ±30ms 以內 |
| 資源佔用 | 發送端 CPU 佔用率低於 15%（依賴硬體編碼）；Android TV 端長期播放不發生記憶體洩漏 |
| APK 體積控制 | Android 端僅打包必要 ABI（手機 arm64-v8a，TV 依設備支援 armeabi-v7a / arm64-v8a），Rust release profile 啟用 `lto = true` 與 `strip = true` |

## 7. 建議開發階段（Milestones）

### Phase 1：Rust 核心與「本地影片推流」MVP

- 完成 cast-core 的 mDNS 探索、控制通道與內網 HTTP Range Server。
- 完成 Android TV 接收端（Media3）與 Windows GPUI 簡易發送端，跑通「選片/拖放 ➔ 電視秒開播放 + 進度條控制」。

### Phase 2：Windows ➔ Android TV 即時鏡像

- 實作媒體通道二進位封包與 TV 端 MediaCodec + SurfaceView 渲染管線。
- 實作 Windows 端 WGC 抓畫面、WASAPI 抓聲音與硬體編碼串接。

### Phase 3：Android 手機 ➔ Android TV 即時鏡像

- 實作 android-sender 的 MediaProjection、AudioPlaybackCapture 與前景服務，複用同一套 Rust FFI 傳輸核心。

### Phase 4：穩定性與體驗優化

- 加入影音同步微調（A/V Sync）、斷線自動重連、IDR 關鍵幀快速恢復、PIN 碼配對與 TV 端設定介面。
