pub mod theme;
pub mod widgets;

use std::path::PathBuf;
use std::time::{Duration, Instant};

use egui::{
    Align, Color32, ComboBox, CornerRadius, Id, Key, Layout, Margin, Order, RichText, ScrollArea,
    Sense, Stroke, StrokeKind, TextEdit, Ui, Vec2, pos2, vec2,
};

use theme::{card_frame, palette, well_frame};
use widgets::{
    VuMeterState, draw_brand_logo, draw_drop_icon, draw_headphones_icon, draw_mic_icon,
    draw_speaker_icon, draw_virtual_mic_icon, format_bytes, format_kbps, format_speed,
    progress_bar, sanitize_preview, status_badge, status_dot, studio_slider, toggle_switch,
    truncate_chars, truncate_path, volume_control, vu_meter,
};

/// Default window geometry tuned for the 2x2 audio studio mixer + file transfer split view.
#[allow(dead_code)]
pub const DEFAULT_WINDOW_SIZE: [f32; 2] = [980.0, 680.0];
#[allow(dead_code)]
pub const MIN_WINDOW_SIZE: [f32; 2] = [860.0, 600.0];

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
    /// Last configured peer IP used only to pre-fill the IP input field on first frame without auto-connecting.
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
// Native Desktop App (`eframe::App`)
// ---------------------------------------------------------------------------

pub struct LanBridgeApp {
    backend: Box<dyn UiBackend>,
    peer_ip_input: String,
    ip_initialized: bool,
    custom_text_input: String,
    clips_expanded: bool,
    show_help_modal: bool,
    vu_send_sys: VuMeterState,
    vu_recv_sys: VuMeterState,
    vu_send_mic: VuMeterState,
    vu_recv_mic: VuMeterState,
    local_toast: Option<(String, bool, Instant)>,
}

impl LanBridgeApp {
    pub fn new(cc: &eframe::CreationContext<'_>, backend: impl UiBackend) -> Self {
        theme::configure_fonts_and_theme(&cc.egui_ctx);
        Self {
            backend: Box::new(backend),
            peer_ip_input: String::new(),
            ip_initialized: false,
            custom_text_input: String::new(),
            clips_expanded: true,
            show_help_modal: false,
            vu_send_sys: VuMeterState::default(),
            vu_recv_sys: VuMeterState::default(),
            vu_send_mic: VuMeterState::default(),
            vu_recv_mic: VuMeterState::default(),
            local_toast: None,
        }
    }

    fn show_local_toast(&mut self, text: impl Into<String>, is_error: bool) {
        self.local_toast = Some((text.into(), is_error, Instant::now()));
    }

    fn dispatch(&self, action: UiAction) {
        self.backend.dispatch(action);
    }

    fn update_vu_meters(&mut self, snap: &UiSnapshot) {
        self.vu_send_sys
            .update(snap.send_sys.level, snap.send_sys.enabled && !snap.send_sys.muted);
        self.vu_recv_sys
            .update(snap.recv_sys.level, snap.recv_sys.enabled && !snap.recv_sys.muted);
        self.vu_send_mic
            .update(snap.send_mic.level, snap.send_mic.enabled && !snap.send_mic.muted);
        self.vu_recv_mic
            .update(snap.recv_mic.level, snap.recv_mic.enabled && !snap.recv_mic.muted);
    }

    // -----------------------------------------------------------------------
    // Top Connection Bar
    // -----------------------------------------------------------------------

