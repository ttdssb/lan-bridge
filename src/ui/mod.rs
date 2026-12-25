pub mod anim;
pub mod theme;
pub mod widgets;

use std::path::PathBuf;
use std::time::{Duration, Instant};

use egui::{
    Align, Align2, Color32, ComboBox, CornerRadius, FontId, Id, Key, Layout, Margin, Order, Rect,
    RichText, ScrollArea, Sense, Stroke, StrokeKind, TextEdit, Ui, pos2, vec2,
};

use anim::{AnimEngine, LiquidVuState};
use theme::{inset_well, palette, surface_card};
use widgets::{
    breathing_dot, draw_chevron, draw_drop_icon, draw_headphones_icon, draw_mic_icon,
    draw_speaker_icon, draw_virtual_mic_icon, format_bytes, format_kbps, format_speed,
    hairline_divider, liquid_vu_bar, minimal_slider, mute_icon_button, refresh_icon_button,
    sanitize_preview, segmented_pill, smooth_progress_bar, spring_toggle, truncate_chars,
    truncate_path,
};

/// Compact, airy default window size tuned for the minimalist obsidian 3-tab layout.
#[allow(dead_code)]
pub const DEFAULT_WINDOW_SIZE: [f32; 2] = [760.0, 588.0];
#[allow(dead_code)]
pub const MIN_WINDOW_SIZE: [f32; 2] = [680.0, 520.0];

const FIREWALL_PS_CMD: &str = r#"New-NetFirewallRule -DisplayName "LanBridge UDP" -Direction Inbound -Protocol UDP -LocalPort 45800,45801 -Profile Private -Action Allow; New-NetFirewallRule -DisplayName "LanBridge TCP" -Direction Inbound -Protocol TCP -LocalPort 45802 -Profile Private -Action Allow"#;

