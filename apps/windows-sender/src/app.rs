//! 發送端主畫面：設備清單、推流與遙控（規格書 4.2「介面功能規劃」）。

use std::path::PathBuf;

use cast_core::discovery::DiscoveredDevice;
use cast_protocol::control::{PlaybackAction, PlaybackState, VideoCodec};
use gpui::{
    div, prelude::FluentBuilder as _, px, AppContext as _, Context, Entity, ExternalPaths,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Window,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::slider::{Slider, SliderEvent, SliderState};
use gpui_component::{h_flex, v_flex, ActiveTheme as _, Disableable as _};

use crate::bridge::{Bridge, Command, Event, MirrorSettings, MirrorStats};
use crate::capture::{self, SourceId, SourceInfo};
use crate::hwenc;
use crate::opus_audio;

/// 解析度選項：名稱與最大寬高（依來源比例縮小，不放大）。
const RESOLUTIONS: &[(&str, u32, u32)] = &[
    ("720p", 1280, 720),
    ("1080p", 1920, 1080),
    ("1440p", 2560, 1440),
    ("4K", 3840, 2160),
];
/// 4K 只能搭配顯示卡 HEVC 編碼（規格書 6：可選 4K@30/60 HEVC）。
const RES_4K: usize = 3;
const FPS_OPTIONS: &[u32] = &[30, 60];
const DEFAULT_BITRATE_MBPS: f32 = 8.;

#[derive(Clone, Copy)]
enum PinKey {
    Digit(char),
    Back,
    Submit,
    Cancel,
}

const VIDEO_EXTS: &[&str] = &["mp4", "mkv", "mov", "m4v", "webm", "avi", "ts", "m2ts"];
const SUB_EXTS: &[&str] = &["srt", "ass", "ssa", "vtt"];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Mirror,
    Cast,
}

#[derive(Clone, PartialEq)]
enum MirrorPhase {
    Idle,
    Starting,
    Running {
        width: u32,
        height: u32,
        fps: u32,
        audio: Option<&'static str>,
        encoder: String,
    },
}

#[derive(Clone, PartialEq)]
enum Link {
    Idle,
    Connecting(String),
    Connected(String),
    /// 意外斷線，正在自動重連。
    Reconnecting(String),
}

/// 電視要求 PIN 時的輸入狀態。
#[derive(Clone, PartialEq)]
struct PinEntry {
    digits: String,
    attempts_left: u8,
    retry: bool,
}

pub struct SenderApp {
    commands: flume::Sender<Command>,
    devices: Vec<DiscoveredDevice>,
    link: Link,
    pin: Option<PinEntry>,
    latency_ms: Option<u32>,
    notice: Option<SharedString>,
    video: Option<PathBuf>,
    subtitle: Option<PathBuf>,
    now_playing: Option<String>,
    state: PlaybackState,
    position_ms: u64,
    duration_ms: Option<u64>,
    seek: Entity<SliderState>,
    seeking: bool,
    volume: Entity<SliderState>,
    tab: Tab,
    sources: Vec<SourceInfo>,
    source: Option<SourceId>,
    resolution: usize,
    fps: u32,
    with_audio: bool,
    /// 想用 HEVC。
    hevc: bool,
    /// 聲音用 Opus 壓縮。
    opus: bool,
    /// 優先用顯示卡硬體編碼。
    hardware: bool,
    /// 顯示卡的 H.264 / HEVC 編碼器名稱（沒有就是 None）。
    hw_h264: Option<String>,
    hw_hevc: Option<String>,
    bitrate: Entity<SliderState>,
    mirror: MirrorPhase,
    mirror_stats: Option<MirrorStats>,
    _subscriptions: Vec<Subscription>,
}