    fn render_top_bar(&mut self, ctx: &egui::Context, snap: &UiSnapshot) {
        egui::TopBottomPanel::top("top_connection_bar")
            .frame(
                egui::Frame::new()
                    .fill(palette::BG_TOPBAR)
                    .stroke(Stroke::new(1.0_f32, palette::BORDER_SUBTLE))
                    .inner_margin(Margin::symmetric(14, 9)),
            )
            .show(ctx, |ui| {
                // Row 1: Brand, Local IP, Live Telemetry, Buffer Preset, Refresh, Firewall Help
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;

                    draw_brand_logo(ui, 24.0);

                    ui.label(
                        RichText::new("LanBridge")
                            .strong()
                            .size(15.5)
                            .color(palette::TEXT_PRIMARY),
                    );
                    ui.label(
                        RichText::new("· 双机音麦与文件桥")
                            .size(12.0)
                            .color(palette::TEXT_SECONDARY),
                    );

                    ui.add_space(4.0);

                    // Local LAN IP click-to-copy badge
                    let primary_ip = snap
                        .local_ips
                        .first()
                        .map(|s| s.as_str())
                        .unwrap_or("未检测到局域网 IP");
                    let ip_btn = ui.add(
                        egui::Button::new(
                            RichText::new(format!("本机 {primary_ip}"))
                                .monospace()
                                .size(11.5)
                                .color(palette::ACCENT_SKY),
                        )
                        .fill(palette::TINT_SKY_BG)
                        .stroke(Stroke::new(1.0_f32, palette::TINT_SKY_BORDER))
                        .corner_radius(CornerRadius::same(12)),
                    );
                    let ip_tooltip = if snap.local_ips.len() > 1 {
                        format!(
                            "主机: {}\n局域网 IP:\n{}\n点击复制主 IP",
                            snap.local_hostname,
                            snap.local_ips.join("\n")
                        )
                    } else {
                        format!("主机: {}\n点击复制本机局域网 IP", snap.local_hostname)
                    };
                    if ip_btn.on_hover_text(ip_tooltip).clicked() && !snap.local_ips.is_empty() {
                        self.dispatch(UiAction::CopyText(primary_ip.to_owned()));
                        self.show_local_toast(format!("已复制本机 IP: {primary_ip}"), false);
                    }

                    // Right-aligned utilities & telemetry
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;

                        let help_btn = ui.add(
                            egui::Button::new(
                                RichText::new("防火墙帮助")
                                    .size(11.5)
                                    .color(palette::TEXT_PRIMARY),
                            )
                            .fill(palette::BG_BUTTON)
                            .stroke(Stroke::new(1.0_f32, palette::BORDER_SUBTLE))
                            .corner_radius(CornerRadius::same(6)),
                        );
                        if help_btn.clicked() {
                            self.show_help_modal = true;
                        }

                        let refresh_btn = ui.add(
                            egui::Button::new(
                                RichText::new("刷新设备")
                                    .size(11.5)
                                    .color(palette::TEXT_PRIMARY),
                            )
                            .fill(palette::BG_BUTTON)
                            .stroke(Stroke::new(1.0_f32, palette::BORDER_SUBTLE))
                            .corner_radius(CornerRadius::same(6)),
                        );
                        if refresh_btn
                            .on_hover_text("重新扫描 Windows 扬声器、麦克风与虚拟声卡设备")
                            .clicked()
                        {
                            self.dispatch(UiAction::RefreshDevices);
                            self.show_local_toast("已刷新音频设备列表", false);
                        }

                        // Buffer preset segmented pill (rendered RTL, so add 60 -> 30 -> 15)
                        egui::Frame::new()
                            .fill(palette::BG_SURFACE)
                            .stroke(Stroke::new(1.0_f32, palette::BORDER_SUBTLE))
                            .corner_radius(CornerRadius::same(7))
                            .inner_margin(Margin::symmetric(3, 2))
                            .show(ui, |ui| {
                                ui.spacing_mut().item_spacing.x = 2.0;
                                let presets: &[(u32, &str)] =
                                    &[(60, "稳健 60ms"), (30, "均衡 30ms"), (15, "极速 15ms")];
                                for &(ms, label) in presets {
                                    let selected = snap.buffer_ms == ms;
                                    let (fg, bg) = if selected {
                                        (palette::ACCENT_SKY, palette::TINT_SKY_BG)
                                    } else {
                                        (palette::TEXT_SECONDARY, Color32::TRANSPARENT)
                                    };
                                    let btn = ui.add(
                                        egui::Button::new(RichText::new(label).size(11.0).color(fg))
                                            .fill(bg)
                                            .stroke(if selected {
                                                Stroke::new(1.0_f32, palette::TINT_SKY_BORDER)
                                            } else {
                                                Stroke::NONE
                                            })
                                            .corner_radius(CornerRadius::same(5)),
                                    );
                                    if btn.clicked() && !selected {
                                        self.dispatch(UiAction::SetBufferMs(ms));
                                    }
                                }
                            });

                        // Live RTT & TX/RX Traffic Pill
                        self.render_telemetry_pill(ui, snap);
                    });
                });

                ui.add_space(6.0);

                // Row 2: Manual IP Input + Connect/Disconnect + Discovered LAN Peer Chips
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 7.0;

                    ui.label(
                        RichText::new("对端 IP")
                            .size(12.0)
                            .color(palette::TEXT_SECONDARY),
                    );

                    let ip_edit = ui.add(
                        TextEdit::singleline(&mut self.peer_ip_input)
                            .desired_width(136.0)
                            .font(egui::TextStyle::Monospace)
                            .hint_text("如 192.168.1.5"),
                    );
                    let enter_pressed =
                        ip_edit.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));

                    let is_connected = snap
                        .connected_peer_ip
                        .as_deref()
                        .map(|s| !s.is_empty())
                        .unwrap_or(false);

                    let connect_clicked = ui
                        .add(
                            egui::Button::new(
                                RichText::new(if is_connected { "重连" } else { "连接" })
                                    .size(12.0)
                                    .strong()
                                    .color(Color32::from_rgb(10, 18, 28)),
                            )
                            .fill(palette::ACCENT_SKY)
                            .stroke(Stroke::NONE)
                            .corner_radius(CornerRadius::same(6)),
                        )
                        .clicked();

                    if enter_pressed || connect_clicked {
                        let target = self.peer_ip_input.trim().to_owned();
                        if !target.is_empty() {
                            self.dispatch(UiAction::ConnectPeer(target));
                        } else {
                            self.show_local_toast("请先输入对方局域网 IP 或点击右侧发现的设备", true);
                        }
                    }

                    if is_connected {
                        let disc_btn = ui.add(
                            egui::Button::new(
                                RichText::new("断开")
                                    .size(12.0)
                                    .color(palette::ACCENT_CORAL),
                            )
                            .fill(palette::TINT_CORAL_BG)
                            .stroke(Stroke::new(1.0_f32, palette::TINT_CORAL_BORDER))
                            .corner_radius(CornerRadius::same(6)),
                        );
                        if disc_btn.clicked() {
                            self.dispatch(UiAction::DisconnectPeer);
                        }
                    }

                    // Thin vertical separator
                    let (sep_rect, _) = ui.allocate_exact_size(vec2(1.0, 18.0), Sense::hover());
                    ui.painter().rect_filled(sep_rect, 0, palette::BORDER_SUBTLE);

                    // Discovered LAN peer quick-connect chips
                    if snap.discovered_peers.is_empty() {
                        ui.label(
                            RichText::new(
                                "局域网自动发现中 (UDP 45800) · 启动另一台电脑上的 LanBridge 将自动显示于此",
                            )
                            .size(11.5)
                            .color(palette::TEXT_MUTED),
                        );
                    } else {
                        ScrollArea::horizontal()
                            .id_salt("discovered_peers_bar")
                            .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 6.0;
                                    for peer in &snap.discovered_peers {
                                        let active_peer = snap
                                            .connected_peer_ip
                                            .as_deref()
                                            == Some(peer.ip.as_str());
                                        let mut tags = String::new();
                                        if peer.sending_sys {
                                            tags.push_str(" · 音");
                                        }
                                        if peer.sending_mic {
                                            tags.push_str(" · 麦");
                                        }
                                        let label = format!(
                                            "● {} ({}){}",
                                            sanitize_preview(&peer.hostname, 14),
                                            peer.ip,
                                            tags
                                        );
                                        let (fg, bg, border) = if active_peer {
                                            (
                                                palette::ACCENT_EMERALD,
                                                palette::TINT_EMERALD_BG,
                                                palette::TINT_EMERALD_BORDER,
                                            )
                                        } else {
                                            (
                                                palette::TEXT_PRIMARY,
                                                palette::BG_SURFACE,
                                                palette::BORDER_STRONG,
                                            )
                                        };
                                        let chip = ui.add(
                                            egui::Button::new(
                                                RichText::new(label).size(11.5).color(fg),
                                            )
                                            .fill(bg)
                                            .stroke(Stroke::new(1.0_f32, border))
                                            .corner_radius(CornerRadius::same(11)),
                                        );
                                        if chip
                                            .on_hover_text(format!(
                                                "点击一键连接 {} ({})",
                                                peer.hostname, peer.ip
                                            ))
                                            .clicked()
                                        {
                                            self.peer_ip_input = peer.ip.clone();
                                            self.dispatch(UiAction::ConnectPeer(peer.ip.clone()));
                                        }
                                    }
                                });
                            });
                    }
                });
            });
    }

    fn render_telemetry_pill(&self, ui: &mut Ui, snap: &UiSnapshot) {
        let connected = snap
            .connected_peer_ip
            .as_deref()
            .map(|s| !s.is_empty())
            .unwrap_or(false);

        let (dot_color, glow, rtt_text) = if !connected {
            (palette::TEXT_MUTED, false, "未连接".to_owned())
        } else if let Some(rtt) = snap.rtt_ms {
            let color = if rtt <= 25 {
                palette::ACCENT_EMERALD
            } else if rtt <= 60 {
                palette::ACCENT_AMBER
            } else {
                palette::ACCENT_CORAL
            };
            (color, true, format!("{rtt} ms"))
        } else if snap.peer_online {
            (palette::ACCENT_EMERALD, true, "在线".to_owned())
        } else {
            (palette::ACCENT_AMBER, false, "等待回应".to_owned())
        };

        let traffic_text = format!(
            "▲{} ▼{}",
            format_kbps(snap.tx_kbps),
            format_kbps(snap.rx_kbps)
        );
        let loss_suffix = if snap.packet_loss_pct >= 0.2 {
            format!(" · 丢包{:.1}%", snap.packet_loss_pct)
        } else {
            String::new()
        };

        egui::Frame::new()
            .fill(palette::BG_SURFACE)
            .stroke(Stroke::new(1.0_f32, palette::BORDER_SUBTLE))
            .corner_radius(CornerRadius::same(12))
            .inner_margin(Margin::symmetric(8, 3))
            .show(ui, |ui| {
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 5.0;
                    status_dot(ui, dot_color, glow);
                    ui.label(RichText::new(rtt_text).monospace().size(11.5).color(dot_color));
                    if connected || snap.tx_kbps > 0.5 || snap.rx_kbps > 0.5 {
                        ui.label(
                            RichText::new(format!("{traffic_text}{loss_suffix}"))
                                .monospace()
                                .size(11.0)
                                .color(palette::TEXT_SECONDARY),
                        );
                    }
                });
            });
    }

    // -----------------------------------------------------------------------
    // Left Section (~58%): Bidirectional Audio Studio Mixer (2x2 Cards)
    // -----------------------------------------------------------------------

    fn render_audio_mixer(&mut self, ui: &mut Ui, snap: &UiSnapshot, size: Vec2) {
        ui.allocate_ui_with_layout(size, Layout::top_down(Align::Min), |ui| {
            // Section Header
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("双向音频独立混音台")
                        .strong()
                        .size(14.5)
                        .color(palette::TEXT_PRIMARY),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(
                        RichText::new("四路独立音量 · 双击滑块复位 100%")
                            .size(11.0)
                            .color(palette::TEXT_MUTED),
                    );
                });
            });

            ui.add_space(6.0);

            let gap = 10.0;
            let avail = ui.available_size();
            let card_w = ((avail.x - gap) * 0.5).max(210.0);
            let card_h = ((avail.y - gap) * 0.5).max(236.0);

            ScrollArea::vertical()
                .id_salt("audio_mixer_scroll")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    // Top Row: Send System Audio & Receive System Audio
                    ui.horizontal_top(|ui| {
                        ui.spacing_mut().item_spacing.x = gap;
                        self.render_card_send_sys(ui, snap, vec2(card_w, card_h));
                        self.render_card_recv_sys(ui, snap, vec2(card_w, card_h));
                    });

                    ui.add_space(gap);

                    // Bottom Row: Send Local Mic & Receive Remote Mic
                    ui.horizontal_top(|ui| {
                        ui.spacing_mut().item_spacing.x = gap;
                        self.render_card_send_mic(ui, snap, vec2(card_w, card_h));
                        self.render_card_recv_mic(ui, snap, vec2(card_w, card_h));
                    });
                });
        });
    }

    fn render_card_send_sys(&mut self, ui: &mut Ui, snap: &UiSnapshot, size: Vec2) {
        let ch = &snap.send_sys;
        let accent = palette::ACCENT_SKY;
        ui.allocate_ui_with_layout(size, Layout::top_down(Align::Min), |ui| {
            card_frame(ch.enabled, accent).show(ui, |ui| {
                ui.set_width(size.x - 26.0);
                ui.set_min_height(size.y - 22.0);

                // Header
                let mut enabled = ch.enabled;
                ui.horizontal(|ui| {
                    draw_speaker_icon(
                        ui,
                        if ch.enabled { accent } else { palette::TEXT_MUTED },
                        18.0,
                    );
                    ui.label(
                        RichText::new("发送本机系统音 → 对方")
                            .strong()
                            .size(13.0)
                            .color(palette::TEXT_PRIMARY),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if toggle_switch(ui, &mut enabled, accent).changed() {
                            self.dispatch(UiAction::SetChannelEnabled(
                                ChannelKind::SendSys,
                                enabled,
                            ));
                        }
                    });
                });

                ui.add_space(4.0);

                // Echo-exclusion badge
                ui.horizontal(|ui| {
                    if snap.echo_excluded {
                        status_badge(
                            ui,
                            "✓ 已自动防回声",
                            palette::ACCENT_EMERALD,
                            palette::TINT_EMERALD_BG,
                            palette::TINT_EMERALD_BORDER,
                        );
                    } else {
                        status_badge(
                            ui,
                            "! 标准回环 (注意回声)",
                            palette::ACCENT_AMBER,
                            palette::TINT_AMBER_BG,
                            palette::TINT_AMBER_BORDER,
                        );
                    }
                    ui.label(
                        RichText::new("48kHz 立体声")
                            .size(10.5)
                            .color(palette::TEXT_MUTED),
                    );
                });

                ui.add_space(8.0);

                // VU Meter
                ui.label(
                    RichText::new("发送电平")
                        .size(11.0)
                        .color(palette::TEXT_SECONDARY),
                );
                vu_meter(ui, &self.vu_send_sys, ch.enabled, ch.muted);

                ui.add_space(8.0);

                // Send Gain + Mute
                ui.label(
                    RichText::new("发送增益")
                        .size(11.0)
                        .color(palette::TEXT_SECONDARY),
                );
                let mut vol = ch.volume;
                let mut muted = ch.muted;
                let (vol_changed, mute_toggled) = volume_control(
                    ui,
                    "send_sys",
                    &mut vol,
                    &mut muted,
                    accent,
                    ch.enabled,
                    "软件静音：暂停发送本机系统音（保持采集就绪）；关闭右上角开关可彻底停止系统音回环",
                );
                if vol_changed {
                    self.dispatch(UiAction::SetChannelVolume(ChannelKind::SendSys, vol));
                }
                if mute_toggled {
                    self.dispatch(UiAction::SetChannelMuted(ChannelKind::SendSys, muted));
                }

                ui.add_space(8.0);

                // Bottom Mode / Status well
                well_frame(palette::BORDER_SUBTLE).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    let non_healthy_status = ch
                        .status_text
                        .as_deref()
                        .filter(|s| classify_channel_status(s) != StatusTone::Healthy);
                    if let Some(status) = non_healthy_status {
                        let col = status_tone_color(classify_channel_status(status));
                        ui.label(RichText::new(status).size(11.0).color(col));
                    } else if snap.echo_excluded {
                        ui.label(
                            RichText::new(
                                "WASAPI 进程排除回环：采集本机全部系统音，并自动剔除对方传来的声音，双向互通无回声。",
                            )
                            .size(11.0)
                            .color(palette::TEXT_SECONDARY),
                        );
                    } else {
                        ui.label(
                            RichText::new(
                                "当前处于兼容回环模式：建议接收对方系统音时佩戴耳机或适当调低增益，避免声音循环回声。",
                            )
                            .size(11.0)
                            .color(palette::ACCENT_AMBER),
                        );
                    }
                });
            });
        });
    }

    fn render_card_recv_sys(&mut self, ui: &mut Ui, snap: &UiSnapshot, size: Vec2) {
        let ch = &snap.recv_sys;
        let accent = palette::ACCENT_CYAN;
        ui.allocate_ui_with_layout(size, Layout::top_down(Align::Min), |ui| {
            card_frame(ch.enabled, accent).show(ui, |ui| {
                ui.set_width(size.x - 26.0);
                ui.set_min_height(size.y - 22.0);

                // Header
                let mut enabled = ch.enabled;
                ui.horizontal(|ui| {
                    draw_headphones_icon(
                        ui,
                        if ch.enabled { accent } else { palette::TEXT_MUTED },
                        18.0,
                    );
                    ui.label(
                        RichText::new("接收对方系统音 ← 本机听")
                            .strong()
                            .size(13.0)
                            .color(palette::TEXT_PRIMARY),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if toggle_switch(ui, &mut enabled, accent).changed() {
                            self.dispatch(UiAction::SetChannelEnabled(
                                ChannelKind::RecvSys,
                                enabled,
                            ));
                        }
                    });
                });

                ui.add_space(4.0);

                ui.horizontal(|ui| {
                    status_badge(
                        ui,
                        if ch.enabled { "播放已开启" } else { "播放已暂停" },
                        if ch.enabled {
                            accent
                        } else {
                            palette::TEXT_MUTED
                        },
                        palette::BG_SURFACE,
                        palette::BORDER_SUBTLE,
                    );
                    ui.label(
                        RichText::new("独立混音音量")
                            .size(10.5)
                            .color(palette::TEXT_MUTED),
                    );
                });

                ui.add_space(8.0);

                // VU Meter
                ui.label(
                    RichText::new("接收电平")
                        .size(11.0)
                        .color(palette::TEXT_SECONDARY),
                );
                vu_meter(ui, &self.vu_recv_sys, ch.enabled, ch.muted);

                ui.add_space(8.0);

                // Independent Volume + Mute
                ui.label(
                    RichText::new("播放音量")
                        .size(11.0)
                        .color(palette::TEXT_SECONDARY),
                );
                let mut vol = ch.volume;
                let mut muted = ch.muted;
                let (vol_changed, mute_toggled) = volume_control(
                    ui,
                    "recv_sys",
                    &mut vol,
                    &mut muted,
                    accent,
                    ch.enabled,
                    "软件静音：暂时静音对方系统音播放；关闭右上角开关可彻底释放播放通道",
                );
                if vol_changed {
                    self.dispatch(UiAction::SetChannelVolume(ChannelKind::RecvSys, vol));
                }
                if mute_toggled {
                    self.dispatch(UiAction::SetChannelMuted(ChannelKind::RecvSys, muted));
                }

                ui.add_space(8.0);

                // Output Device Dropdown
                ui.label(
                    RichText::new("输出设备 (扬声器 / 耳机)")
                        .size(11.0)
                        .color(palette::TEXT_SECONDARY),
                );
                if let Some(new_dev_id) = render_device_combo(
                    ui,
                    "recv_sys_device",
                    &ch.selected_device_id,
                    &snap.render_devices,
                    "系统默认播放设备",
                    false,
                ) {
                    self.dispatch(UiAction::SetChannelDevice(
                        ChannelKind::RecvSys,
                        new_dev_id,
                    ));
                }

                if let Some(ref status) = ch.status_text {
                    ui.add_space(4.0);
                    let tone = classify_channel_status(status);
                    let col = status_tone_color(tone);
                    ui.label(RichText::new(truncate_chars(status, 34)).size(10.5).color(col))
                        .on_hover_text(status);
                } else {
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new(
                            "提示：独立调节对方系统音量，不影响本机其他软件或对方麦克风通道。",
                        )
                        .size(10.5)
                        .color(palette::TEXT_MUTED),
                    );
                }
            });
        });
    }

    fn render_card_send_mic(&mut self, ui: &mut Ui, snap: &UiSnapshot, size: Vec2) {
        let ch = &snap.send_mic;
        let accent = palette::ACCENT_VIOLET;
        ui.allocate_ui_with_layout(size, Layout::top_down(Align::Min), |ui| {
            card_frame(ch.enabled, accent).show(ui, |ui| {
                ui.set_width(size.x - 26.0);
                ui.set_min_height(size.y - 22.0);

                // Header
                let mut enabled = ch.enabled;
                ui.horizontal(|ui| {
                    draw_mic_icon(
                        ui,
                        if ch.enabled { accent } else { palette::TEXT_MUTED },
                        18.0,
                    );
                    ui.label(
                        RichText::new("发送本机麦克风 → 对方")
                            .strong()
                            .size(13.0)
                            .color(palette::TEXT_PRIMARY),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if toggle_switch(ui, &mut enabled, accent).changed() {
                            self.dispatch(UiAction::SetChannelEnabled(
                                ChannelKind::SendMic,
                                enabled,
                            ));
                        }
                    });
                });

                ui.add_space(4.0);

                ui.horizontal(|ui| {
                    status_badge(
                        ui,
                        if ch.enabled { "采集中" } else { "未开启" },
                        if ch.enabled {
                            accent
                        } else {
                            palette::TEXT_MUTED
                        },
                        if ch.enabled {
                            palette::TINT_VIOLET_BG
                        } else {
                            palette::BG_SURFACE
                        },
                        if ch.enabled {
                            palette::TINT_VIOLET_BORDER
                        } else {
                            palette::BORDER_SUBTLE
                        },
                    );
                    ui.label(
                        RichText::new("48kHz 单声道 · 语音降噪门")
                            .size(10.5)
                            .color(palette::TEXT_MUTED),
                    );
                });

                ui.add_space(6.0);

                // VU Meter
                vu_meter(ui, &self.vu_send_mic, ch.enabled, ch.muted);

                ui.add_space(6.0);

                // Mic Gain + Mute
                ui.label(
                    RichText::new("麦克风增益")
                        .size(11.0)
                        .color(palette::TEXT_SECONDARY),
                );
                let mut vol = ch.volume;
                let mut muted = ch.muted;
                let (vol_changed, mute_toggled) = volume_control(
                    ui,
                    "send_mic",
                    &mut vol,
                    &mut muted,
                    accent,
                    ch.enabled,
                    "软件静音：仅静音发送内容，麦克风设备仍保持就绪（系统麦克风指示灯仍亮）；如需彻底关闭并释放 Windows 麦克风硬件，请关闭右上角开关",
                );
                if vol_changed {
                    self.dispatch(UiAction::SetChannelVolume(ChannelKind::SendMic, vol));
                }
                if mute_toggled {
                    self.dispatch(UiAction::SetChannelMuted(ChannelKind::SendMic, muted));
                }

                ui.add_space(6.0);

                // Input Mic Dropdown
                ui.label(
                    RichText::new("输入麦克风")
                        .size(11.0)
                        .color(palette::TEXT_SECONDARY),
                );
                if let Some(new_dev_id) = render_device_combo(
                    ui,
                    "send_mic_device",
                    &ch.selected_device_id,
                    &snap.capture_devices,
                    "系统默认麦克风",
                    false,
                ) {
                    self.dispatch(UiAction::SetChannelDevice(
                        ChannelKind::SendMic,
                        new_dev_id,
                    ));
                }

                ui.add_space(5.0);

                // Noise Gate Slider (-60dB .. -15dB)
                let mut gate_db = snap.mic_noise_gate_db.clamp(-60.0, -15.0);
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("降噪门限")
                            .size(11.0)
                            .color(palette::TEXT_SECONDARY),
                    );
                    let slider_w = (ui.available_width() - 52.0).max(60.0);
                    let resp = studio_slider(
                        ui,
                        Id::new("mic_noise_gate"),
                        slider_w,
                        &mut gate_db,
                        -60.0..=-15.0,
                        Some(-45.0),
                        if ch.enabled {
                            accent
                        } else {
                            palette::BORDER_STRONG
                        },
                    );
                    if resp.changed() {
                        self.dispatch(UiAction::SetMicNoiseGateDb(gate_db));
                    }
                    if resp.double_clicked() {
                        self.dispatch(UiAction::SetMicNoiseGateDb(-45.0));
                    }
                    resp.on_hover_text("低于该音量的环境底噪将被自动静音 (-60dB ~ -15dB)，双击恢复 -45dB");

                    ui.label(
                        RichText::new(format!("{:.0} dB", gate_db))
                            .monospace()
                            .size(11.0)
                            .color(palette::TEXT_PRIMARY),
                    );
                });

                if let Some(ref status) = ch.status_text {
                    let tone = classify_channel_status(status);
                    let col = status_tone_color(tone);
                    ui.label(RichText::new(truncate_chars(status, 34)).size(10.5).color(col))
                        .on_hover_text(status);
                }
            });
        });
    }

    fn render_card_recv_mic(&mut self, ui: &mut Ui, snap: &UiSnapshot, size: Vec2) {
        let ch = &snap.recv_mic;
        let accent = palette::ACCENT_EMERALD;
        let selected_is_virtual = snap
            .render_devices
            .iter()
            .any(|d| d.id == ch.selected_device_id && d.is_virtual_cable)
            || (ch.selected_device_id.is_empty() && snap.has_virtual_cable);

        ui.allocate_ui_with_layout(size, Layout::top_down(Align::Min), |ui| {
            card_frame(ch.enabled, accent).show(ui, |ui| {
                ui.set_width(size.x - 26.0);
                ui.set_min_height(size.y - 22.0);

                // Header
                let mut enabled = ch.enabled;
                ui.horizontal(|ui| {
                    draw_virtual_mic_icon(
                        ui,
                        if ch.enabled { accent } else { palette::TEXT_MUTED },
                        18.0,
                    );
                    ui.label(
                        RichText::new("接收对方麦克风 ← 本机输出")
                            .strong()
                            .size(13.0)
                            .color(palette::TEXT_PRIMARY),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if toggle_switch(ui, &mut enabled, accent).changed() {
                            self.dispatch(UiAction::SetChannelEnabled(
                                ChannelKind::RecvMic,
                                enabled,
                            ));
                        }
                    });
                });

                ui.add_space(4.0);

                ui.horizontal(|ui| {
                    if selected_is_virtual {
                        status_badge(
                            ui,
                            "✓ VB-Cable 虚拟麦就绪",
                            palette::ACCENT_EMERALD,
                            palette::TINT_EMERALD_BG,
                            palette::TINT_EMERALD_BORDER,
                        );
                    } else if snap.has_virtual_cable {
                        status_badge(
                            ui,
                            "检测到虚拟声卡",
                            palette::ACCENT_VIOLET,
                            palette::TINT_VIOLET_BG,
                            palette::TINT_VIOLET_BORDER,
                        );
                    } else {
                        status_badge(
                            ui,
                            "直出本机扬声器",
                            palette::TEXT_SECONDARY,
                            palette::BG_SURFACE,
                            palette::BORDER_SUBTLE,
                        );
                    }
                });

                ui.add_space(6.0);

                // VU Meter
                vu_meter(ui, &self.vu_recv_mic, ch.enabled, ch.muted);

                ui.add_space(6.0);

                // Independent Volume + Mute
                ui.label(
                    RichText::new("对方麦音量")
                        .size(11.0)
                        .color(palette::TEXT_SECONDARY),
                );
                let mut vol = ch.volume;
                let mut muted = ch.muted;
                let (vol_changed, mute_toggled) = volume_control(
                    ui,
                    "recv_mic",
                    &mut vol,
                    &mut muted,
                    accent,
                    ch.enabled,
                    "软件静音：暂时静音对方麦克风输出；关闭右上角开关可彻底释放输出设备",
                );
                if vol_changed {
                    self.dispatch(UiAction::SetChannelVolume(ChannelKind::RecvMic, vol));
                }
                if mute_toggled {
                    self.dispatch(UiAction::SetChannelMuted(ChannelKind::RecvMic, muted));
                }

                ui.add_space(6.0);

                // Output Device Dropdown (highlights VB-Cable virtual device)
                ui.label(
                    RichText::new("输出目标设备 (推荐 VB-Cable)")
                        .size(11.0)
                        .color(palette::TEXT_SECONDARY),
                );
                if let Some(new_dev_id) = render_device_combo(
                    ui,
                    "recv_mic_device",
                    &ch.selected_device_id,
                    &snap.render_devices,
                    if snap.has_virtual_cable {
                        "自动优先 VB-Cable 虚拟麦"
                    } else {
                        "系统默认播放设备"
                    },
                    true,
                ) {
                    self.dispatch(UiAction::SetChannelDevice(
                        ChannelKind::RecvMic,
                        new_dev_id,
                    ));
                }

                ui.add_space(4.0);

                // Show non-healthy status if present, and ALWAYS keep the VB-Cable routing tip visible.
                if let Some(ref status) = ch.status_text {
                    let tone = classify_channel_status(status);
                    if tone != StatusTone::Healthy {
                        ui.label(
                            RichText::new(truncate_chars(status, 36))
                                .size(10.5)
                                .color(status_tone_color(tone)),
                        )
                        .on_hover_text(status);
                    }
                }
                ui.label(
                    RichText::new(
                        "提示：选 CABLE Input (VB-Cable) 后，微信/QQ/Discord/游戏选 CABLE Output 即可直接用对方麦克风。",
                    )
                    .size(10.5)
                    .color(palette::TEXT_MUTED),
                );
            });
        });
    }

    // -----------------------------------------------------------------------
    // Right Section (~42%): Bidirectional File Transfer & Quick Clipboard
    // -----------------------------------------------------------------------

    fn render_file_and_clip_panel(&mut self, ui: &mut Ui, snap: &UiSnapshot, size: Vec2) {
        ui.allocate_ui_with_layout(size, Layout::top_down(Align::Min), |ui| {
            // Section Header + Auto-Accept toggle
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("双向文件互传")
                        .strong()
                        .size(14.5)
                        .color(palette::TEXT_PRIMARY),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let mut auto_accept = snap.auto_accept_files;
                    if toggle_switch(ui, &mut auto_accept, palette::ACCENT_EMERALD).changed() {
                        self.dispatch(UiAction::SetAutoAcceptFiles(auto_accept));
                    }
                    ui.label(
                        RichText::new("自动接收文件")
                            .size(11.5)
                            .color(palette::TEXT_SECONDARY),
                    );
                });
            });

            ui.add_space(6.0);

            // Prominent Drag-and-Drop Zone (clickable to pick files too)
            let drop_w = ui.available_width();
            let drop_h = 72.0;
            let (drop_rect, drop_resp) =
                ui.allocate_exact_size(vec2(drop_w, drop_h), Sense::click());
            let hovered_file = ui.ctx().input(|i| !i.raw.hovered_files.is_empty());
            let border_col = if hovered_file {
                palette::ACCENT_SKY
            } else if drop_resp.hovered() {
                palette::TINT_SKY_BORDER
            } else {
                palette::BORDER_STRONG
            };
            let fill_col = if hovered_file {
                palette::TINT_SKY_BG
            } else if drop_resp.hovered() {
                Color32::from_rgb(22, 30, 44)
            } else {
                palette::BG_SURFACE
            };

            ui.painter().rect(
                drop_rect,
                CornerRadius::same(10),
                fill_col,
                Stroke::new(1.2_f32, border_col),
                StrokeKind::Inside,
            );

            // Subtle corner accent ticks to give it a modern drop-target aesthetic
            draw_dashed_inner_border(ui.painter(), drop_rect.shrink(4.0), border_col);

            let mut drop_child = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(drop_rect.shrink2(vec2(12.0, 8.0)))
                    .layout(Layout::left_to_right(Align::Center)),
            );
            drop_child.spacing_mut().item_spacing.x = 10.0;
            draw_drop_icon(
                &mut drop_child,
                if hovered_file || drop_resp.hovered() {
                    palette::ACCENT_SKY
                } else {
                    palette::TEXT_SECONDARY
                },
                28.0,
            );
            drop_child.vertical(|ui| {
                ui.label(
                    RichText::new("拖拽文件或整个文件夹到窗口任意处发送")
                        .strong()
                        .size(12.5)
                        .color(palette::TEXT_PRIMARY),
                );
                ui.label(
                    RichText::new("支持多文件与嵌套目录 · 局域网 TCP 直传不限速 (点此选择)")
                        .size(10.8)
                        .color(palette::TEXT_MUTED),
                );
            });

            if drop_resp.clicked() {
                self.dispatch(UiAction::PickAndSendFiles);
            }

            ui.add_space(6.0);

            // 3 Action Buttons: Select Files / Select Folder / Send Clipboard
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                let btn_w = ((ui.available_width() - 12.0) / 3.0).max(70.0);

                if ui
                    .add_sized(
                        vec2(btn_w, 28.0),
                        egui::Button::new(
                            RichText::new("▲ 选择文件")
                                .size(12.0)
                                .color(palette::TEXT_PRIMARY),
                        )
                        .fill(palette::BG_BUTTON)
                        .stroke(Stroke::new(1.0_f32, palette::BORDER_SUBTLE))
                        .corner_radius(CornerRadius::same(6)),
                    )
                    .clicked()
                {
                    self.dispatch(UiAction::PickAndSendFiles);
                }

                if ui
                    .add_sized(
                        vec2(btn_w, 28.0),
                        egui::Button::new(
                            RichText::new("▲ 选择文件夹")
                                .size(12.0)
                                .color(palette::TEXT_PRIMARY),
                        )
                        .fill(palette::BG_BUTTON)
                        .stroke(Stroke::new(1.0_f32, palette::BORDER_SUBTLE))
                        .corner_radius(CornerRadius::same(6)),
                    )
                    .clicked()
                {
                    self.dispatch(UiAction::PickAndSendFolder);
                }

                if ui
                    .add_sized(
                        vec2(btn_w, 28.0),
                        egui::Button::new(
                            RichText::new("⇄ 发剪贴板")
                                .size(12.0)
                                .color(palette::ACCENT_SKY),
                        )
                        .fill(palette::TINT_SKY_BG)
                        .stroke(Stroke::new(1.0_f32, palette::TINT_SKY_BORDER))
                        .corner_radius(CornerRadius::same(6)),
                    )
                    .on_hover_text("将本机剪贴板文字一键推送给对方")
                    .clicked()
                {
                    self.dispatch(UiAction::SendClipboardText);
                }
            });

            ui.add_space(5.0);

            // Save Directory Row
            egui::Frame::new()
                .fill(palette::BG_CARD)
                .stroke(Stroke::new(1.0_f32, palette::BORDER_SUBTLE))
                .corner_radius(CornerRadius::same(7))
                .inner_margin(Margin::symmetric(8, 4))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 5.0;
                        ui.label(
                            RichText::new("保存目录:")
                                .size(11.0)
                                .color(palette::TEXT_MUTED),
                        );

                        let display_dir = if snap.save_dir.is_empty() {
                            "默认下载目录".to_owned()
                        } else {
                            truncate_path(&snap.save_dir, 26)
                        };
                        ui.label(
                            RichText::new(display_dir)
                                .monospace()
                                .size(11.0)
                                .color(palette::TEXT_SECONDARY),
                        )
                        .on_hover_text(&snap.save_dir);

                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 4.0;
                            if ui
                                .add(
                                    egui::Button::new(
                                        RichText::new("更改").size(11.0).color(palette::TEXT_PRIMARY),
                                    )
                                    .fill(palette::BG_BUTTON)
                                    .corner_radius(CornerRadius::same(5)),
                                )
                                .clicked()
                            {
                                self.dispatch(UiAction::PickSaveDir);
                            }
                            if ui
                                .add(
                                    egui::Button::new(
                                        RichText::new("打开目录")
                                            .size(11.0)
                                            .color(palette::TEXT_PRIMARY),
                                    )
                                    .fill(palette::BG_BUTTON)
                                    .corner_radius(CornerRadius::same(5)),
                                )
                                .clicked()
                                && !snap.save_dir.is_empty()
                            {
                                self.dispatch(UiAction::OpenPath(snap.save_dir.clone()));
                            }
                        });
                    });
                });

            ui.add_space(6.0);

            // Reserve space for bottom Quick Text / Clipboard panel
            let clip_panel_h = if self.clips_expanded { 162.0 } else { 32.0 };
            let queue_h = (ui.available_height() - clip_panel_h - 8.0).max(120.0);

            // Scrollable Transfer Queue Card
            egui::Frame::new()
                .fill(palette::BG_CARD)
                .stroke(Stroke::new(1.0_f32, palette::BORDER_SUBTLE))
                .corner_radius(CornerRadius::same(10))
                .inner_margin(Margin::symmetric(10, 8))
                .show(ui, |ui| {
                    ui.set_min_size(vec2(ui.available_width(), queue_h - 16.0));
                    ui.set_max_height(queue_h - 16.0);

                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("传输队列")
                                .strong()
                                .size(12.0)
                                .color(palette::TEXT_SECONDARY),
                        );
                        if !snap.transfers.is_empty() {
                            ui.label(
                                RichText::new(format!("({})", snap.transfers.len()))
                                    .size(11.0)
                                    .color(palette::TEXT_MUTED),
                            );
                        }
                    });
                    ui.add_space(4.0);

                    if snap.transfers.is_empty() {
                        ui.centered_and_justified(|ui| {
                            ui.label(
                                RichText::new("暂无传输记录 · 拖入文件/文件夹即可直传")
                                    .size(11.5)
                                    .color(palette::TEXT_MUTED),
                            );
                        });
                    } else {
                        ScrollArea::vertical()
                            .id_salt("transfer_queue_scroll")
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                ui.spacing_mut().item_spacing.y = 6.0;
                                for tr in &snap.transfers {
                                    self.render_transfer_item(ui, tr);
                                }
                            });
                    }
                });

            ui.add_space(8.0);

            // Collapsible Bottom Quick Text / Clipboard Panel
            self.render_clips_panel(ui, snap, clip_panel_h);
        });
    }

    fn render_transfer_item(&self, ui: &mut Ui, tr: &UiTransfer) {
        let (dir_tag, dir_color) = if tr.is_outgoing {
            ("▲ 发", palette::ACCENT_SKY)
        } else {
            ("▼ 收", palette::ACCENT_EMERALD)
        };

        let border_col = match tr.status {
            UiTransferStatus::PendingApproval if !tr.is_outgoing => palette::TINT_AMBER_BORDER,
            UiTransferStatus::Failed(_) => palette::TINT_CORAL_BORDER,
            _ => palette::BORDER_SUBTLE,
        };

        well_frame(border_col).show(ui, |ui| {
            ui.set_width(ui.available_width());

            // Row 1: Direction + Title + Count + Status
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 5.0;
                ui.label(RichText::new(dir_tag).strong().size(11.0).color(dir_color));
                let safe_title = sanitize_preview(&tr.title, 20);
                let safe_title_full = sanitize_preview(&tr.title, 128);
                ui.label(
                    RichText::new(safe_title)
                        .strong()
                        .size(12.0)
                        .color(palette::TEXT_PRIMARY),
                )
                .on_hover_text(if tr.peer_ip.is_empty() {
                    safe_title_full
                } else if tr.is_outgoing {
                    format!("{safe_title_full}\n发往 IP: {}", tr.peer_ip)
                } else {
                    format!("{safe_title_full}\n来源 IP: {}", tr.peer_ip)
                });

                if tr.file_count > 1 {
                    ui.label(
                        RichText::new(format!("{}项", tr.file_count))
                            .size(10.5)
                            .color(palette::TEXT_MUTED),
                    );
                }

                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let (st_text, st_color) = match &tr.status {
                        UiTransferStatus::PendingApproval => {
                            if tr.is_outgoing {
                                ("等待对方确认", palette::ACCENT_AMBER)
                            } else {
                                ("待确认", palette::ACCENT_AMBER)
                            }
                        }
                        UiTransferStatus::Transferring => ("传输中", palette::ACCENT_SKY),
                        UiTransferStatus::Completed => ("✓ 已完成", palette::ACCENT_EMERALD),
                        UiTransferStatus::Rejected => ("已拒绝", palette::TEXT_MUTED),
                        UiTransferStatus::Cancelled => ("已取消", palette::TEXT_MUTED),
                        UiTransferStatus::Failed(_) => ("× 失败", palette::ACCENT_CORAL),
                    };
                    ui.label(RichText::new(st_text).size(11.0).color(st_color));
                });
            });

            // Explicit source IP line on incoming transfers so spoofed names/offers are obvious
            if !tr.is_outgoing && !tr.peer_ip.is_empty() {
                let ip_col = if matches!(tr.status, UiTransferStatus::PendingApproval) {
                    palette::ACCENT_AMBER
                } else {
                    palette::TEXT_MUTED
                };
                ui.label(
                    RichText::new(format!("来源 IP: {}", tr.peer_ip))
                        .monospace()
                        .size(10.5)
                        .color(ip_col),
                );
            }

            // Row 2: Progress bar & size/speed metrics
            let frac = if tr.total_bytes == 0 {
                if matches!(tr.status, UiTransferStatus::Completed) {
                    1.0
                } else {
                    0.0
                }
            } else {
                (tr.transferred_bytes as f64 / tr.total_bytes as f64) as f32
            };

            let bar_color = match tr.status {
                UiTransferStatus::Completed => palette::ACCENT_EMERALD,
                UiTransferStatus::Failed(_) => palette::ACCENT_CORAL,
                UiTransferStatus::PendingApproval => palette::ACCENT_AMBER,
                _ => dir_color,
            };

            ui.add_space(3.0);
            progress_bar(ui, frac, bar_color);
            ui.add_space(3.0);

            // Row 3: Byte stats + Action Buttons
            ui.horizontal(|ui| {
                let speed_str = if matches!(tr.status, UiTransferStatus::Transferring)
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
                        speed_str
                    ))
                    .monospace()
                    .size(10.5)
                    .color(palette::TEXT_SECONDARY),
                );

                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    match &tr.status {
                        UiTransferStatus::PendingApproval if !tr.is_outgoing => {
                            if ui
                                .add(
                                    egui::Button::new(
                                        RichText::new("拒绝")
                                            .size(11.0)
                                            .color(palette::ACCENT_CORAL),
                                    )
                                    .fill(palette::TINT_CORAL_BG)
                                    .stroke(Stroke::new(1.0_f32, palette::TINT_CORAL_BORDER))
                                    .corner_radius(CornerRadius::same(5)),
                                )
                                .clicked()
                            {
                                self.dispatch(UiAction::RejectTransfer(tr.id.clone()));
                            }
                            if ui
                                .add(
                                    egui::Button::new(
                                        RichText::new("✓ 接收")
                                            .size(11.0)
                                            .strong()
                                            .color(Color32::from_rgb(10, 24, 18)),
                                    )
                                    .fill(palette::ACCENT_EMERALD)
                                    .stroke(Stroke::NONE)
                                    .corner_radius(CornerRadius::same(5)),
                                )
                                .clicked()
                            {
                                self.dispatch(UiAction::AcceptTransfer(tr.id.clone()));
                            }
                        }
                        UiTransferStatus::PendingApproval | UiTransferStatus::Transferring => {
                            if ui
                                .add(
                                    egui::Button::new(
                                        RichText::new("取消")
                                            .size(11.0)
                                            .color(palette::TEXT_SECONDARY),
                                    )
                                    .fill(palette::BG_BUTTON)
                                    .corner_radius(CornerRadius::same(5)),
                                )
                                .clicked()
                            {
                                self.dispatch(UiAction::CancelTransfer(tr.id.clone()));
                            }
                        }
                        UiTransferStatus::Completed => {
                            if let Some(ref path) = tr.save_path {
                                if ui
                                    .add(
                                        egui::Button::new(
                                            RichText::new("打开位置")
                                                .size(11.0)
                                                .color(palette::ACCENT_SKY),
                                        )
                                        .fill(palette::TINT_SKY_BG)
                                        .stroke(Stroke::new(1.0_f32, palette::TINT_SKY_BORDER))
                                        .corner_radius(CornerRadius::same(5)),
                                    )
                                    .clicked()
                                {
                                    self.dispatch(UiAction::OpenPath(path.clone()));
                                }
                            }
                        }
                        UiTransferStatus::Failed(err) => {
                            ui.label(
                                RichText::new(truncate_chars(err, 22))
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

    fn render_clips_panel(&mut self, ui: &mut Ui, snap: &UiSnapshot, height: f32) {
        egui::Frame::new()
            .fill(palette::BG_CARD)
            .stroke(Stroke::new(1.0_f32, palette::BORDER_SUBTLE))
            .corner_radius(CornerRadius::same(10))
            .inner_margin(Margin::symmetric(10, 7))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.set_max_height(height - 14.0);

                // Collapsible header
                ui.horizontal(|ui| {
                    let toggle_label = if self.clips_expanded {
                        "▼ 快捷文本 / 剪贴板互传"
                    } else {
                        "▶ 快捷文本 / 剪贴板互传"
                    };
                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new(toggle_label)
                                    .strong()
                                    .size(12.0)
                                    .color(palette::TEXT_PRIMARY),
                            )
                            .frame(false),
                        )
                        .clicked()
                    {
                        self.clips_expanded = !self.clips_expanded;
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if !snap.clips.is_empty() {
                            ui.label(
                                RichText::new(format!("{} 条消息", snap.clips.len()))
                                    .size(10.5)
                                    .color(palette::TEXT_MUTED),
                            );
                        }
                    });
                });

                if !self.clips_expanded {
                    return;
                }

                ui.add_space(4.0);

                // Input row + Send button
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    let input_w = (ui.available_width() - 56.0).max(100.0);
                    let edit = ui.add(
                        TextEdit::singleline(&mut self.custom_text_input)
                            .desired_width(input_w)
                            .hint_text("输入文字或链接，回车发送到对方..."),
                    );
                    let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                    let send_clicked = ui
                        .add_sized(
                            vec2(50.0, 24.0),
                            egui::Button::new(
                                RichText::new("发送")
                                    .size(11.5)
                                    .strong()
                                    .color(Color32::from_rgb(10, 18, 28)),
                            )
                            .fill(palette::ACCENT_SKY)
                            .stroke(Stroke::NONE)
                            .corner_radius(CornerRadius::same(5)),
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

                ui.add_space(5.0);

                // Recent clips list
                if snap.clips.is_empty() {
                    ui.label(
                        RichText::new("暂无文本记录 · 发送的链接或剪贴板会显示在此，一键复制")
                            .size(11.0)
                            .color(palette::TEXT_MUTED),
                    );
                } else {
                    ScrollArea::vertical()
                        .id_salt("clips_list_scroll")
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            ui.spacing_mut().item_spacing.y = 4.0;
                            for clip in &snap.clips {
                                egui::Frame::new()
                                    .fill(palette::BG_SURFACE)
                                    .stroke(Stroke::new(1.0_f32, palette::BORDER_SUBTLE))
                                    .corner_radius(CornerRadius::same(6))
                                    .inner_margin(Margin::symmetric(7, 4))
                                    .show(ui, |ui| {
                                        ui.set_width(ui.available_width());
                                        ui.horizontal(|ui| {
                                            let (arrow, col) = if clip.is_outgoing {
                                                ("▲", palette::ACCENT_SKY)
                                            } else {
                                                ("▼", palette::ACCENT_EMERALD)
                                            };
                                            ui.label(RichText::new(arrow).size(10.5).color(col));
                                            let host_display = sanitize_preview(&clip.from_host, 12);
                                            ui.label(
                                                RichText::new(host_display)
                                                    .size(10.5)
                                                    .color(palette::TEXT_SECONDARY),
                                            );
                                            if !clip.peer_ip.is_empty() {
                                                ui.label(
                                                    RichText::new(format!("({})", clip.peer_ip))
                                                        .monospace()
                                                        .size(10.0)
                                                        .color(palette::TEXT_MUTED),
                                                );
                                            }
                                            ui.label(
                                                RichText::new(&clip.time_str)
                                                    .monospace()
                                                    .size(10.0)
                                                    .color(palette::TEXT_MUTED),
                                            );
                                            ui.with_layout(
                                                Layout::right_to_left(Align::Center),
                                                |ui| {
                                                    if ui
                                                        .add(
                                                            egui::Button::new(
                                                                RichText::new("复制")
                                                                    .size(10.5)
                                                                    .color(palette::ACCENT_SKY),
                                                            )
                                                            .fill(palette::TINT_SKY_BG)
                                                            .stroke(Stroke::new(
                                                                1.0_f32,
                                                                palette::TINT_SKY_BORDER,
                                                            ))
                                                            .corner_radius(CornerRadius::same(4)),
                                                        )
                                                        .clicked()
                                                    {
                                                        self.dispatch(UiAction::CopyText(
                                                            clip.text.clone(),
                                                        ));
                                                        self.show_local_toast(
                                                            "已复制到本机剪贴板",
                                                            false,
                                                        );
                                                    }
                                                },
                                            );
                                        });
                                        let preview = sanitize_preview(&clip.text, 44);
                                        let hover_preview = sanitize_preview(&clip.text, 256);
                                        ui.label(
                                            RichText::new(preview)
                                                .size(11.5)
                                                .color(palette::TEXT_PRIMARY),
                                        )
                                        .on_hover_text(hover_preview);
                                    });
                            }
                        });
                }
            });
    }

    // -----------------------------------------------------------------------
    // Global Window Drag-and-Drop Overlay & Drop Handling
    // -----------------------------------------------------------------------

    fn handle_file_drops(&self, ctx: &egui::Context) {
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
        }

        if hovered_count > 0 {
            let screen = ctx.screen_rect();
            let painter = ctx.layer_painter(egui::LayerId::new(
                Order::Foreground,
                Id::new("drag_drop_overlay"),
            ));

            painter.rect_filled(screen, 0, Color32::from_rgba_unmultiplied(11, 16, 26, 210));
            let box_rect = screen.shrink(28.0);
            painter.rect(
                box_rect,
                CornerRadius::same(16),
                Color32::from_rgba_unmultiplied(20, 44, 68, 220),
                Stroke::new(2.0_f32, palette::ACCENT_SKY),
                StrokeKind::Inside,
            );

            let title = format!("松开鼠标，立即发送 {hovered_count} 个文件 / 文件夹至对端");
            painter.text(
                box_rect.center() - vec2(0.0, 12.0),
                egui::Align2::CENTER_CENTER,
                title,
                egui::FontId::proportional(19.0),
                palette::TEXT_PRIMARY,
            );
            painter.text(
                box_rect.center() + vec2(0.0, 18.0),
                egui::Align2::CENTER_CENTER,
                "支持多文件批量直传与完整嵌套目录结构",
                egui::FontId::proportional(13.0),
                palette::ACCENT_SKY,
            );
        }
    }

    // -----------------------------------------------------------------------
    // Floating Toast Banner (Backend notice or transient UI copy toast)
    // -----------------------------------------------------------------------

    fn render_toast(&mut self, ctx: &egui::Context, snap: &UiSnapshot) {
        // Expire transient local toast after 2.6 seconds
        if let Some((_, _, at)) = &self.local_toast {
            if at.elapsed() > Duration::from_millis(2600) {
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

        if let Some((text, is_error)) = active_notice {
            let (fg, bg, border) = if is_error {
                (
                    palette::ACCENT_CORAL,
                    palette::TINT_CORAL_BG,
                    palette::TINT_CORAL_BORDER,
                )
            } else {
                (
                    palette::ACCENT_EMERALD,
                    palette::TINT_EMERALD_BG,
                    palette::TINT_EMERALD_BORDER,
                )
            };

            egui::Area::new(Id::new("lanbridge_toast_area"))
                .order(Order::Foreground)
                .anchor(egui::Align2::CENTER_BOTTOM, vec2(0.0, -14.0))
                .show(ctx, |ui| {
                    egui::Frame::new()
                        .fill(bg)
                        .stroke(Stroke::new(1.0_f32, border))
                        .corner_radius(CornerRadius::same(14))
                        .inner_margin(Margin::symmetric(14, 6))
                        .show(ui, |ui| {
                            ui.label(RichText::new(text).size(12.0).color(fg));
                        });
                });
        }
    }

    // -----------------------------------------------------------------------
    // Firewall & VB-Cable Help Modal
    // -----------------------------------------------------------------------

    fn render_help_modal(&mut self, ctx: &egui::Context) {
        if !self.show_help_modal {
            return;
        }

        // Dimmed backdrop
        let screen = ctx.screen_rect();
        ctx.layer_painter(egui::LayerId::new(
            Order::Middle,
            Id::new("help_modal_backdrop"),
        ))
        .rect_filled(screen, 0, Color32::from_black_alpha(150));

        let mut open = self.show_help_modal;
        egui::Window::new("防火墙与虚拟麦克风配置帮助")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .fixed_size(vec2(575.0, 465.0))
            .show(ctx, |ui| {
                ui.spacing_mut().item_spacing.y = 7.0;

                // Section 1: Ports
                ui.label(
                    RichText::new("1. 局域网通信端口（纯本地直连，无需外网）")
                        .strong()
                        .size(13.5)
                        .color(palette::ACCENT_SKY),
                );
                well_frame(palette::BORDER_SUBTLE).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(
                        RichText::new("• UDP 45800  —  局域网设备自动发现广播")
                            .monospace()
                            .size(12.0),
                    );
                    ui.label(
                        RichText::new("• UDP 45801  —  双向低延迟系统音 & 麦克风音频流")
                            .monospace()
                            .size(12.0),
                    );
                    ui.label(
                        RichText::new("• TCP 45802  —  双向文件 / 文件夹与剪贴板直传")
                            .monospace()
                            .size(12.0),
                    );
                });

                // Section 2: Windows Firewall command
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("2. Windows 防火墙放行命令（仅放行专用网络，管理员 PowerShell）")
                            .strong()
                            .size(13.5)
                            .color(palette::ACCENT_SKY),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui
                            .add(
                                egui::Button::new(
                                    RichText::new("复制命令")
                                        .size(11.5)
                                        .color(palette::ACCENT_SKY),
                                )
                                .fill(palette::TINT_SKY_BG)
                                .stroke(Stroke::new(1.0_f32, palette::TINT_SKY_BORDER))
                                .corner_radius(CornerRadius::same(5)),
                            )
                            .clicked()
                        {
                            self.dispatch(UiAction::CopyText(FIREWALL_PS_CMD.to_owned()));
                            self.show_local_toast("已复制防火墙放行命令", false);
                        }
                    });
                });
                well_frame(palette::BORDER_STRONG).show(ui, |ui| {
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

                // Section 3: VB-Cable Virtual Mic Setup
                ui.label(
                    RichText::new("3. 把对方麦克风直接用于微信 / QQ / Discord / 游戏 (VB-Cable)")
                        .strong()
                        .size(13.5)
                        .color(palette::ACCENT_EMERALD),
                );
                well_frame(palette::BORDER_SUBTLE).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(
                        RichText::new(
                            "① 在本机安装免费虚拟声卡 VB-Audio Virtual Cable，安装后点击顶部「刷新设备」。",
                        )
                        .size(12.0),
                    );
                    ui.label(
                        RichText::new(
                            "② 在「接收对方麦克风」卡片中，将输出设备选为 CABLE Input (VB-Audio Virtual Cable)。",
                        )
                        .size(12.0),
                    );
                    ui.label(
                        RichText::new(
                            "③ 在微信 / QQ / Discord / 游戏语音设置中，把麦克风选为 CABLE Output 即可！",
                        )
                        .size(12.0),
                    );
                });

                // Section 4: Private LAN Trust & Privacy Notice
                ui.label(
                    RichText::new("4. 隐私与局域网安全说明")
                        .strong()
                        .size(13.5)
                        .color(palette::ACCENT_AMBER),
                );
                well_frame(palette::TINT_AMBER_BORDER).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(
                        RichText::new(
                            "本软件零外网请求、零遥测上报，仅在局域网内明文直传音麦与文件。为保障隐私，仅限在可信的家庭或办公专用局域网 (Private) 中使用，切勿在公共 Wi-Fi 开放上述端口。",
                        )
                        .size(11.5)
                        .color(palette::TEXT_SECONDARY),
                    );
                });

                ui.add_space(4.0);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new("我知道了")
                                    .strong()
                                    .size(12.5)
                                    .color(Color32::from_rgb(10, 18, 28)),
                            )
                            .fill(palette::ACCENT_SKY)
                            .stroke(Stroke::NONE)
                            .corner_radius(CornerRadius::same(6)),
                        )
                        .clicked()
                    {
                        self.show_help_modal = false;
                    }
                });
            });

        if !open {
            self.show_help_modal = false;
        }
    }
}