// ---------------------------------------------------------------------------
// Public Decoupled Snapshot / Action Contract (wired by `core` in main.rs)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ChannelKind {
    SendSys,
    RecvSys,
    SendMic,
    RecvMic,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct UiDeviceOption {
    pub id: String,
    pub name: String,
    pub is_default: bool,
    pub is_virtual_cable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct UiPeer {
    pub hostname: String,
    pub ip: String,
    pub audio_port: u16,
    pub file_port: u16,
    pub sending_sys: bool,
    pub sending_mic: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct UiChannelState {
    pub enabled: bool,
    /// Independent gain / playback volume (`0.0..=2.0`, where `1.0` = 100%).
    pub volume: f32,
    pub muted: bool,
    /// Live RMS / peak VU level (`0.0..=1.0`).
    pub level: f32,
    pub selected_device_id: String,
    pub status_text: Option<String>,
}

impl Default for UiChannelState {
    fn default() -> Self {
        Self {
            enabled: false,
            volume: 1.0,
            muted: false,
            level: 0.0,
            selected_device_id: String::new(),
            status_text: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiTransferStatus {
    PendingApproval,
    Transferring,
    Completed,
    Rejected,
    Cancelled,
    Failed(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct UiTransfer {
    pub id: String,
    pub is_outgoing: bool,
    pub peer_ip: String,
    pub title: String,
    pub file_count: usize,
    pub total_bytes: u64,
    pub transferred_bytes: u64,
    pub speed_bps: f64,
    pub status: UiTransferStatus,
    pub save_path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct UiClipItem {
    pub from_host: String,
    pub peer_ip: String,
    pub text: String,
    pub time_str: String,
    pub is_outgoing: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiNotice {
    pub text: String,
    pub is_error: bool,
}

#[allow(dead_code)]
impl UiNotice {
    pub fn info(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            is_error: false,
        }
    }

    pub fn error(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            is_error: true,
        }
    }
}

#[derive(Debug, Clone)]
pub struct UiSnapshot {
    pub local_hostname: String,
    pub local_ips: Vec<String>,
    pub connected_peer_ip: Option<String>,
    /// Last configured peer IP used only to pre-fill the IP input on first frame without auto-connecting.
    pub saved_peer_ip: String,
    pub peer_online: bool,
    pub rtt_ms: Option<u32>,
    pub packet_loss_pct: f32,
    pub tx_kbps: f32,
    pub rx_kbps: f32,
    pub buffer_ms: u32,
    pub echo_excluded: bool,
    pub discovered_peers: Vec<UiPeer>,
    pub render_devices: Vec<UiDeviceOption>,
    pub capture_devices: Vec<UiDeviceOption>,
    pub send_sys: UiChannelState,
    pub recv_sys: UiChannelState,
    pub send_mic: UiChannelState,
    pub recv_mic: UiChannelState,
    pub mic_noise_gate_db: f32,
    pub recv_mic_routed_to_virtual_cable: bool,
    pub recv_mic_needs_virtual_cable: bool,
    pub recv_mic_monitor_speaker: bool,
    pub recv_mic_device_name: Option<String>,
    pub save_dir: String,
    pub auto_accept_files: bool,
    pub transfers: Vec<UiTransfer>,
    pub clips: Vec<UiClipItem>,
    pub has_virtual_cable: bool,
    pub notice: Option<UiNotice>,
}

impl Default for UiSnapshot {
    fn default() -> Self {
        Self {
            local_hostname: String::new(),
            local_ips: Vec::new(),
            connected_peer_ip: None,
            saved_peer_ip: String::new(),
            peer_online: false,
            rtt_ms: None,
            packet_loss_pct: 0.0,
            tx_kbps: 0.0,
            rx_kbps: 0.0,
            buffer_ms: 30,
            echo_excluded: true,
            discovered_peers: Vec::new(),
            render_devices: Vec::new(),
            capture_devices: Vec::new(),
            send_sys: UiChannelState::default(),
            recv_sys: UiChannelState::default(),
            send_mic: UiChannelState::default(),
            recv_mic: UiChannelState::default(),
            mic_noise_gate_db: -45.0,
            recv_mic_routed_to_virtual_cable: false,
            recv_mic_needs_virtual_cable: false,
            recv_mic_monitor_speaker: false,
            recv_mic_device_name: None,
            save_dir: String::new(),
            auto_accept_files: false,
            transfers: Vec::new(),
            clips: Vec::new(),
            has_virtual_cable: false,
            notice: None,
        }
    }
}

#[derive(Debug, Clone)]
pub enum UiAction {
    ConnectPeer(String),
    DisconnectPeer,
    RefreshDevices,
    SetBufferMs(u32),
    SetChannelEnabled(ChannelKind, bool),
    SetChannelVolume(ChannelKind, f32),
    SetChannelMuted(ChannelKind, bool),
    SetChannelDevice(ChannelKind, String),
    SetMicNoiseGateDb(f32),
    SetRecvMicMonitorSpeaker(bool),
    OpenSoundRecordingSettings,
    OpenVbCableDownloadUrl,
    PickAndSendFiles,
    PickAndSendFolder,
    SendDroppedPaths(Vec<PathBuf>),
    SendClipboardText,
    SendCustomText(String),
    AcceptTransfer(String),
    RejectTransfer(String),
    CancelTransfer(String),
    OpenPath(String),
    PickSaveDir,
    SetAutoAcceptFiles(bool),
    CopyText(String),
}

pub trait UiBackend: 'static {
    fn snapshot(&self) -> UiSnapshot;
    fn dispatch(&self, action: UiAction);
}

// ---------------------------------------------------------------------------
// Minimalist Obsidian Desktop App (`eframe::App`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveTab {
    Audio,
    Files,
    Settings,
}

impl ActiveTab {
    fn index(self) -> usize {
        match self {
            ActiveTab::Audio => 0,
            ActiveTab::Files => 1,
            ActiveTab::Settings => 2,
        }
    }

    fn from_index(idx: usize) -> Self {
        match idx {
            1 => ActiveTab::Files,
            2 => ActiveTab::Settings,
            _ => ActiveTab::Audio,
        }
    }
}

pub struct LanBridgeApp {
    backend: Box<dyn UiBackend>,
    anim: AnimEngine,
    active_tab: ActiveTab,
    peer_drawer_open: bool,
    peer_ip_input: String,
    ip_initialized: bool,
    custom_text_input: String,
    refresh_spin_turns: f32,
    vu_send_sys: LiquidVuState,
    vu_recv_sys: LiquidVuState,
    vu_send_mic: LiquidVuState,
    vu_recv_mic: LiquidVuState,
    local_toast: Option<(String, bool, Instant)>,
    last_toast_text: String,
    last_toast_err: bool,
}

impl LanBridgeApp {
    pub fn new(cc: &eframe::CreationContext<'_>, backend: impl UiBackend) -> Self {
        theme::configure_fonts_and_theme(&cc.egui_ctx);
        Self {
            backend: Box::new(backend),
            anim: AnimEngine::default(),
            active_tab: ActiveTab::Audio,
            peer_drawer_open: false,
            peer_ip_input: String::new(),
            ip_initialized: false,
            custom_text_input: String::new(),
            refresh_spin_turns: 0.0,
            vu_send_sys: LiquidVuState::default(),
            vu_recv_sys: LiquidVuState::default(),
            vu_send_mic: LiquidVuState::default(),
            vu_recv_mic: LiquidVuState::default(),
            local_toast: None,
            last_toast_text: String::new(),
            last_toast_err: false,
        }
    }

    fn dispatch(&self, action: UiAction) {
        self.backend.dispatch(action);
    }

    fn show_local_toast(&mut self, text: impl Into<String>, is_error: bool) {
        self.local_toast = Some((text.into(), is_error, Instant::now()));
    }

    fn switch_tab(&mut self, next: ActiveTab) {
        if self.active_tab != next {
            self.active_tab = next;
            self.anim.reset_smooth(Id::new("tab_enter"), 0.0, 14.0);
        }
    }

    fn update_vu_meters(&mut self, snap: &UiSnapshot) {
        let dt = self.anim.dt();
        let a = self
            .vu_send_sys
            .update(snap.send_sys.level, snap.send_sys.enabled && !snap.send_sys.muted, dt);
        let b = self
            .vu_recv_sys
            .update(snap.recv_sys.level, snap.recv_sys.enabled && !snap.recv_sys.muted, dt);
        let c = self
            .vu_send_mic
            .update(snap.send_mic.level, snap.send_mic.enabled && !snap.send_mic.muted, dt);
        // RecvMic keeps live VU feedback even when awaiting VB-Cable so user sees incoming voice live!
        let d = self
            .vu_recv_mic
            .update(snap.recv_mic.level, snap.recv_mic.enabled && !snap.recv_mic.muted, dt);
        if a || b || c || d {
            self.anim.mark_active();
        }
    }

    // -----------------------------------------------------------------------
    // Slim Minimalist Top Bar + Smooth Slide-Down Peer Connection Drawer
    // -----------------------------------------------------------------------

    fn render_top_chrome(&mut self, ctx: &egui::Context, snap: &UiSnapshot) {
        let connected = snap
            .connected_peer_ip
            .as_deref()
            .map(|s| !s.is_empty())
            .unwrap_or(false);
        let has_pending_transfer = snap
            .transfers
            .iter()
            .any(|t| !t.is_outgoing && matches!(t.status, UiTransferStatus::PendingApproval));

        let drawer_t = self.anim.smooth(
            Id::new("peer_drawer_open"),
            if self.peer_drawer_open { 1.0 } else { 0.0 },
            15.0,
        );

        egui::TopBottomPanel::top("minimal_top_bar")
            .frame(
                egui::Frame::new()
                    .fill(palette::BG_CANVAS)
                    .inner_margin(Margin::symmetric(20, 11)),
            )
            .show(ctx, |ui| {
                let total_w = ui.available_width();
                let bar_h = 34.0;
                let (bar_rect, _) = ui.allocate_exact_size(vec2(total_w, bar_h), Sense::hover());

                // 1. Left: Compact clickable Peer Status Pill
                let left_rect = Rect::from_min_size(bar_rect.min, vec2(204.0, bar_h));
                let mut left_ui = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(left_rect)
                        .layout(Layout::left_to_right(Align::Center)),
                );
                self.render_peer_pill(&mut left_ui, snap, connected, drawer_t);

                // 2. Center: Perfectly centered Gliding Segmented Tab Pill (音频 | 传文件 | 设置)
                let seg_w = 72.0;
                let pill_total_w = seg_w * 3.0 + 6.0;
                let center_rect = Rect::from_center_size(
                    bar_rect.center(),
                    vec2(pill_total_w, 32.0),
                );
                let mut center_ui = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(center_rect)
                        .layout(Layout::left_to_right(Align::Center)),
                );
                let badge = if has_pending_transfer && self.active_tab != ActiveTab::Files {
                    Some(1)
                } else {
                    None
                };
                if let Some(new_idx) = segmented_pill(
                    &mut center_ui,
                    &mut self.anim,
                    Id::new("main_tabs"),
                    &["音频", "传文件", "设置"],
                    self.active_tab.index(),
                    seg_w,
                    32.0,
                    badge,
                ) {
                    self.switch_tab(ActiveTab::from_index(new_idx));
                }

                // 3. Right: Subtle Local IP copy chip + Rotating Refresh button
                let right_w = 178.0;
                let right_rect = Rect::from_min_size(
                    pos2(bar_rect.right() - right_w, bar_rect.top()),
                    vec2(right_w, bar_h),
                );
                let mut right_ui = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(right_rect)
                        .layout(Layout::right_to_left(Align::Center)),
                );
                right_ui.spacing_mut().item_spacing.x = 8.0;

                if refresh_icon_button(
                    &mut right_ui,
                    &mut self.anim,
                    Id::new("top_refresh_btn"),
                    &mut self.refresh_spin_turns,
                    "刷新音频设备与虚拟声卡",
                ) {
                    self.dispatch(UiAction::RefreshDevices);
                    self.show_local_toast("已刷新音频设备", false);
                }

                if let Some(local_ip) = snap.local_ips.first() {
                    let ip_resp = right_ui
                        .add(
                            egui::Button::new(
                                RichText::new(local_ip)
                                    .monospace()
                                    .size(11.5)
                                    .color(palette::TEXT_SECONDARY),
                            )
                            .fill(palette::BG_ELEVATED)
                            .stroke(Stroke::new(1.0_f32, palette::HAIRLINE))
                            .corner_radius(CornerRadius::same(8)),
                        )
                        .on_hover_text(format!(
                            "本机 {}\n点击复制局域网 IP",
                            snap.local_hostname
                        ));
                    if ip_resp.clicked() {
                        self.dispatch(UiAction::CopyText(local_ip.clone()));
                        self.show_local_toast(format!("已复制本机 IP: {local_ip}"), false);
                    }
                }
            });

        // Smooth Slide-Down Peer Connection Drawer
        if drawer_t > 0.01 {
            let full_h = 92.0;
            let cur_h = (full_h * drawer_t).round();
            egui::TopBottomPanel::top("peer_connection_drawer")
                .exact_height(cur_h)
                .frame(
                    egui::Frame::new()
                        .fill(palette::BG_SUBTLE_BAR)
                        .inner_margin(Margin::symmetric(20, 0)),
                )
                .show(ctx, |ui| {
                    ui.set_clip_rect(ui.max_rect());
                    ui.multiply_opacity(drawer_t);
                    self.render_peer_drawer_contents(ui, snap, connected);
                });
        }

        // Crisp 1px top-bar bottom hairline
        egui::TopBottomPanel::top("top_hairline")
            .exact_height(1.0)
            .frame(egui::Frame::new().fill(palette::HAIRLINE_DIVIDER))
            .show(ctx, |_| {});
    }

    fn render_peer_pill(
        &mut self,
        ui: &mut Ui,
        snap: &UiSnapshot,
        connected: bool,
        drawer_t: f32,
    ) {
        let (dot_col, breathing, label) = if connected {
            let ip = snap.connected_peer_ip.as_deref().unwrap_or("");
            let peer_host = snap
                .discovered_peers
                .iter()
                .find(|p| p.ip == ip)
                .map(|p| sanitize_preview(&p.hostname, 11));

            let name_part = peer_host.unwrap_or_else(|| ip.to_owned());
            if let Some(rtt) = snap.rtt_ms {
                let col = if rtt <= 30 {
                    palette::ACCENT_EMERALD
                } else {
                    palette::ACCENT_AMBER
                };
                (col, true, format!("{name_part} · {rtt}ms"))
            } else if snap.peer_online {
                (palette::ACCENT_EMERALD, true, format!("{name_part} · 在线"))
            } else {
                (palette::ACCENT_AMBER, false, format!("{name_part} · 等待"))
            }
        } else if !snap.discovered_peers.is_empty() {
            (
                palette::ACCENT_BLUE,
                true,
                format!("发现 {} 台设备", snap.discovered_peers.len()),
            )
        } else {
            (palette::TEXT_MUTED, false, "未连接 · 选择设备".to_owned())
        };

        let id = Id::new("peer_status_pill");
        let resp = egui::Frame::new()
            .fill(if self.peer_drawer_open {
                palette::BG_CONTROL
            } else {
                palette::BG_ELEVATED
            })
            .stroke(Stroke::new(
                1.0_f32,
                if self.peer_drawer_open {
                    palette::HAIRLINE_STRONG
                } else {
                    palette::HAIRLINE
                },
            ))
            .corner_radius(CornerRadius::same(16))
            .inner_margin(Margin::symmetric(10, 5))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    breathing_dot(ui, dot_col, breathing);
                    ui.label(
                        RichText::new(truncate_chars(&label, 20))
                            .size(12.0)
                            .color(palette::TEXT_PRIMARY),
                    );
                    draw_chevron(ui, drawer_t, palette::TEXT_MUTED);
                });
            })
            .response;

        let click = ui.interact(resp.rect, id, Sense::click());
        if click.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        if click
            .on_hover_text("点击展开 / 收起对端连接与局域网发现")
            .clicked()
        {
            self.peer_drawer_open = !self.peer_drawer_open;
        }
    }

    fn render_peer_drawer_contents(&mut self, ui: &mut Ui, snap: &UiSnapshot, connected: bool) {
        ui.add_space(10.0);

        // Row 1: Manual IP input + Connect/Disconnect + live telemetry
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            ui.label(
                RichText::new("对端 IP")
                    .size(12.0)
                    .color(palette::TEXT_SECONDARY),
            );

            let edit = ui.add(
                TextEdit::singleline(&mut self.peer_ip_input)
                    .desired_width(148.0)
                    .font(egui::TextStyle::Monospace)
                    .hint_text("192.168.1.x"),
            );
            let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));

            let connect_clicked = ui
                .add(
                    egui::Button::new(
                        RichText::new(if connected { "切换连接" } else { "连接" })
                            .size(12.0)
                            .color(Color32::WHITE),
                    )
                    .fill(palette::ACCENT_BLUE)
                    .stroke(Stroke::NONE)
                    .corner_radius(CornerRadius::same(8)),
                )
                .clicked();

            if enter || connect_clicked {
                let target = self.peer_ip_input.trim().to_owned();
                if !target.is_empty() {
                    self.dispatch(UiAction::ConnectPeer(target));
                    self.peer_drawer_open = false;
                } else {
                    self.show_local_toast("请输入对方局域网 IP", true);
                }
            }

            if connected {
                if ui
                    .add(
                        egui::Button::new(
                            RichText::new("断开")
                                .size(12.0)
                                .color(palette::ACCENT_CORAL),
                        )
                        .fill(palette::ACCENT_CORAL_SOFT)
                        .stroke(Stroke::new(1.0_f32, palette::ACCENT_CORAL_BORDER))
                        .corner_radius(CornerRadius::same(8)),
                    )
                    .clicked()
                {
                    self.dispatch(UiAction::DisconnectPeer);
                }
            }

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if connected || snap.tx_kbps > 0.5 || snap.rx_kbps > 0.5 {
                    let loss = if snap.packet_loss_pct >= 0.2 {
                        format!("  ·  丢包 {:.1}%", snap.packet_loss_pct)
                    } else {
                        String::new()
                    };
                    ui.label(
                        RichText::new(format!(
                            "▲ {}   ▼ {}{}",
                            format_kbps(snap.tx_kbps),
                            format_kbps(snap.rx_kbps),
                            loss
                        ))
                        .monospace()
                        .size(11.5)
                        .color(palette::TEXT_SECONDARY),
                    );
                }
            });
        });

        ui.add_space(9.0);

        // Row 2: Auto-discovered LAN peers
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 7.0;
            ui.label(
                RichText::new("局域网设备")
                    .size(11.5)
                    .color(palette::TEXT_MUTED),
            );
            if snap.discovered_peers.is_empty() {
                ui.label(
                    RichText::new("自动发现中 (UDP 45800) · 在另一台电脑打开 LanBridge 即可一键连接")
                        .size(11.5)
                        .color(palette::TEXT_MUTED),
                );
            } else {
                ScrollArea::horizontal()
                    .id_salt("drawer_peers_scroll")
                    .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            for peer in &snap.discovered_peers {
                                let is_cur =
                                    snap.connected_peer_ip.as_deref() == Some(peer.ip.as_str());
                                let label = format!(
                                    "{} · {}",
                                    sanitize_preview(&peer.hostname, 14),
                                    peer.ip
                                );
                                let (fg, bg, border) = if is_cur {
                                    (
                                        palette::ACCENT_EMERALD,
                                        palette::ACCENT_EMERALD_SOFT,
                                        palette::ACCENT_EMERALD_BORDER,
                                    )
                                } else {
                                    (
                                        palette::TEXT_PRIMARY,
                                        palette::BG_CONTROL,
                                        palette::HAIRLINE,
                                    )
                                };
                                if ui
                                    .add(
                                        egui::Button::new(RichText::new(label).size(11.5).color(fg))
                                            .fill(bg)
                                            .stroke(Stroke::new(1.0_f32, border))
                                            .corner_radius(CornerRadius::same(12)),
                                    )
                                    .clicked()
                                {
                                    self.peer_ip_input = peer.ip.clone();
                                    self.dispatch(UiAction::ConnectPeer(peer.ip.clone()));
                                    self.peer_drawer_open = false;
                                }
                            }
                        });
                    });
            }
        });
    }

    // -----------------------------------------------------------------------
    // Tab 1: 音频 (Ultra-Clean Minimalist 2-Section Studio Mixer)
    // -----------------------------------------------------------------------

    fn render_tab_audio(&mut self, ui: &mut Ui, snap: &UiSnapshot) {
        // Use explicit zero implicit row spacing so every vertical rhythm is exact and scrollbar-free.
        ui.spacing_mut().item_spacing.y = 0.0;

        // Section 1: 系统声音
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("系统声音")
                    .size(12.0)
                    .color(palette::TEXT_SECONDARY),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if snap.echo_excluded {
                    ui.label(
                        RichText::new("进程防回声已启用")
                            .size(11.0)
                            .color(palette::TEXT_MUTED),
                    );
                } else {
                    ui.label(
                        RichText::new("兼容回环模式 (建议佩戴耳机)")
                            .size(11.0)
                            .color(palette::ACCENT_AMBER),
                    );
                }
            });
        });
        ui.add_space(7.0);

        surface_card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 0.0;

            // Row 1: 发送本机声音
            self.render_audio_row(
                ui,
                AudioRowSpec {
                    kind: ChannelKind::SendSys,
                    id_key: "send_sys",
                    title: "发送本机声音",
                    badge: if snap.echo_excluded {
                        Some(("防回声", palette::ACCENT_EMERALD))
                    } else {
                        Some(("兼容回环", palette::ACCENT_AMBER))
                    },
                    caption: non_healthy_only(&snap.send_sys.status_text),
                    caption_is_warn: true,
                    mute_tooltip: "软件静音：暂停发送本机系统音；关闭右侧开关可彻底停止系统音回环",
                    accent: palette::ACCENT_BLUE,
                    icon: AudioRowIcon::Speaker,
                },
                &snap.send_sys,
                self.vu_send_sys,
            );

            hairline_divider(ui, 16.0);

            // Row 2: 收听对方声音
            let recv_sys_dev = find_device_short_name(
                &snap.render_devices,
                &snap.recv_sys.selected_device_id,
                "默认播放设备",
            );
            let recv_sys_err = non_healthy_only(&snap.recv_sys.status_text);
            self.render_audio_row(
                ui,
                AudioRowSpec {
                    kind: ChannelKind::RecvSys,
                    id_key: "recv_sys",
                    title: "收听对方声音",
                    badge: None,
                    caption: recv_sys_err.clone().or(Some(recv_sys_dev)),
                    caption_is_warn: recv_sys_err.is_some(),
                    mute_tooltip: "软件静音：暂时静音对方系统音播放；关闭右侧开关可彻底释放播放通道",
                    accent: palette::ACCENT_BLUE,
                    icon: AudioRowIcon::Headphones,
                },
                &snap.recv_sys,
                self.vu_recv_sys,
            );
        });

        ui.add_space(16.0);

        // Section 2: 一麦双用 · 麦克风
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("一麦双用 · 麦克风")
                    .size(12.0)
                    .color(palette::TEXT_SECONDARY),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.label(
                    RichText::new("共享采集 · 本机应用与对端同时可用")
                        .size(11.0)
                        .color(palette::TEXT_MUTED),
                );
            });
        });
        ui.add_space(7.0);

        surface_card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 0.0;

            // Row 3: 我的麦 → 对方
            let mic_err = non_healthy_only(&snap.send_mic.status_text);
            let mic_caption = mic_err
                .clone()
                .unwrap_or_else(|| "共享采集 · 本机同时可用".to_owned());
            self.render_audio_row(
                ui,
                AudioRowSpec {
                    kind: ChannelKind::SendMic,
                    id_key: "send_mic",
                    title: "我的麦 → 对方",
                    badge: None,
                    caption: Some(mic_caption),
                    caption_is_warn: mic_err.is_some(),
                    mute_tooltip: "软件静音：仅静音发送内容，麦克风设备保持就绪（系统麦克风指示灯仍亮）；关闭右侧开关可彻底关闭并释放 Windows 麦克风硬件",
                    accent: palette::ACCENT_BLUE,
                    icon: AudioRowIcon::Mic,
                },
                &snap.send_mic,
                self.vu_send_mic,
            );

            hairline_divider(ui, 16.0);

            // Row 4: 对方麦 → 本机麦
            let recv_mic_err = non_healthy_only(&snap.recv_mic.status_text);
            let (recv_mic_badge, recv_mic_caption) = if let Some(err) = recv_mic_err.clone() {
                (None, Some(err))
            } else if snap.recv_mic_routed_to_virtual_cable {
                let name = snap
                    .recv_mic_device_name
                    .as_deref()
                    .map(|n| truncate_chars(n, 24))
                    .unwrap_or_else(|| "VB-Cable 虚拟麦".to_owned());
                (Some(("虚拟麦", palette::ACCENT_EMERALD)), Some(name))
            } else if snap.recv_mic_needs_virtual_cable {
                (Some(("待装驱动", palette::ACCENT_AMBER)), Some("已保护外放不误播".to_owned()))
            } else if snap.recv_mic_monitor_speaker {
                (Some(("扬声器试听", palette::ACCENT_AMBER)), snap.recv_mic_device_name.as_deref().map(|n| truncate_chars(n, 24)))
            } else {
                (None, snap.recv_mic_device_name.as_deref().map(|n| truncate_chars(n, 24)))
            };

            self.render_audio_row(
                ui,
                AudioRowSpec {
                    kind: ChannelKind::RecvMic,
                    id_key: "recv_mic",
                    title: "对方麦 → 本机麦",
                    badge: recv_mic_badge,
                    caption: recv_mic_caption,
                    caption_is_warn: recv_mic_err.is_some(),
                    mute_tooltip: "软件静音：暂时静音对方麦克风输出；关闭右侧开关可彻底释放输出通道",
                    accent: if snap.recv_mic_routed_to_virtual_cable {
                        palette::ACCENT_EMERALD
                    } else {
                        palette::ACCENT_BLUE
                    },
                    icon: AudioRowIcon::VirtualMic,
                },
                &snap.recv_mic,
                self.vu_recv_mic,
            );

            hairline_divider(ui, 0.0);

            // Clean Compact Inline Virtual-Mic Status Strip
            self.render_virtual_mic_strip(ui, snap);
        });
    }

    fn render_audio_row(
        &mut self,
        ui: &mut Ui,
        spec: AudioRowSpec<'_>,
        ch: &UiChannelState,
        vu: LiquidVuState,
    ) {
        egui::Frame::new()
            .fill(Color32::TRANSPARENT)
            .inner_margin(Margin::symmetric(16, 11))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = 0.0;

                let mut vol = ch.volume;
                let mut muted = ch.muted;
                let mut enabled = ch.enabled;

                // Top line: Icon + Title + optional quiet badge/caption | Right: % readout + Mute + Spring Toggle
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;

                    let icon_col = if enabled && !muted {
                        spec.accent
                    } else {
                        palette::TEXT_MUTED
                    };
                    match spec.icon {
                        AudioRowIcon::Speaker => draw_speaker_icon(ui, icon_col, 16.0),
                        AudioRowIcon::Headphones => draw_headphones_icon(ui, icon_col, 16.0),
                        AudioRowIcon::Mic => draw_mic_icon(ui, icon_col, 16.0),
                        AudioRowIcon::VirtualMic => draw_virtual_mic_icon(ui, icon_col, 16.0),
                    }

                    ui.label(
                        RichText::new(spec.title)
                            .strong()
                            .size(13.5)
                            .color(if enabled {
                                palette::TEXT_PRIMARY
                            } else {
                                palette::TEXT_SECONDARY
                            }),
                    );

                    if let Some((badge_text, badge_col)) = spec.badge {
                        egui::Frame::new()
                            .fill(Color32::from_rgba_unmultiplied(
                                badge_col.r(),
                                badge_col.g(),
                                badge_col.b(),
                                24,
                            ))
                            .corner_radius(CornerRadius::same(8))
                            .inner_margin(Margin::symmetric(6, 1))
                            .show(ui, |ui| {
                                ui.label(RichText::new(badge_text).size(10.5).color(badge_col));
                            });
                    }

                    if let Some(ref cap) = spec.caption {
                        ui.label(
                            RichText::new(truncate_chars(cap, 26))
                                .size(11.0)
                                .color(if spec.caption_is_warn {
                                    palette::ACCENT_AMBER
                                } else {
                                    palette::TEXT_MUTED
                                }),
                        )
                        .on_hover_text(cap);
                    }

                    // Right controls: Toggle <- Mute <- Percentage readout (RTL)
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;

                        let toggle_resp = spring_toggle(
                            ui,
                            &mut self.anim,
                            Id::new(spec.id_key).with("toggle"),
                            &mut enabled,
                            spec.accent,
                            false,
                        );
                        if toggle_resp.changed() {
                            self.dispatch(UiAction::SetChannelEnabled(spec.kind, enabled));
                        }

                        if mute_icon_button(
                            ui,
                            &mut self.anim,
                            Id::new(spec.id_key).with("mute"),
                            &mut muted,
                            spec.mute_tooltip,
                        ) {
                            self.dispatch(UiAction::SetChannelMuted(spec.kind, muted));
                        }

                        let pct = (vol * 100.0).round() as i32;
                        let pct_col = if muted {
                            palette::ACCENT_CORAL
                        } else if !enabled {
                            palette::TEXT_MUTED
                        } else if pct > 130 {
                            palette::ACCENT_AMBER
                        } else {
                            palette::TEXT_SECONDARY
                        };
                        let pct_resp = ui
                            .add(
                                egui::Label::new(
                                    RichText::new(format!("{pct:>3}%"))
                                        .monospace()
                                        .size(11.5)
                                        .color(pct_col),
                                )
                                .sense(Sense::click()),
                            )
                            .on_hover_text("双击平滑复位 100%");
                        if pct_resp.double_clicked() {
                            vol = 1.0;
                            self.dispatch(UiAction::SetChannelVolume(spec.kind, 1.0));
                        }
                    });
                });

                ui.add_space(5.0);

                // Bottom line: Sleek minimalist 0–200% slider + ultra-thin liquid VU bar below it
                let indent = 24.0;
                ui.horizontal(|ui| {
                    ui.add_space(indent);
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 3.0;
                        let slider_w = ui.available_width();
                        let s_resp = minimal_slider(
                            ui,
                            &mut self.anim,
                            Id::new(spec.id_key).with("slider"),
                            slider_w,
                            &mut vol,
                            0.0..=2.0,
                            Some(1.0),
                            spec.accent,
                            enabled && !muted,
                        );
                        if s_resp.changed() {
                            self.dispatch(UiAction::SetChannelVolume(spec.kind, vol));
                        }
                        s_resp.on_hover_text("拖动调节音量 (0% - 200%)，双击平滑复位 100%");

                        liquid_vu_bar(ui, &vu, enabled, muted, spec.accent);
                    });
                });
            });
    }

    fn render_virtual_mic_strip(&mut self, ui: &mut Ui, snap: &UiSnapshot) {
        egui::Frame::new()
            .fill(palette::BG_SUBTLE_BAR)
            .corner_radius(CornerRadius {
                nw: 0,
                ne: 0,
                sw: 14,
                se: 14,
            })
            .inner_margin(Margin::symmetric(16, 9))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());

                if snap.recv_mic_routed_to_virtual_cable {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 7.0;
                        breathing_dot(ui, palette::ACCENT_EMERALD, snap.recv_mic.enabled);
                        ui.label(
                            RichText::new("虚拟麦就绪 · 在微信 / QQ / 游戏选 CABLE Output")
                                .size(11.5)
                                .color(palette::TEXT_SECONDARY),
                        );

                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if subtle_pill_button(ui, "录音设置", false)
                                .on_hover_text("打开 Windows 声音 → 录制设备设置")
                                .clicked()
                            {
                                self.dispatch(UiAction::OpenSoundRecordingSettings);
                            }
                        });
                    });
                } else {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        breathing_dot(ui, palette::ACCENT_AMBER, false);
                        ui.label(
                            RichText::new("需 VB-Cable 驱动才能作为本机麦克风")
                                .size(11.5)
                                .color(palette::TEXT_SECONDARY),
                        );

                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;

                            let mut monitor = snap.recv_mic_monitor_speaker;
                            let mon_resp = spring_toggle(
                                ui,
                                &mut self.anim,
                                Id::new("monitor_speaker_toggle"),
                                &mut monitor,
                                palette::ACCENT_BLUE,
                                true,
                            )
                            .on_hover_text(
                                "无虚拟声卡时临时用本机扬声器试听对方麦克风（日常一麦双用建议关闭）",
                            );
                            if mon_resp.changed() {
                                self.dispatch(UiAction::SetRecvMicMonitorSpeaker(monitor));
                            }
                            ui.label(
                                RichText::new("扬声器试听")
                                    .size(11.0)
                                    .color(palette::TEXT_MUTED),
                            );

                            if subtle_pill_button(ui, "刷新", false)
                                .on_hover_text("安装 VB-Cable 后点此刷新虚拟设备")
                                .clicked()
                            {
                                self.dispatch(UiAction::RefreshDevices);
                                self.show_local_toast("已刷新音频设备", false);
                            }

                            if subtle_pill_button(ui, "录音设置", false)
                                .on_hover_text("打开 Windows 声音 → 录制设备设置")
                                .clicked()
                            {
                                self.dispatch(UiAction::OpenSoundRecordingSettings);
                            }

                            if subtle_pill_button(ui, "下载驱动", true)
                                .on_hover_text("打开 VB-Audio Virtual Cable 官网下载免费驱动")
                                .clicked()
                            {
                                self.dispatch(UiAction::OpenVbCableDownloadUrl);
                            }
                        });
                    });
                }
            });
    }

    // -----------------------------------------------------------------------
    // Tab 2: 传文件 (Airy Dropzone, Transfer Queue & Quick Clips)
    // -----------------------------------------------------------------------

    fn render_tab_files(&mut self, ui: &mut Ui, snap: &UiSnapshot) {
        // 1. Airy Rounded Dropzone
        let drop_w = ui.available_width();
        let drop_h = 74.0;
        let (drop_rect, drop_resp) = ui.allocate_exact_size(vec2(drop_w, drop_h), Sense::click());
        let drop_hov = self.anim.smooth(
            Id::new("dropzone_hov"),
            if drop_resp.hovered() { 1.0 } else { 0.0 },
            16.0,
        );
        if drop_resp.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        if drop_resp.clicked() {
            self.dispatch(UiAction::PickAndSendFiles);
        }

        let fill = widgets::lerp_color(palette::BG_ELEVATED, palette::BG_CONTROL, drop_hov * 0.7);
        let stroke = widgets::lerp_color(palette::HAIRLINE_STRONG, palette::ACCENT_BLUE_BORDER, drop_hov);
        ui.painter().rect(
            drop_rect,
            CornerRadius::same(14),
            fill,
            Stroke::new(1.0_f32, stroke),
            StrokeKind::Inside,
        );

        let mut drop_ui = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(drop_rect.shrink2(vec2(18.0, 10.0)))
                .layout(Layout::left_to_right(Align::Center)),
        );
        drop_ui.spacing_mut().item_spacing.x = 12.0;
        draw_drop_icon(
            &mut drop_ui,
            widgets::lerp_color(palette::TEXT_SECONDARY, palette::ACCENT_BLUE, drop_hov),
            26.0,
        );
        drop_ui.vertical(|ui| {
            ui.label(
                RichText::new("拖拽文件或整个文件夹到窗口任意处发送")
                    .strong()
                    .size(13.0)
                    .color(palette::TEXT_PRIMARY),
            );
            ui.label(
                RichText::new("局域网 TCP 直传不限速 · 支持多文件与嵌套目录（点击此处也可选择）")
                    .size(11.0)
                    .color(palette::TEXT_MUTED),
            );
        });

        ui.add_space(10.0);

        // 2. Clean Action Pill Bar + Auto-Accept toggle
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;

            if action_pill_button(ui, "选文件", false).clicked() {
                self.dispatch(UiAction::PickAndSendFiles);
            }
            if action_pill_button(ui, "选文件夹", false).clicked() {
                self.dispatch(UiAction::PickAndSendFolder);
            }
            if action_pill_button(ui, "发剪贴板", true)
                .on_hover_text("将本机剪贴板文字一键发送给对方")
                .clicked()
            {
                self.dispatch(UiAction::SendClipboardText);
            }

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 7.0;
                let mut auto_acc = snap.auto_accept_files;
                if spring_toggle(
                    ui,
                    &mut self.anim,
                    Id::new("auto_accept_files_toggle"),
                    &mut auto_acc,
                    palette::ACCENT_EMERALD,
                    true,
                )
                .changed()
                {
                    self.dispatch(UiAction::SetAutoAcceptFiles(auto_acc));
                }
                ui.label(
                    RichText::new("自动接收")
                        .size(11.5)
                        .color(palette::TEXT_SECONDARY),
                );
            });
        });

        ui.add_space(12.0);

        // 3. Transfer Queue Card (middle flexible height)
        let clips_h = 128.0;
        let queue_h = (ui.available_height() - clips_h - 12.0).max(120.0);

        surface_card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.set_min_height(queue_h);
            ui.set_max_height(queue_h);

            if snap.transfers.is_empty() {
                ui.centered_and_justified(|ui| {
                    ui.label(
                        RichText::new("暂无传输记录")
                            .size(12.0)
                            .color(palette::TEXT_MUTED),
                    );
                });
            } else {
                ScrollArea::vertical()
                    .id_salt("files_queue_scroll")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        for (idx, tr) in snap.transfers.iter().enumerate() {
                            if idx > 0 {
                                hairline_divider(ui, 14.0);
                            }
                            self.render_transfer_row(ui, tr);
                        }
                    });
            }
        });

        ui.add_space(12.0);

        // 4. Compact Bottom Quick Text / Clips Card
        surface_card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.set_min_height(clips_h);
            ui.set_max_height(clips_h);

            egui::Frame::new()
                .inner_margin(Margin::symmetric(14, 10))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());

                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        let input_w = (ui.available_width() - 62.0).max(120.0);
                        let edit = ui.add(
                            TextEdit::singleline(&mut self.custom_text_input)
                                .desired_width(input_w)
                                .hint_text("输入文字或链接，回车发送到对方..."),
                        );
                        let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                        let send_clicked = ui
                            .add_sized(
                                vec2(54.0, 26.0),
                                egui::Button::new(
                                    RichText::new("发送").size(12.0).color(Color32::WHITE),
                                )
                                .fill(palette::ACCENT_BLUE)
                                .stroke(Stroke::NONE)
                                .corner_radius(CornerRadius::same(7)),
                            )
                            .clicked();

                        if enter || send_clicked {
                            let msg = self.custom_text_input.trim().to_owned();
                            if !msg.is_empty() {
                                self.dispatch(UiAction::SendCustomText(msg));
                                self.custom_text_input.clear();
                            }
                        }
                    });

                    ui.add_space(8.0);

                    if snap.clips.is_empty() {
                        ui.label(
                            RichText::new("快捷文本与剪贴板记录将显示在此，点击即可一键复制")
                                .size(11.5)
                                .color(palette::TEXT_MUTED),
                        );
                    } else {
                        ScrollArea::vertical()
                            .id_salt("clips_scroll")
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                ui.spacing_mut().item_spacing.y = 5.0;
                                for clip in &snap.clips {
                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing.x = 6.0;
                                        let arrow_col = if clip.is_outgoing {
                                            palette::ACCENT_BLUE
                                        } else {
                                            palette::ACCENT_EMERALD
                                        };
                                        ui.label(
                                            RichText::new(if clip.is_outgoing { "▲" } else { "▼" })
                                                .size(10.0)
                                                .color(arrow_col),
                                        );
                                        let sender_meta = if clip.peer_ip.is_empty() {
                                            format!(
                                                "{} {}",
                                                sanitize_preview(&clip.from_host, 10),
                                                clip.time_str
                                            )
                                        } else {
                                            format!(
                                                "{} ({}) {}",
                                                sanitize_preview(&clip.from_host, 10),
                                                clip.peer_ip,
                                                clip.time_str
                                            )
                                        };
                                        ui.label(
                                            RichText::new(sender_meta)
                                                .monospace()
                                                .size(10.5)
                                                .color(palette::TEXT_MUTED),
                                        );
                                        let preview = sanitize_preview(&clip.text, 34);
                                        let hover_txt = sanitize_preview(&clip.text, 256);
                                        ui.label(
                                            RichText::new(preview)
                                                .size(12.0)
                                                .color(palette::TEXT_PRIMARY),
                                        )
                                        .on_hover_text(hover_txt);

                                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                            if subtle_pill_button(ui, "复制", false).clicked() {
                                                self.dispatch(UiAction::CopyText(
                                                    clip.text.clone(),
                                                ));
                                                self.show_local_toast("已复制到剪贴板", false);
                                            }
                                        });
                                    });
                                }
                            });
                    }
                });
        });
    }

    fn render_transfer_row(&mut self, ui: &mut Ui, tr: &UiTransfer) {
        let dir_col = if tr.is_outgoing {
            palette::ACCENT_BLUE
        } else {
            palette::ACCENT_EMERALD
        };

        egui::Frame::new()
            .inner_margin(Margin::symmetric(14, 10))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());

                // Top line: arrow + title + count + source IP (if incoming) | Right: status
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    ui.label(
                        RichText::new(if tr.is_outgoing { "▲" } else { "▼" })
                            .size(10.5)
                            .color(dir_col),
                    );
                    let safe_title = sanitize_preview(&tr.title, 28);
                    let safe_full = sanitize_preview(&tr.title, 128);
                    ui.label(
                        RichText::new(safe_title)
                            .strong()
                            .size(12.5)
                            .color(palette::TEXT_PRIMARY),
                    )
                    .on_hover_text(if tr.peer_ip.is_empty() {
                        safe_full
                    } else if tr.is_outgoing {
                        format!("{safe_full}\n发往 IP: {}", tr.peer_ip)
                    } else {
                        format!("{safe_full}\n来源 IP: {}", tr.peer_ip)
                    });

                    if tr.file_count > 1 {
                        ui.label(
                            RichText::new(format!("{} 项", tr.file_count))
                                .size(11.0)
                                .color(palette::TEXT_MUTED),
                        );
                    }

                    if !tr.is_outgoing && !tr.peer_ip.is_empty() {
                        let ip_col = if matches!(tr.status, UiTransferStatus::PendingApproval) {
                            palette::ACCENT_AMBER
                        } else {
                            palette::TEXT_MUTED
                        };
                        ui.label(
                            RichText::new(format!("来自 {}", tr.peer_ip))
                                .monospace()
                                .size(10.5)
                                .color(ip_col),
                        );
                    }

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let (st_text, st_col) = match &tr.status {
                            UiTransferStatus::PendingApproval => {
                                if tr.is_outgoing {
                                    ("等待对方确认", palette::ACCENT_AMBER)
                                } else {
                                    ("待确认", palette::ACCENT_AMBER)
                                }
                            }
                            UiTransferStatus::Transferring => ("传输中", palette::ACCENT_BLUE),
                            UiTransferStatus::Completed => ("✓ 已完成", palette::ACCENT_EMERALD),
                            UiTransferStatus::Rejected => ("已拒绝", palette::TEXT_MUTED),
                            UiTransferStatus::Cancelled => ("已取消", palette::TEXT_MUTED),
                            UiTransferStatus::Failed(_) => ("× 失败", palette::ACCENT_CORAL),
                        };
                        ui.label(RichText::new(st_text).size(11.0).color(st_col));
                    });
                });

                // Thin animated progress bar
                let frac = if tr.total_bytes == 0 {
                    if matches!(tr.status, UiTransferStatus::Completed) {
                        1.0
                    } else {
                        0.0
                    }
                } else {
                    (tr.transferred_bytes as f64 / tr.total_bytes as f64) as f32
                };
                let bar_col = match tr.status {
                    UiTransferStatus::Completed => palette::ACCENT_EMERALD,
                    UiTransferStatus::Failed(_) => palette::ACCENT_CORAL,
                    UiTransferStatus::PendingApproval => palette::ACCENT_AMBER,
                    _ => dir_col,
                };
                ui.add_space(5.0);
                smooth_progress_bar(
                    ui,
                    &mut self.anim,
                    Id::new("tr_prog").with(&tr.id),
                    frac,
                    bar_col,
                );
                ui.add_space(5.0);

                // Bottom line: Bytes & speed | Right: contextual action pills
                ui.horizontal(|ui| {
                    let speed = if matches!(tr.status, UiTransferStatus::Transferring)
                        && tr.speed_bps > 1.0
                    {
                        format!(" · {}", format_speed(tr.speed_bps))
                    } else {
                        String::new()
                    };
                    ui.label(
                        RichText::new(format!(
                            "{} / {}{}",
                            format_bytes(tr.transferred_bytes),
                            format_bytes(tr.total_bytes),
                            speed
                        ))
                        .monospace()
                        .size(10.5)
                        .color(palette::TEXT_SECONDARY),
                    );

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        match &tr.status {
                            UiTransferStatus::PendingApproval if !tr.is_outgoing => {
                                if ui
                                    .add(
                                        egui::Button::new(
                                            RichText::new("拒绝")
                                                .size(11.0)
                                                .color(palette::ACCENT_CORAL),
                                        )
                                        .fill(palette::ACCENT_CORAL_SOFT)
                                        .stroke(Stroke::new(1.0_f32, palette::ACCENT_CORAL_BORDER))
                                        .corner_radius(CornerRadius::same(6)),
                                    )
                                    .clicked()
                                {
                                    self.dispatch(UiAction::RejectTransfer(tr.id.clone()));
                                }
                                if ui
                                    .add(
                                        egui::Button::new(
                                            RichText::new("接收")
                                                .size(11.0)
                                                .strong()
                                                .color(Color32::from_rgb(10, 22, 18)),
                                        )
                                        .fill(palette::ACCENT_EMERALD)
                                        .stroke(Stroke::NONE)
                                        .corner_radius(CornerRadius::same(6)),
                                    )
                                    .clicked()
                                {
                                    self.dispatch(UiAction::AcceptTransfer(tr.id.clone()));
                                }
                            }
                            UiTransferStatus::PendingApproval | UiTransferStatus::Transferring => {
                                if subtle_pill_button(ui, "取消", false).clicked() {
                                    self.dispatch(UiAction::CancelTransfer(tr.id.clone()));
                                }
                            }
                            UiTransferStatus::Completed => {
                                if let Some(ref path) = tr.save_path {
                                    if subtle_pill_button(ui, "打开位置", true).clicked() {
                                        self.dispatch(UiAction::OpenPath(path.clone()));
                                    }
                                }
                            }
                            UiTransferStatus::Failed(err) => {
                                ui.label(
                                    RichText::new(sanitize_preview(err, 32))
                                        .size(10.5)
                                        .color(palette::ACCENT_CORAL),
                                )
                                .on_hover_text(err);
                            }
                            _ => {}
                        }
                    });
                });
            });
    }

    // -----------------------------------------------------------------------
    // Tab 3: 设置 (Clean Grouped Preferences)
    // -----------------------------------------------------------------------

    fn render_tab_settings(&mut self, ui: &mut Ui, snap: &UiSnapshot) {
        ScrollArea::vertical()
            .id_salt("settings_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                // Group 1: 音频设备与缓冲
                ui.label(
                    RichText::new("音频设备与低延迟")
                        .size(12.0)
                        .color(palette::TEXT_SECONDARY),
                );
                ui.add_space(6.0);

                surface_card().show(ui, |ui| {
                    ui.set_width(ui.available_width());

                    // Row: 对方系统音输出
                    settings_row(ui, "对方系统音输出", "播放对方电脑声音的扬声器或耳机", |ui| {
                        if let Some(id) = render_device_combo(
                            ui,
                            "set_recv_sys_dev",
                            &snap.recv_sys.selected_device_id,
                            &snap.render_devices,
                            "系统默认播放设备",
                            false,
                            235.0,
                        ) {
                            self.dispatch(UiAction::SetChannelDevice(ChannelKind::RecvSys, id));
                        }
                    });

                    hairline_divider(ui, 16.0);

                    // Row: 本机麦克风输入
                    settings_row(ui, "本机麦克风输入", "WASAPI 共享采集，不影响本机其他软件", |ui| {
                        if let Some(id) = render_device_combo(
                            ui,
                            "set_send_mic_dev",
                            &snap.send_mic.selected_device_id,
                            &snap.capture_devices,
                            "系统默认麦克风",
                            false,
                            235.0,
                        ) {
                            self.dispatch(UiAction::SetChannelDevice(ChannelKind::SendMic, id));
                        }
                    });

                    hairline_divider(ui, 16.0);

                    // Row: 对方麦克风目标设备
                    settings_row(ui, "对方麦克风目标", "自动优先路由到 VB-Cable 虚拟声卡", |ui| {
                        if let Some(id) = render_device_combo(
                            ui,
                            "set_recv_mic_dev",
                            &snap.recv_mic.selected_device_id,
                            &snap.render_devices,
                            "自动优先 VB-Cable 虚拟麦",
                            true,
                            235.0,
                        ) {
                            self.dispatch(UiAction::SetChannelDevice(ChannelKind::RecvMic, id));
                        }
                    });

                    hairline_divider(ui, 16.0);

                    // Row: 无虚拟声卡时扬声器试听
                    let mut monitor = snap.recv_mic_monitor_speaker;
                    let mut monitor_changed = false;
                    settings_row(
                        ui,
                        "无虚拟声卡时扬声器试听",
                        "默认关闭，避免在未装 VB-Cable 时把对方人声播到外放",
                        |ui| {
                            if spring_toggle(
                                ui,
                                &mut self.anim,
                                Id::new("settings_monitor_toggle"),
                                &mut monitor,
                                palette::ACCENT_BLUE,
                                false,
                            )
                            .changed()
                            {
                                monitor_changed = true;
                            }
                        },
                    );
                    if monitor_changed {
                        self.dispatch(UiAction::SetRecvMicMonitorSpeaker(monitor));
                    }

                    hairline_divider(ui, 16.0);

                    // Row: 麦克风降噪门限
                    let mut gate_db = snap.mic_noise_gate_db.clamp(-60.0, -10.0);
                    let mut gate_changed = false;
                    settings_row(
                        ui,
                        "麦克风降噪门限",
                        "低于该音量的环境底噪将被平滑静音（双击滑块恢复 -45 dB）",
                        |ui| {
                            ui.label(
                                RichText::new(format!("{gate_db:.0} dB"))
                                    .monospace()
                                    .size(11.5)
                                    .color(palette::TEXT_SECONDARY),
                            );
                            let resp = minimal_slider(
                                ui,
                                &mut self.anim,
                                Id::new("settings_noise_gate"),
                                170.0,
                                &mut gate_db,
                                -60.0..=-10.0,
                                Some(-45.0),
                                palette::ACCENT_BLUE,
                                true,
                            );
                            if resp.changed() {
                                gate_changed = true;
                            }
                        },
                    );
                    if gate_changed {
                        self.dispatch(UiAction::SetMicNoiseGateDb(gate_db));
                    }

                    hairline_divider(ui, 16.0);

                    // Row: 网络缓冲预设 (gliding segmented pill!)
                    let buf_idx = match snap.buffer_ms {
                        0..=22 => 0,
                        23..=45 => 1,
                        _ => 2,
                    };
                    let mut new_buf_ms = None;
                    settings_row(ui, "网络音频缓冲", "有线局域网建议极速 15ms，Wi-Fi 建议均衡 30ms", |ui| {
                        if let Some(chosen) = segmented_pill(
                            ui,
                            &mut self.anim,
                            Id::new("settings_buffer_pill"),
                            &["极速 15ms", "均衡 30ms", "稳健 60ms"],
                            buf_idx,
                            78.0,
                            28.0,
                            None,
                        ) {
                            new_buf_ms = Some(match chosen {
                                0 => 15,
                                1 => 30,
                                _ => 60,
                            });
                        }
                    });
                    if let Some(ms) = new_buf_ms {
                        self.dispatch(UiAction::SetBufferMs(ms));
                    }
                });

                ui.add_space(16.0);

                // Group 2: 文件保存目录
                ui.label(
                    RichText::new("文件保存")
                        .size(12.0)
                        .color(palette::TEXT_SECONDARY),
                );
                ui.add_space(6.0);

                surface_card().show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    let display_dir = if snap.save_dir.is_empty() {
                        "默认下载目录".to_owned()
                    } else {
                        truncate_path(&snap.save_dir, 42)
                    };
                    let mut open_clicked = false;
                    let mut pick_clicked = false;
                    settings_row(ui, "默认保存位置", &display_dir, |ui| {
                        if subtle_pill_button(ui, "更改", false).clicked() {
                            pick_clicked = true;
                        }
                        if subtle_pill_button(ui, "打开", false).clicked() {
                            open_clicked = true;
                        }
                    });
                    if open_clicked && !snap.save_dir.is_empty() {
                        self.dispatch(UiAction::OpenPath(snap.save_dir.clone()));
                    }
                    if pick_clicked {
                        self.dispatch(UiAction::PickSaveDir);
                    }
                });

                ui.add_space(16.0);

                // Group 3: 一麦双用 (VB-Cable) 简明指引
                ui.label(
                    RichText::new("一麦双用 · VB-Cable 虚拟麦克风指引")
                        .size(12.0)
                        .color(palette::TEXT_SECONDARY),
                );
                ui.add_space(6.0);

                surface_card().show(ui, |ui| {
                    egui::Frame::new()
                        .inner_margin(Margin::symmetric(16, 12))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.spacing_mut().item_spacing.y = 5.0;
                            ui.label(
                                RichText::new("1. 在接收端安装免费虚拟声卡 VB-Audio Virtual Cable，然后点右上角刷新。")
                                    .size(12.0)
                                    .color(palette::TEXT_PRIMARY),
                            );
                            ui.label(
                                RichText::new("2. LanBridge 会自动将「对方麦 → 本机麦」路由至 CABLE Input，且本机不会误放外音。")
                                    .size(12.0)
                                    .color(palette::TEXT_SECONDARY),
                            );
                            ui.label(
                                RichText::new("3. 在微信 / QQ / Discord / 游戏语音设置中，选择 CABLE Output 作为麦克风即可一麦双用。")
                                    .size(12.0)
                                    .color(palette::TEXT_SECONDARY),
                            );
                            ui.add_space(4.0);
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 8.0;
                                if subtle_pill_button(ui, "下载 VB-Cable 驱动", true).clicked() {
                                    self.dispatch(UiAction::OpenVbCableDownloadUrl);
                                }
                                if subtle_pill_button(ui, "打开 Windows 录音设置", false).clicked() {
                                    self.dispatch(UiAction::OpenSoundRecordingSettings);
                                }
                            });
                        });
                });

                ui.add_space(16.0);

                // Group 4: Windows 专用网防火墙 & 隐私
                ui.label(
                    RichText::new("Windows 专用网防火墙与隐私")
                        .size(12.0)
                        .color(palette::TEXT_SECONDARY),
                );
                ui.add_space(6.0);

                surface_card().show(ui, |ui| {
                    egui::Frame::new()
                        .inner_margin(Margin::symmetric(16, 12))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.spacing_mut().item_spacing.y = 8.0;

                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new("端口: UDP 45800 (发现) · UDP 45801 (音频) · TCP 45802 (文件)")
                                        .monospace()
                                        .size(11.0)
                                        .color(palette::TEXT_SECONDARY),
                                );
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    if subtle_pill_button(ui, "复制命令", true).clicked() {
                                        self.dispatch(UiAction::CopyText(
                                            FIREWALL_PS_CMD.to_owned(),
                                        ));
                                        self.show_local_toast("已复制防火墙放行命令", false);
                                    }
                                });
                            });

                            inset_well().show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(FIREWALL_PS_CMD)
                                            .monospace()
                                            .size(11.0)
                                            .color(palette::ACCENT_EMERALD),
                                    )
                                    .wrap(),
                                );
                            });

                            ui.label(
                                RichText::new("零外网请求 · 零遥测上报 · 仅限可信专用局域网 (Private) 明文直连使用，请勿在公共 Wi-Fi 开放端口。")
                                    .size(11.0)
                                    .color(palette::TEXT_MUTED),
                            );
                        });
                });

                ui.add_space(12.0);
            });
    }

    // -----------------------------------------------------------------------
    // Smooth Fade-In Global Drag-and-Drop Overlay & Drop Handler
    // -----------------------------------------------------------------------

    fn handle_file_drops(&mut self, ctx: &egui::Context) {
        let (hovered_count, dropped_paths) = ctx.input(|i| {
            let hovered = i.raw.hovered_files.len();
            let dropped: Vec<PathBuf> = i
                .raw
                .dropped_files
                .iter()
                .filter_map(|f| f.path.clone())
                .collect();
            (hovered, dropped)
        });

        if !dropped_paths.is_empty() {
            self.dispatch(UiAction::SendDroppedPaths(dropped_paths));
            self.switch_tab(ActiveTab::Files);
        }

        let overlay_alpha = self.anim.smooth(
            Id::new("drop_overlay_alpha"),
            if hovered_count > 0 { 1.0 } else { 0.0 },
            16.0,
        );

        if overlay_alpha > 0.01 {
            let screen = ctx.screen_rect();
            let painter = ctx.layer_painter(egui::LayerId::new(
                Order::Foreground,
                Id::new("drag_drop_overlay"),
            ));

            painter.rect_filled(
                screen,
                0,
                Color32::from_rgba_unmultiplied(8, 10, 15, (overlay_alpha * 215.0).round() as u8),
            );
            let shrink = 28.0 - overlay_alpha * 6.0;
            let box_rect = screen.shrink(shrink);
            painter.rect(
                box_rect,
                CornerRadius::same(18),
                Color32::from_rgba_unmultiplied(19, 23, 34, (overlay_alpha * 235.0).round() as u8),
                Stroke::new(
                    1.5_f32,
                    Color32::from_rgba_unmultiplied(
                        palette::ACCENT_BLUE.r(),
                        palette::ACCENT_BLUE.g(),
                        palette::ACCENT_BLUE.b(),
                        (overlay_alpha * 220.0).round() as u8,
                    ),
                ),
                StrokeKind::Inside,
            );

            let title = if hovered_count > 0 {
                format!("松开鼠标，立即发送 {hovered_count} 项至对端")
            } else {
                "松开鼠标，立即发送至对端".to_owned()
            };
            let text_a = (overlay_alpha * 255.0).round() as u8;
            painter.text(
                box_rect.center() - vec2(0.0, 10.0),
                Align2::CENTER_CENTER,
                title,
                FontId::proportional(17.5),
                Color32::from_rgba_unmultiplied(243, 244, 246, text_a),
            );
            painter.text(
                box_rect.center() + vec2(0.0, 16.0),
                Align2::CENTER_CENTER,
                "支持多文件批量直传与完整嵌套目录",
                FontId::proportional(12.5),
                Color32::from_rgba_unmultiplied(
                    palette::ACCENT_BLUE.r(),
                    palette::ACCENT_BLUE.g(),
                    palette::ACCENT_BLUE.b(),
                    text_a,
                ),
            );
        }
    }

    // -----------------------------------------------------------------------
    // Smooth Sliding Floating Toast Pill
    // -----------------------------------------------------------------------

    fn render_sliding_toast(&mut self, ctx: &egui::Context, snap: &UiSnapshot) {
        if let Some((_, _, at)) = &self.local_toast {
            if at.elapsed() > Duration::from_millis(2400) {
                self.local_toast = None;
            }
        }

        let active_notice: Option<(&str, bool)> = if let Some((ref t, err, _)) = self.local_toast {
            Some((t.as_str(), err))
        } else if let Some(ref n) = snap.notice {
            Some((n.text.as_str(), n.is_error))
        } else {
            None
        };

        let visible = if let Some((txt, err)) = active_notice {
            self.last_toast_text = txt.to_owned();
            self.last_toast_err = err;
            true
        } else {
            false
        };

        let t = self.anim.smooth(
            Id::new("toast_slide"),
            if visible { 1.0 } else { 0.0 },
            14.0,
        );

        if t > 0.01 && !self.last_toast_text.is_empty() {
            let y_offset = -14.0 + (1.0 - t) * 18.0;
            let (fg, bg, border) = if self.last_toast_err {
                (
                    palette::ACCENT_CORAL,
                    Color32::from_rgb(38, 19, 24),
                    palette::ACCENT_CORAL_BORDER,
                )
            } else {
                (
                    palette::TEXT_PRIMARY,
                    Color32::from_rgb(24, 28, 38),
                    palette::HAIRLINE_STRONG,
                )
            };

            egui::Area::new(Id::new("lanbridge_toast_pill"))
                .order(Order::Foreground)
                .anchor(Align2::CENTER_BOTTOM, vec2(0.0, y_offset))
                .show(ctx, |ui| {
                    ui.multiply_opacity(t);
                    egui::Frame::new()
                        .fill(bg)
                        .stroke(Stroke::new(1.0_f32, border))
                        .corner_radius(CornerRadius::same(16))
                        .inner_margin(Margin::symmetric(14, 7))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 7.0;
                                let dot = if self.last_toast_err {
                                    palette::ACCENT_CORAL
                                } else {
                                    palette::ACCENT_EMERALD
                                };
                                let (dot_rect, _) =
                                    ui.allocate_exact_size(vec2(6.0, 6.0), Sense::hover());
                                ui.painter().circle_filled(dot_rect.center(), 3.0, dot);
                                ui.label(
                                    RichText::new(&self.last_toast_text).size(12.0).color(fg),
                                );
                            });
                        });
                });
        }
    }
}