impl SenderApp {
    pub fn new(bridge: Bridge, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let seek = cx.new(|_| {
            SliderState::new()
                .min(0.)
                .max(1.)
                .step(1.)
                .default_value(0.)
        });
        let volume = cx.new(|_| {
            SliderState::new()
                .min(0.)
                .max(100.)
                .step(1.)
                .default_value(50.)
        });

        let bitrate = cx.new(|_| {
            SliderState::new()
                .min(2.)
                .max(50.)
                .step(1.)
                .default_value(DEFAULT_BITRATE_MBPS)
        });

        let subscriptions = vec![
            cx.subscribe_in(&seek, window, |this, _, ev: &SliderEvent, _, _| match ev {
                SliderEvent::Change(_) => this.seeking = true,
                SliderEvent::Release(v) => {
                    this.seeking = false;
                    let position_ms = (v.end().max(0.) * 1000.) as u64;
                    this.send(Command::Playback(PlaybackAction::Seek { position_ms }));
                }
            }),
            cx.subscribe_in(&volume, window, |this, _, ev: &SliderEvent, _, _| {
                if let SliderEvent::Release(v) = ev {
                    let volume = v.end().clamp(0., 100.) as u8;
                    this.send(Command::Playback(PlaybackAction::SetVolume { volume }));
                }
            }),
            cx.subscribe_in(&bitrate, window, |this, _, ev: &SliderEvent, _, cx| {
                if let SliderEvent::Release(_) = ev {
                    // 鏡像中直接套用新的碼率。
                    if matches!(this.mirror, MirrorPhase::Running { .. }) {
                        this.send(Command::MirrorBitrate(this.bitrate_kbps(cx)));
                    }
                    cx.notify();
                }
            }),
        ];

        // 核心事件 → 介面狀態。
        let events = bridge.events;
        cx.spawn_in(window, async move |this, cx| {
            while let Ok(ev) = events.recv_async().await {
                if this
                    .update_in(cx, |this, window, cx| this.apply(ev, window, cx))
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();

        Self {
            commands: bridge.commands,
            devices: Vec::new(),
            link: Link::Idle,
            pin: None,
            latency_ms: None,
            notice: None,
            video: None,
            subtitle: None,
            now_playing: None,
            state: PlaybackState::Idle,
            position_ms: 0,
            duration_ms: None,
            seek,
            seeking: false,
            volume,
            tab: Tab::Mirror,
            sources: Vec::new(),
            source: None,
            resolution: 1,
            fps: 30,
            with_audio: true,
            hevc: false,
            opus: false,
            hardware: true,
            hw_h264: hwenc::probe(VideoCodec::H264),
            hw_hevc: hwenc::probe(VideoCodec::Hevc),
            bitrate,
            mirror: MirrorPhase::Idle,
            mirror_stats: None,
            _subscriptions: subscriptions,
        }
        .with_sources()
    }

    fn with_sources(mut self) -> Self {
        self.refresh_sources();
        self
    }

    /// 重新列出螢幕與視窗；原本選的若還在就保留。
    fn refresh_sources(&mut self) {
        self.sources = capture::list_sources();
        if !self
            .source
            .is_some_and(|id| self.sources.iter().any(|s| s.id == id))
        {
            self.source = self.sources.first().map(|s| s.id);
        }
    }

    fn bitrate_kbps(&self, cx: &Context<Self>) -> u32 {
        (self.bitrate.read(cx).value().end().clamp(1., 100.) * 1000.) as u32
    }

    fn start_mirror(&mut self, cx: &Context<Self>) {
        let Some(source) = self.source else {
            self.notice = Some("請先選擇要鏡像的螢幕或視窗".into());
            return;
        };
        let (_, max_width, max_height) = RESOLUTIONS[self.resolution];
        self.notice = None;
        self.mirror = MirrorPhase::Starting;
        self.send(Command::StartMirror(MirrorSettings {
            source,
            max_width,
            max_height,
            fps: self.fps,
            bitrate_kbps: self.bitrate_kbps(cx),
            audio: self.with_audio,
            hevc: self.hevc && self.hw_hevc.is_some(),
            hardware: self.hardware,
            opus: self.opus,
        }));
    }

    fn send(&self, cmd: Command) {
        let _ = self.commands.send(cmd);
    }

    fn apply(&mut self, ev: Event, window: &mut Window, cx: &mut Context<Self>) {
        match ev {
            Event::DeviceFound(d) => {
                self.devices
                    .retain(|x| x.fullname != d.fullname && x.txt.id != d.txt.id);
                self.devices.push(d);
                self.devices.sort_by(|a, b| a.txt.name.cmp(&b.txt.name));
            }
            Event::DeviceLost { fullname } => self.devices.retain(|x| x.fullname != fullname),
            Event::DiscoveryFailed(e) => self.notice = Some(format!("無法掃描區網：{e}").into()),
            Event::Connecting { name } => {
                self.link = Link::Connecting(name);
                self.pin = None;
                self.notice = Some("如果電視上跳出詢問，請按「允許」".into());
            }
            Event::PinRequired {
                attempts_left,
                retry,
            } => {
                self.pin = Some(PinEntry {
                    digits: String::new(),
                    attempts_left,
                    retry,
                });
                self.notice = None;
            }
            Event::Reconnecting { name } => {
                self.link = Link::Reconnecting(name);
                self.mirror_stats = None;
                self.notice = Some("與電視的連線中斷，正在自動重新連線…".into());
            }
            Event::Latency(ms) => self.latency_ms = ms,
            Event::Connected { name } => {
                self.link = Link::Connected(name);
                self.pin = None;
                self.latency_ms = None;
                self.notice = None;
            }
            Event::ConnectFailed(e) => {
                self.link = Link::Idle;
                self.pin = None;
                self.notice = Some(format!("連線失敗：{e}").into());
            }
            Event::Disconnected(reason) => {
                self.link = Link::Idle;
                self.pin = None;
                self.mirror = MirrorPhase::Idle;
                self.mirror_stats = None;
                self.now_playing = None;
                self.state = PlaybackState::Idle;
                self.notice = Some(format!("已中斷連線（{reason}）").into());
            }
            Event::CastStarted { title } => {
                self.now_playing = Some(title);
                self.notice = None;
            }
            Event::MirrorPending => {
                self.mirror = MirrorPhase::Starting;
                self.mirror_stats = None;
            }
            Event::MirrorStarted {
                width,
                height,
                fps,
                audio,
                encoder,
                note,
            } => {
                self.mirror = MirrorPhase::Running {
                    width,
                    height,
                    fps,
                    audio,
                    encoder,
                };
                let no_audio =
                    (self.with_audio && audio.is_none()).then(|| "無法錄到電腦的聲音".to_string());
                let notes: Vec<String> = note.into_iter().chain(no_audio).collect();
                self.notice = (!notes.is_empty())
                    .then(|| format!("畫面已開始鏡像。{}。", notes.join("；")).into());
                // 推送影片會被鏡像取代。
                self.now_playing = None;
            }
            Event::MirrorStats(stats) => self.mirror_stats = Some(stats),
            Event::MirrorStopped(reason) => {
                self.mirror = MirrorPhase::Idle;
                self.mirror_stats = None;
                self.notice = Some(reason.into());
            }
            Event::MirrorFailed(e) => {
                self.mirror = MirrorPhase::Idle;
                self.mirror_stats = None;
                self.notice = Some(format!("無法鏡像：{e}").into());
            }
            Event::CastFailed(e) => self.notice = Some(format!("無法推送影片：{e}").into()),
            Event::Status {
                state,
                position_ms,
                duration_ms,
                volume,
            } => {
                self.state = state;
                self.position_ms = position_ms;
                self.duration_ms = duration_ms;
                if !self.seeking {
                    let max = duration_ms.map(|d| d as f32 / 1000.).unwrap_or(1.).max(1.);
                    self.seek.update(cx, |s, cx| {
                        s.set_max(max, window, cx);
                        s.set_value(position_ms as f32 / 1000., window, cx);
                    });
                }
                self.volume
                    .update(cx, |s, cx| s.set_value(volume as f32, window, cx));
            }
        }
        cx.notify();
    }

    fn set_paths(&mut self, paths: &[PathBuf]) {
        for p in paths {
            match ext_of(p).as_deref() {
                Some(e) if VIDEO_EXTS.contains(&e) => self.video = Some(p.clone()),
                Some(e) if SUB_EXTS.contains(&e) => self.subtitle = Some(p.clone()),
                _ => self.notice = Some(format!("不支援的檔案：{}", p.display()).into()),
            }
        }
    }

    fn pick_video(&mut self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let file = rfd::AsyncFileDialog::new()
                .set_title("選擇影片")
                .add_filter("影片", VIDEO_EXTS)
                .pick_file()
                .await;
            if let Some(f) = file {
                let path = f.path().to_path_buf();
                let _ = this.update(cx, |this, cx| {
                    this.set_paths(&[path]);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn pick_subtitle(&mut self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let file = rfd::AsyncFileDialog::new()
                .set_title("選擇字幕")
                .add_filter("字幕", SUB_EXTS)
                .pick_file()
                .await;
            if let Some(f) = file {
                let path = f.path().to_path_buf();
                let _ = this.update(cx, |this, cx| {
                    this.subtitle = Some(path);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn cast(&mut self) {
        if let Some(video) = self.video.clone() {
            self.send(Command::Cast {
                video,
                subtitle: self.subtitle.clone(),
            });
        }
    }

    fn render_devices(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let border = theme.border;
        let connected = match &self.link {
            Link::Connected(n) | Link::Connecting(n) | Link::Reconnecting(n) => Some(n.clone()),
            Link::Idle => None,
        };
        v_flex()
            .w(px(300.))
            .h_full()
            .p_4()
            .gap_2()
            .border_r_1()
            .border_color(border)
            .child(div().text_lg().child("電視"))
            .when(self.devices.is_empty(), |el| {
                el.child(
                    div()
                        .text_sm()
                        .text_color(muted)
                        .child("正在掃描同網段的 Android TV…"),
                )
            })
            .children(self.devices.iter().enumerate().map(|(i, d)| {
                let device = d.clone();
                let is_current = connected.as_deref() == Some(d.txt.name.as_str());
                let addr = d
                    .preferred_addr()
                    .map(|a| a.to_string())
                    .unwrap_or_default();
                h_flex()
                    .gap_2()
                    .justify_between()
                    .child(v_flex().child(div().child(d.txt.name.clone())).child(
                        div().text_xs().text_color(muted).child(format!(
                            "{addr} · {}{}",
                            if d.txt.max_res.is_empty() {
                                "-"
                            } else {
                                &d.txt.max_res
                            },
                            if is_current && matches!(self.link, Link::Connected(_)) {
                                format!(" · {}", latency_label(self.latency_ms))
                            } else {
                                String::new()
                            }
                        )),
                    ))
                    .child(
                        Button::new(("connect", i))
                            .label(if is_current { "已選擇" } else { "連線" })
                            .when(!is_current, |b| b.primary())
                            .disabled(is_current)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.send(Command::Connect(device.clone()));
                                cx.notify();
                            })),
                    )
            }))
            .when(
                matches!(self.link, Link::Connected(_) | Link::Reconnecting(_)),
                |el| {
                    el.child(
                        Button::new("disconnect")
                            .label(if matches!(self.link, Link::Reconnecting(_)) {
                                "停止重新連線"
                            } else {
                                "中斷連線"
                            })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.send(Command::Disconnect);
                                cx.notify();
                            })),
                    )
                },
            )
    }

    fn pin_key(&mut self, key: PinKey) {
        let Some(pin) = &mut self.pin else { return };
        match key {
            PinKey::Digit(d) if pin.digits.len() < 4 => pin.digits.push(d),
            PinKey::Digit(_) => {}
            PinKey::Back => {
                pin.digits.pop();
            }
            PinKey::Submit if pin.digits.len() == 4 => {
                let digits = std::mem::take(&mut pin.digits);
                self.pin = None;
                self.send(Command::SubmitPin(Some(digits)));
            }
            PinKey::Submit => {}
            PinKey::Cancel => {
                self.pin = None;
                self.send(Command::SubmitPin(None));
            }
        }
    }

    /// 規格書 3.2：輸入電視上顯示的 4 位數 PIN。
    fn render_pin(&mut self, pin: PinEntry, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let danger = theme.danger;
        let border = theme.border;
        let slots = (0..4).map(|i| {
            div()
                .w(px(44.))
                .h(px(52.))
                .flex()
                .items_center()
                .justify_center()
                .rounded_md()
                .border_1()
                .border_color(border)
                .text_xl()
                .child(
                    pin.digits
                        .chars()
                        .nth(i)
                        .map(|c| c.to_string())
                        .unwrap_or_default(),
                )
        });
        let key = |label: &'static str, k: PinKey, cx: &mut Context<Self>| {
            Button::new(SharedString::from(format!("pin-{label}")))
                .label(label)
                .w(px(64.))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.pin_key(k);
                    cx.notify();
                }))
        };
        let digit_row = |digits: [char; 3], cx: &mut Context<Self>| {
            h_flex().gap_2().children(digits.map(|d| {
                Button::new(SharedString::from(format!("pin-{d}")))
                    .label(d.to_string())
                    .w(px(64.))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.pin_key(PinKey::Digit(d));
                        cx.notify();
                    }))
            }))
        };
        v_flex()
            .gap_3()
            .p_4()
            .rounded_lg()
            .border_1()
            .border_color(border)
            .child(div().text_lg().child("請輸入電視上顯示的 PIN 碼"))
            .when(pin.retry, |el| {
                el.child(
                    div()
                        .text_sm()
                        .text_color(danger)
                        .child(format!("PIN 不對，還可以再試 {} 次", pin.attempts_left)),
                )
            })
            .when(!pin.retry, |el| {
                el.child(
                    div()
                        .text_sm()
                        .text_color(muted)
                        .child("配對一次之後，這台電腦下次會自動連上。"),
                )
            })
            .child(h_flex().gap_2().children(slots))
            .child(digit_row(['1', '2', '3'], cx))
            .child(digit_row(['4', '5', '6'], cx))
            .child(digit_row(['7', '8', '9'], cx))
            .child(
                h_flex().gap_2().child(key("←", PinKey::Back, cx)).child(
                    Button::new("pin-0")
                        .label("0")
                        .w(px(64.))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.pin_key(PinKey::Digit('0'));
                            cx.notify();
                        })),
                ),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("pin-ok")
                            .primary()
                            .label("確定")
                            .disabled(pin.digits.len() != 4)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.pin_key(PinKey::Submit);
                                cx.notify();
                            })),
                    )
                    .child(key("取消", PinKey::Cancel, cx)),
            )
    }

    /// 右側：連線狀態、分頁（螢幕鏡像 / 推送影片）與內容。
    fn render_main(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let danger = theme.danger;
        let tab = self.tab;
        let tab_button = |id: &'static str, label: &'static str, which: Tab| {
            Button::new(id)
                .label(label)
                .when(tab == which, |b| b.primary())
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.tab = which;
                    if which == Tab::Mirror {
                        this.refresh_sources();
                    }
                    cx.notify();
                }))
        };
        v_flex()
            .flex_1()
            .h_full()
            .p_4()
            .gap_4()
            .child(
                h_flex()
                    .justify_between()
                    .child(
                        h_flex()
                            .gap_2()
                            .child(tab_button("tab-mirror", "螢幕鏡像", Tab::Mirror))
                            .child(tab_button("tab-cast", "推送影片", Tab::Cast)),
                    )
                    .child(div().text_sm().text_color(muted).child(match &self.link {
                        Link::Idle => "尚未連線".to_string(),
                        Link::Connecting(n) => format!("正在連線「{n}」…"),
                        Link::Connected(n) => {
                            format!("已連線「{n}」 · {}", latency_label(self.latency_ms))
                        }
                        Link::Reconnecting(n) => format!("正在重新連線「{n}」…"),
                    })),
            )
            .when_some(self.pin.clone(), |el, pin| {
                el.child(self.render_pin(pin, cx).into_any_element())
            })
            .when_some(self.notice.clone(), |el, n| {
                el.child(div().text_sm().text_color(danger).child(n))
            })
            .map(|el| match tab {
                Tab::Mirror => el.child(self.render_mirror(cx).into_any_element()),
                Tab::Cast => el.child(self.render_cast(cx).into_any_element()),
            })
    }

    /// 規格書 4.2「鏡像設定區」：來源、解析度、FPS、編碼、碼率。
    fn render_mirror(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let border = theme.border;
        let connected = matches!(self.link, Link::Connected(_));
        let busy = self.mirror != MirrorPhase::Idle;
        let bitrate_mbps = self.bitrate.read(cx).value().end().round() as u32;

        let row = |label: &'static str| {
            h_flex()
                .gap_2()
                .items_center()
                .child(div().w(px(72.)).text_sm().text_color(muted).child(label))
        };

        let sources = v_flex()
            .id("mirror-sources")
            .h(px(180.))
            .overflow_y_scroll()
            .p_1()
            .gap_1()
            .rounded_md()
            .border_1()
            .border_color(border)
            .when(self.sources.is_empty(), |el| {
                el.child(
                    div()
                        .p_2()
                        .text_sm()
                        .text_color(muted)
                        .child("找不到可以鏡像的螢幕或視窗，按「重新整理」再試一次。"),
                )
            })
            .children(self.sources.iter().enumerate().map(|(i, src)| {
                let id = src.id;
                let selected = self.source == Some(id);
                Button::new(("source", i))
                    .label(src.label.clone())
                    .w_full()
                    .when(selected, |b| b.primary())
                    .disabled(busy)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.source = Some(id);
                        cx.notify();
                    }))
            }));

        let status = match &self.mirror {
            MirrorPhase::Idle => "尚未開始鏡像".to_string(),
            MirrorPhase::Starting => "等待電視準備…".to_string(),
            MirrorPhase::Running {
                width,
                height,
                fps,
                audio,
                encoder,
            } => {
                let mut s = format!(
                    "鏡像中：{width}×{height} @ {fps} FPS{} · {encoder}",
                    audio
                        .map(|a| format!("，含聲音（{a}）"))
                        .unwrap_or_default()
                );
                if let Some(st) = &self.mirror_stats {
                    s.push_str(&format!(
                        " · 實際 {:.0} FPS · {:.1} Mbps · 編碼 {:.1} ms",
                        st.fps, st.mbps, st.encode_ms
                    ));
                    let target = self.bitrate_kbps(cx);
                    if st.bitrate_kbps + 100 < target {
                        s.push_str(&format!(
                            " · 網路較慢，碼率自動降到 {:.1} Mbps",
                            st.bitrate_kbps as f32 / 1000.
                        ));
                    }
                    if st.dropped > 0 {
                        s.push_str(&format!(" · 網路塞車丟了 {} 包", st.dropped));
                    }
                }
                s
            }
        };

        v_flex()
            .gap_3()
            .child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .child(div().text_lg().child("選擇要鏡像的螢幕或視窗"))
                    .child(
                        Button::new("refresh-sources")
                            .label("重新整理")
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.refresh_sources();
                                cx.notify();
                            })),
                    ),
            )
            .child(sources)
            .child(row("解析度").children(RESOLUTIONS.iter().enumerate().map(
                |(i, (name, _, _))| {
                    Button::new(("res", i))
                        .label(*name)
                        .when(self.resolution == i, |b| b.primary())
                        .disabled(busy || (i == RES_4K && self.hw_hevc.is_none()))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.resolution = i;
                            if i == RES_4K {
                                this.hevc = true;
                                this.hardware = true;
                            }
                            cx.notify();
                        }))
                },
            )))
            .child(row("FPS").children(FPS_OPTIONS.iter().map(|&fps| {
                Button::new(("fps", fps as usize))
                    .label(fps.to_string())
                    .when(self.fps == fps, |b| b.primary())
                    .disabled(busy)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.fps = fps;
                        cx.notify();
                    }))
            })))
            .child(
                row("編碼")
                    .child(
                        Button::new("codec-h264")
                            .label("H.264")
                            .when(!self.hevc, |b| b.primary())
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.hevc = false;
                                this.resolution = this.resolution.min(RES_4K - 1);
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("codec-hevc")
                            .label("HEVC（省頻寬）")
                            .when(self.hevc, |b| b.primary())
                            .disabled(busy || self.hw_hevc.is_none())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.hevc = true;
                                this.hardware = true;
                                cx.notify();
                            })),
                    )
                    .when(self.hw_hevc.is_none(), |el| {
                        el.child(
                            div()
                                .text_sm()
                                .text_color(muted)
                                .child("這台電腦的顯示卡不支援 HEVC 編碼"),
                        )
                    }),
            )
            .child(
                row("編碼器")
                    .child(
                        Button::new("enc-hw")
                            .label("顯示卡優先")
                            .when(self.hardware, |b| b.primary())
                            .disabled(busy || (self.hw_h264.is_none() && self.hw_hevc.is_none()))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.hardware = true;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("enc-sw")
                            .label("軟體（OpenH264）")
                            .when(!self.hardware, |b| b.primary())
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.hardware = false;
                                this.hevc = false;
                                this.resolution = this.resolution.min(RES_4K - 1);
                                cx.notify();
                            })),
                    )
                    .child(div().text_sm().text_color(muted).child(
                        match (&self.hw_h264, self.hardware) {
                            (Some(name), true) => name.clone(),
                            (None, _) => "找不到顯示卡編碼器，會用軟體編碼".to_string(),
                            (Some(_), false) => "比較吃 CPU，但每台電腦都能用".to_string(),
                        },
                    )),
            )
            .child(
                row("碼率")
                    .child(Slider::new(&self.bitrate).w(px(240.)))
                    .child(div().text_sm().child(format!("{bitrate_mbps} Mbps"))),
            )
            .child(
                row("聲音").child(
                    Button::new("mirror-audio")
                        .label(if self.with_audio {
                            "傳送電腦聲音：開"
                        } else {
                            "傳送電腦聲音：關"
                        })
                        .when(self.with_audio, |b| b.primary())
                        .disabled(busy)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.with_audio = !this.with_audio;
                            cx.notify();
                        })),
                ),
            )
            .child(
                row("聲音格式")
                    .child(
                        Button::new("audio-pcm")
                            .label("PCM（延遲最低）")
                            .when(!self.opus, |b| b.primary())
                            .disabled(busy || !self.with_audio)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.opus = false;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("audio-opus")
                            .label("Opus（省頻寬）")
                            .when(self.opus, |b| b.primary())
                            .disabled(busy || !self.with_audio || !opus_audio::available())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.opus = true;
                                cx.notify();
                            })),
                    )
                    .child(div().text_sm().text_color(muted).child(if self.opus {
                        "約 128 kbps，適合 Wi-Fi 較擠時"
                    } else {
                        "約 1.5 Mbps，區網通常沒問題"
                    })),
            )
            .child(
                h_flex()
                    .gap_3()
                    .items_center()
                    .child(if busy {
                        Button::new("mirror-toggle")
                            .danger()
                            .label("停止鏡像")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.send(Command::StopMirror);
                                cx.notify();
                            }))
                    } else {
                        Button::new("mirror-toggle")
                            .primary()
                            .label("開始鏡像")
                            .disabled(!connected || self.source.is_none())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.start_mirror(cx);
                                cx.notify();
                            }))
                    })
                    .child(div().text_sm().text_color(muted).child(status)),
            )
            .when(!connected, |el| {
                el.child(
                    div()
                        .text_sm()
                        .text_color(muted)
                        .child("先在左邊選一台電視並連線，再開始鏡像。"),
                )
            })
    }

    fn render_cast(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let border = theme.border;
        let drop_bg = theme.muted;
        let connected = matches!(self.link, Link::Connected(_));
        let file_label = |p: &Option<PathBuf>, empty: &str| -> String {
            p.as_ref()
                .and_then(|p| p.file_name())
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| empty.to_string())
        };

        v_flex()
            .gap_4()
            .child(
                v_flex()
                    .id("drop-zone")
                    .p_6()
                    .gap_2()
                    .items_center()
                    .rounded_lg()
                    .border_1()
                    .border_dashed()
                    .border_color(border)
                    .bg(drop_bg)
                    .child(div().child("把影片（或字幕）拖到這裡"))
                    .child(div().text_sm().text_color(muted).child(format!(
                        "影片：{}　字幕：{}",
                        file_label(&self.video, "未選擇"),
                        file_label(&self.subtitle, "無")
                    )))
                    .on_drop(cx.listener(|this, paths: &ExternalPaths, _, cx| {
                        this.set_paths(paths.paths());
                        cx.notify();
                    })),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("pick-video")
                            .label("選擇影片")
                            .on_click(cx.listener(|this, _, _, cx| this.pick_video(cx))),
                    )
                    .child(
                        Button::new("pick-sub")
                            .label("選擇字幕")
                            .on_click(cx.listener(|this, _, _, cx| this.pick_subtitle(cx))),
                    )
                    .child(
                        Button::new("cast")
                            .primary()
                            .label("推送到電視")
                            .disabled(!connected || self.video.is_none())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.cast();
                                cx.notify();
                            })),
                    ),
            )
            .child(self.render_remote(connected, cx))
    }

    fn render_remote(&mut self, connected: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let playing = self.state == PlaybackState::Playing;
        let can_control = connected && self.now_playing.is_some();
        let time = format!(
            "{} / {}",
            fmt_ms(self.position_ms),
            self.duration_ms
                .map(fmt_ms)
                .unwrap_or_else(|| "--:--".into())
        );
        v_flex()
            .gap_3()
            .pt_4()
            .child(div().text_lg().child("遙控"))
            .child(
                div()
                    .text_sm()
                    .text_color(muted)
                    .child(match &self.now_playing {
                        Some(t) => format!("正在播放：{t}（{}）", state_label(self.state)),
                        None => "還沒有推送影片".into(),
                    }),
            )
            .child(
                h_flex()
                    .gap_3()
                    .items_center()
                    .child(Slider::new(&self.seek).flex_1().disabled(!can_control))
                    .child(div().text_sm().w(px(120.)).child(time)),
            )
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(
                        Button::new("play-pause")
                            .primary()
                            .label(if playing { "暫停" } else { "播放" })
                            .disabled(!can_control)
                            .on_click(cx.listener(move |this, _, _, _| {
                                this.send(Command::Playback(if playing {
                                    PlaybackAction::Pause
                                } else {
                                    PlaybackAction::Play
                                }));
                            })),
                    )
                    .child(
                        Button::new("stop")
                            .label("停止")
                            .disabled(!can_control)
                            .on_click(cx.listener(|this, _, _, _| {
                                this.send(Command::Playback(PlaybackAction::Stop));
                            })),
                    )
                    .child(div().pl_4().text_sm().child("音量"))
                    .child(Slider::new(&self.volume).w(px(180.)).disabled(!connected)),
            )
    }
}