impl eframe::App for LanBridgeApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // Keep VU meters, transfer progress, and RTT telemetry smooth at ~30 fps with tiny CPU usage.
        ctx.request_repaint_after(Duration::from_millis(33));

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

        self.update_vu_meters(&snap);
        self.render_top_bar(ctx, &snap);

        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(palette::BG_APP)
                    .inner_margin(Margin::symmetric(14, 10)),
            )
            .show(ctx, |ui| {
                let avail = ui.available_size();
                let gutter = 12.0;
                let left_w = ((avail.x - gutter) * 0.585).max(440.0);
                let right_w = (avail.x - gutter - left_w).max(280.0);

                ui.horizontal_top(|ui| {
                    ui.spacing_mut().item_spacing.x = gutter;
                    self.render_audio_mixer(ui, &snap, vec2(left_w, avail.y));
                    self.render_file_and_clip_panel(ui, &snap, vec2(right_w, avail.y));
                });
            });

        self.handle_file_drops(ctx);
        self.render_help_modal(ctx);
        self.render_toast(ctx, &snap);
    }
}

// ---------------------------------------------------------------------------
// Private Helpers
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StatusTone {
    Healthy,
    Warning,
    Error,
}

fn classify_channel_status(status: &str) -> StatusTone {
    if status.starts_with("已自动防回声")
        || status.starts_with("输出中")
        || status.starts_with("采集中")
    {
        StatusTone::Healthy
    } else if status.contains("重连") || status.contains("标准回环") || status.contains("回退") {
        StatusTone::Warning
    } else {
        StatusTone::Error
    }
}