impl eframe::App for LanBridgeApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.anim.begin_frame(ctx);

        let snap = self.backend.snapshot();
        if !self.ip_initialized {
            if let Some(ref ip) = snap.connected_peer_ip {
                if !ip.is_empty() {
                    self.peer_ip_input = ip.clone();
                }
            } else if !snap.saved_peer_ip.is_empty() {
                self.peer_ip_input = snap.saved_peer_ip.clone();
            }
            self.ip_initialized = true;
        }

        // Keep 60fps alive during audio activity, active file transfers, or live pointer interaction.
        self.update_vu_meters(&snap);
        let has_active_transfer = snap
            .transfers
            .iter()
            .any(|t| matches!(t.status, UiTransferStatus::Transferring));
        let pointer_busy = ctx.input(|i| {
            i.pointer.any_down()
                || i.pointer.delta().length_sq() > 0.25
                || !i.raw.hovered_files.is_empty()
        });
        if has_active_transfer || pointer_busy {
            self.anim.mark_active();
        }

        self.render_top_chrome(ctx, &snap);

        // Tab entrance smooth fade + subtle 6px vertical glide
        let enter_t = self.anim.smooth(Id::new("tab_enter"), 1.0, 14.0);
        let glide_y = (1.0 - enter_t) * 6.0;

        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(palette::BG_CANVAS)
                    .inner_margin(Margin::symmetric(22, 14)),
            )
            .show(ctx, |ui| {
                ui.multiply_opacity(enter_t);
                if glide_y > 0.1 {
                    ui.add_space(glide_y);
                }

                match self.active_tab {
                    ActiveTab::Audio => {
                        ScrollArea::vertical()
                            .id_salt("audio_tab_scroll")
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                self.render_tab_audio(ui, &snap);
                            });
                    }
                    ActiveTab::Files => self.render_tab_files(ui, &snap),
                    ActiveTab::Settings => self.render_tab_settings(ui, &snap),
                }
            });

        self.handle_file_drops(ctx);
        self.render_sliding_toast(ctx, &snap);

        // Adaptive repaint: 16ms (~60fps) while anything animates/moves, 100ms when completely idle!
        self.anim.schedule_repaint(ctx);
    }
}

