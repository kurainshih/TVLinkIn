//! 發送端主畫面：設備清單、推流與遙控（規格書 4.2「介面功能規劃」）。

use std::path::PathBuf;

use cast_core::discovery::DiscoveredDevice;
use cast_protocol::control::{PlaybackAction, PlaybackState};
use gpui::{
    div, prelude::FluentBuilder as _, px, AppContext as _, Context, Entity, ExternalPaths,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString, Styled as _,
    Subscription, Window,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::slider::{Slider, SliderEvent, SliderState};
use gpui_component::{h_flex, v_flex, ActiveTheme as _, Disableable as _};

use crate::bridge::{Bridge, Command, Event};

const VIDEO_EXTS: &[&str] = &["mp4", "mkv", "mov", "m4v", "webm", "avi", "ts", "m2ts"];
const SUB_EXTS: &[&str] = &["srt", "ass", "ssa", "vtt"];

#[derive(Clone, PartialEq)]
enum Link {
    Idle,
    Connecting(String),
    Connected(String),
}

pub struct SenderApp {
    commands: flume::Sender<Command>,
    devices: Vec<DiscoveredDevice>,
    link: Link,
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
            _subscriptions: subscriptions,
        }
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
                self.notice = Some("請在電視上按「允許」".into());
            }
            Event::Latency(ms) => self.latency_ms = ms,
            Event::Connected { name } => {
                self.link = Link::Connected(name);
                self.latency_ms = None;
                self.notice = None;
            }
            Event::ConnectFailed(e) => {
                self.link = Link::Idle;
                self.notice = Some(format!("連線失敗：{e}").into());
            }
            Event::Disconnected(reason) => {
                self.link = Link::Idle;
                self.now_playing = None;
                self.state = PlaybackState::Idle;
                self.notice = Some(format!("已中斷連線（{reason}）").into());
            }
            Event::CastStarted { title } => {
                self.now_playing = Some(title);
                self.notice = None;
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
            Link::Connected(n) | Link::Connecting(n) => Some(n.clone()),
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
            .when(matches!(self.link, Link::Connected(_)), |el| {
                el.child(
                    Button::new("disconnect")
                        .label("中斷連線")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.send(Command::Disconnect);
                            cx.notify();
                        })),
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
            .flex_1()
            .h_full()
            .p_4()
            .gap_4()
            .child(
                h_flex()
                    .justify_between()
                    .child(div().text_lg().child("推流到電視"))
                    .child(div().text_sm().text_color(muted).child(match &self.link {
                        Link::Idle => "尚未連線".to_string(),
                        Link::Connecting(n) => format!("正在連線「{n}」…"),
                        Link::Connected(n) => {
                            format!("已連線「{n}」 · {}", latency_label(self.latency_ms))
                        }
                    })),
            )
            .when_some(self.notice.clone(), |el, n| {
                el.child(div().text_sm().text_color(theme.danger).child(n))
            })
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
            .child(
                div().pt_4().text_xs().text_color(muted).child(
                    "螢幕鏡像（全螢幕 / 指定視窗、解析度、FPS、編碼、碼率）將在第二階段加入。",
                ),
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
            .child(self.render_cast(cx))
    }
}

fn ext_of(p: &std::path::Path) -> Option<String> {
    p.extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
}

/// 連線狀態列的延遲文字。目前碼率要等第二階段的鏡像模式才有。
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