fn status_tone_color(tone: StatusTone) -> Color32 {
    match tone {
        StatusTone::Healthy => palette::TEXT_SECONDARY,
        StatusTone::Warning => palette::ACCENT_AMBER,
        StatusTone::Error => palette::ACCENT_CORAL,
    }
}

/// Renders a width-constrained audio device ComboBox; returns `Some(new_device_id)` on change.
fn render_device_combo(
    ui: &mut Ui,
    id_salt: &str,
    selected_id: &str,
    devices: &[UiDeviceOption],
    default_label: &str,
    highlight_virtual: bool,
) -> Option<String> {
    let mut changed_to: Option<String> = None;

    let selected_display = if selected_id.is_empty() {
        default_label.to_owned()
    } else if let Some(dev) = devices.iter().find(|d| d.id == selected_id) {
        format_device_name(dev, highlight_virtual)
    } else {
        default_label.to_owned()
    };

    let combo_w = ui.available_width().max(120.0);
    ComboBox::from_id_salt(id_salt)
        .width(combo_w)
        .selected_text(truncate_chars(&selected_display, 28))
        .show_ui(ui, |ui| {
            if ui
                .selectable_label(selected_id.is_empty(), default_label)
                .clicked()
                && !selected_id.is_empty()
            {
                changed_to = Some(String::new());
            }

            // Sort virtual cables to top when highlighting for Remote Mic output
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
                    RichText::new(label).color(palette::ACCENT_EMERALD).strong()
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

/// Paints subtle inner corner brackets inside the drag-and-drop box.
fn draw_dashed_inner_border(painter: &egui::Painter, rect: egui::Rect, color: Color32) {
    let col = Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 120);
    let s = Stroke::new(1.0_f32, col);
    let len = 8.0;
    let corners = [
        (rect.left_top(), vec2(len, 0.0), vec2(0.0, len)),
        (rect.right_top(), vec2(-len, 0.0), vec2(0.0, len)),
        (rect.left_bottom(), vec2(len, 0.0), vec2(0.0, -len)),
        (rect.right_bottom(), vec2(-len, 0.0), vec2(0.0, -len)),
    ];
    for (origin, dx, dy) in corners {
        painter.line_segment([origin, pos2(origin.x + dx.x, origin.y + dx.y)], s);
        painter.line_segment([origin, pos2(origin.x + dy.x, origin.y + dy.y)], s);
    }
}