// ---------------------------------------------------------------------------
// Private Helpers
// ---------------------------------------------------------------------------

enum AudioRowIcon {
    Speaker,
    Headphones,
    Mic,
    VirtualMic,
}

struct AudioRowSpec<'a> {
    kind: ChannelKind,
    id_key: &'a str,
    title: &'a str,
    badge: Option<(&'a str, Color32)>,
    caption: Option<String>,
    caption_is_warn: bool,
    mute_tooltip: &'a str,
    accent: Color32,
    icon: AudioRowIcon,
}

fn non_healthy_only(status: &Option<String>) -> Option<String> {
    let s = status.as_deref()?;
    if s.starts_with("已自动防回声")
        || s.starts_with("输出中")
        || s.starts_with("采集中")
        || s.starts_with("共享采集中")
        || s.starts_with("虚拟麦已路由")
        || s.starts_with("扬声器试听中")
        || s.starts_with("需安装 VB-Cable")
    {
        None
    } else {
        Some(s.to_owned())
    }
}

fn find_device_short_name(
    devices: &[UiDeviceOption],
    selected_id: &str,
    fallback: &str,
) -> String {
    if selected_id.is_empty() {
        devices
            .iter()
            .find(|d| d.is_default)
            .map(|d| truncate_chars(&d.name, 22))
            .unwrap_or_else(|| fallback.to_owned())
    } else {
        devices
            .iter()
            .find(|d| d.id == selected_id)
            .map(|d| truncate_chars(&d.name, 22))
            .unwrap_or_else(|| fallback.to_owned())
    }
}