impl Render for SenderApp {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let bg = cx.theme().background;
        let fg = cx.theme().foreground;
        h_flex()
            .size_full()
            .bg(bg)
            .text_color(fg)
            .child(self.render_devices(cx))
            .child(self.render_main(cx))
    }
}

fn ext_of(p: &std::path::Path) -> Option<String> {
    p.extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
}

/// 連線狀態列的延遲文字。
fn latency_label(ms: Option<u32>) -> String {
    match ms {
        Some(ms) => format!("延遲 {ms} ms"),
        None => "延遲測量中".into(),
    }
}

fn fmt_ms(ms: u64) -> String {
    let s = ms / 1000;
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, (s / 60) % 60, s % 60)
    } else {
        format!("{:02}:{:02}", s / 60, s % 60)
    }
}

fn state_label(s: PlaybackState) -> &'static str {
    match s {
        PlaybackState::Idle => "待機",
        PlaybackState::Buffering => "緩衝中",
        PlaybackState::Playing => "播放中",
        PlaybackState::Paused => "已暫停",
        PlaybackState::Ended => "已結束",
        PlaybackState::Error => "播放錯誤",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_time() {
        assert_eq!(fmt_ms(0), "00:00");
        assert_eq!(fmt_ms(61_000), "01:01");
        assert_eq!(fmt_ms(3_723_000), "1:02:03");
    }

    #[test]
    fn latency_label_formats() {
        assert_eq!(latency_label(Some(12)), "延遲 12 ms");
        assert_eq!(latency_label(None), "延遲測量中");
    }

    #[test]
    fn extension_is_case_insensitive() {
        assert_eq!(
            ext_of(std::path::Path::new("a/B.MKV")).as_deref(),
            Some("mkv")
        );
    }
}