fn subtle_pill_button(ui: &mut Ui, label: &str, accented: bool) -> egui::Response {
    let (fg, bg, border) = if accented {
        (
            palette::ACCENT_BLUE,
            palette::ACCENT_BLUE_SOFT,
            palette::ACCENT_BLUE_BORDER,
        )
    } else {
        (
            palette::TEXT_PRIMARY,
            palette::BG_CONTROL,
            palette::HAIRLINE,
        )
    };
    ui.add(
        egui::Button::new(RichText::new(label).size(11.5).color(fg))
            .fill(bg)
            .stroke(Stroke::new(1.0_f32, border))
            .corner_radius(CornerRadius::same(7)),
    )
}

fn action_pill_button(ui: &mut Ui, label: &str, accented: bool) -> egui::Response {
    let (fg, bg, border) = if accented {
        (
            palette::ACCENT_BLUE,
            palette::ACCENT_BLUE_SOFT,
            palette::ACCENT_BLUE_BORDER,
        )
    } else {
        (
            palette::TEXT_PRIMARY,
            palette::BG_ELEVATED,
            palette::HAIRLINE_STRONG,
        )
    };
    ui.add(
        egui::Button::new(RichText::new(label).size(12.0).color(fg))
            .fill(bg)
            .stroke(Stroke::new(1.0_f32, border))
            .corner_radius(CornerRadius::same(8)),
    )
}

fn settings_row(ui: &mut Ui, title: &str, subtitle: &str, right_ui: impl FnOnce(&mut Ui)) {
    egui::Frame::new()
        .inner_margin(Margin::symmetric(16, 11))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 2.0;
                    ui.label(
                        RichText::new(title)
                            .size(13.0)
                            .color(palette::TEXT_PRIMARY),
                    );
                    ui.label(
                        RichText::new(subtitle)
                            .size(11.0)
                            .color(palette::TEXT_MUTED),
                    );
                });

                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    right_ui(ui);
                });
            });
        });
}

fn render_device_combo(
    ui: &mut Ui,
    id_salt: &str,
    selected_id: &str,
    devices: &[UiDeviceOption],
    default_label: &str,
    highlight_virtual: bool,
    width: f32,
) -> Option<String> {
    let mut changed_to: Option<String> = None;

    let selected_display = if selected_id.is_empty() {
        default_label.to_owned()
    } else if let Some(dev) = devices.iter().find(|d| d.id == selected_id) {
        format_device_name(dev, highlight_virtual)
    } else {
        default_label.to_owned()
    };

    ComboBox::from_id_salt(id_salt)
        .width(width)
        .selected_text(truncate_chars(&selected_display, 28))
        .show_ui(ui, |ui| {
            if ui
                .selectable_label(selected_id.is_empty(), default_label)
                .clicked()
                && !selected_id.is_empty()
            {
                changed_to = Some(String::new());
            }

            let mut ordered: Vec<&UiDeviceOption> = devices.iter().collect();
            if highlight_virtual {
                ordered.sort_by_key(|d| (!d.is_virtual_cable, !d.is_default));
            } else {
                ordered.sort_by_key(|d| !d.is_default);
            }

            for dev in ordered {
                let label = format_device_name(dev, highlight_virtual);
                let is_sel = dev.id == selected_id;
                let text = if highlight_virtual && dev.is_virtual_cable {
                    RichText::new(label)
                        .color(palette::ACCENT_EMERALD)
                        .strong()
                } else {
                    RichText::new(label).color(palette::TEXT_PRIMARY)
                };
                if ui.selectable_label(is_sel, text).clicked() && !is_sel {
                    changed_to = Some(dev.id.clone());
                }
            }
        });

    changed_to
}

fn format_device_name(dev: &UiDeviceOption, highlight_virtual: bool) -> String {
    if highlight_virtual && dev.is_virtual_cable {
        format!("[虚拟麦] {}", dev.name)
    } else if dev.is_default {
        format!("[默认] {}", dev.name)
    } else {
        dev.name.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_healthy_only_filters_normal_v02_statuses_and_preserves_errors() {
        for normal in [
            "已自动防回声 (进程回环)",
            "输出中: Speaker",
            "采集中: Mic",
            "共享采集中: Realtek Mic",
            "虚拟麦已路由: CABLE Input",
            "扬声器试听中: Speaker",
            "需安装 VB-Cable 驱动才能作为本机麦克风",
        ] {
            assert_eq!(non_healthy_only(&Some(normal.to_owned())), None, "{normal}");
        }
        assert_eq!(
            non_healthy_only(&Some("WASAPI 初始化失败".to_owned())).as_deref(),
            Some("WASAPI 初始化失败")
        );
    }
}
