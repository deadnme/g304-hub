use std::time::{Duration, Instant};

use eframe::egui::{
    self, Align2, Color32, CornerRadius, FontId, Frame, Margin, Pos2, Rect, RichText, Sense,
    Stroke, StrokeKind, Vec2, ViewportCommand,
};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

use crate::autoclicker::{AutoclickButton, AutoclickerConfig};
use crate::config::{AppConfig, EventKind, PowerMode};
use crate::ghub_import;
use crate::hidpp::onboard::{
    ButtonAction, G304_BUTTON_NAMES, HID_KEY_CHOICES, OnboardMode, SpecialAction, snap_dpi,
};
use crate::ipc::{IpcClient, IpcCommand};
use crate::system;
use crate::worker::SharedDeviceState;

const BG_MAIN: Color32 = Color32::from_rgb(15, 17, 22);
const BG_PANEL: Color32 = Color32::from_rgb(23, 26, 33);
const BG_ELEVATED: Color32 = Color32::from_rgb(31, 36, 46);
const BORDER_SUBTLE: Color32 = Color32::from_rgb(45, 52, 67);
const ACCENT_CYAN: Color32 = Color32::from_rgb(0, 184, 252);
const ACCENT_GREEN: Color32 = Color32::from_rgb(34, 197, 94);
const ACCENT_AMBER: Color32 = Color32::from_rgb(245, 158, 11);
const ACCENT_RED: Color32 = Color32::from_rgb(239, 68, 68);
const TEXT_PRIMARY: Color32 = Color32::from_rgb(241, 245, 249);
const TEXT_MUTED: Color32 = Color32::from_rgb(148, 163, 184);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveTab {
    Performance,
    Buttons,
    Diagnostics,
}

pub struct G304HubApp {
    config: AppConfig,
    ipc: IpcClient,
    active_tab: ActiveTab,
    selected_slot: usize,   // 0..5 (local presets; G304 flashes chosen preset to HW Slot 1)
    selected_button: usize, // 0..6
    toast: Option<(String, Color32, Instant)>,
    initial_sync_done: bool,
    closing_sent: bool,
    last_daemon_power_mode: PowerMode,
    last_daemon_autoclicker_cfg: AutoclickerConfig,
}

impl G304HubApp {
    pub fn new(cc: &eframe::CreationContext<'_>, mut config: AppConfig, ipc: IpcClient) -> Self {
        apply_dark_theme(&cc.egui_ctx);

        let hwnd_raw = extract_hwnd(cc);
        ipc.bind_ui(cc.egui_ctx.clone(), hwnd_raw);

        let initial_sync = ipc.snapshot();
        config.desired_power_mode = initial_sync.device.desired_power_mode;
        config.autoclicker = initial_sync.autoclicker_config;

        let selected_slot = (config.active_slot.clamp(1, 5) - 1) as usize;

        Self {
            config,
            ipc,
            active_tab: ActiveTab::Performance,
            selected_slot,
            selected_button: 5,
            toast: None,
            initial_sync_done: false,
            closing_sent: false,
            last_daemon_power_mode: initial_sync.device.desired_power_mode,
            last_daemon_autoclicker_cfg: initial_sync.autoclicker_config,
        }
    }

    fn set_toast(&mut self, msg: impl Into<String>, color: Color32) {
        self.toast = Some((msg.into(), color, Instant::now() + Duration::from_secs(6)));
    }

    fn save_config(&mut self) {
        self.config.normalize();
        if let Err(e) = self.config.save() {
            self.set_toast(e, ACCENT_RED);
        }
    }

    fn sync_worker_flags(&self) {
        self.ipc.send(IpcCommand::UpdateConfigFlags {
            enforce_performance_on_reconnect: self.config.enforce_performance_mode_on_reconnect,
            desired_power_mode: self.config.desired_power_mode,
            low_battery_alert_enabled: self.config.low_battery_alert_enabled,
            low_battery_threshold_pct: self.config.low_battery_threshold_pct,
        });
    }
}

impl eframe::App for G304HubApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if self.ipc.should_close() {
            ctx.send_viewport_cmd(ViewportCommand::Close);
            return;
        }

        if self.ipc.take_focus_requested() {
            ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
            ctx.send_viewport_cmd(ViewportCommand::Focus);
        }

        if ctx.input(|i| i.viewport().close_requested()) && !self.closing_sent {
            self.closing_sent = true;
            if !self.config.minimize_to_tray_on_close {
                self.ipc.send_quit_daemon_ack();
            }
            // Allow the GUI window & process to exit cleanly, releasing 100% of GPU memory.
            return;
        }

        let sync = self.ipc.snapshot();
        let state = sync.device;
        let autoclicker_running = sync.autoclicker_running;

        // Only update local config when the daemon's authoritative value actually changed,
        // preventing 1-frame flicker when clicking HI/LO in the GUI.
        if state.desired_power_mode != self.last_daemon_power_mode {
            self.last_daemon_power_mode = state.desired_power_mode;
            self.config.desired_power_mode = state.desired_power_mode;
        }
        if sync.autoclicker_config != self.last_daemon_autoclicker_cfg {
            self.last_daemon_autoclicker_cfg = sync.autoclicker_config;
            self.config.autoclicker = sync.autoclicker_config;
        }

        // Propagate the authentic 255-byte G304 hardware template from Slot 1 to ALL local presets
        // S1..S5 so flashing any preset preserves factory G304 power/LED/reserved bytes!
        if !self.initial_sync_done {
            if let Some(ref snap) = state.snapshot {
                let hw_template = snap
                    .onboard_profiles
                    .first()
                    .and_then(|p| p.raw_template.clone());
                if let Some(tpl) = hw_template {
                    let mut updated = false;
                    for cfg_p in &mut self.config.profiles {
                        if cfg_p.raw_template.is_none() {
                            cfg_p.raw_template = Some(tpl.clone());
                            updated = true;
                        }
                    }
                    if updated {
                        self.save_config();
                    }
                }
                self.initial_sync_done = true;
            }
        }

        if let Some((_, _, exp)) = &self.toast {
            if Instant::now() > *exp {
                self.toast = None;
            }
        }

        // --- TOP HEADER BAR ---
        egui::TopBottomPanel::top("top_header")
            .frame(
                Frame::new()
                    .fill(BG_PANEL)
                    .inner_margin(Margin::symmetric(16, 12))
                    .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE)),
            )
            .show(ctx, |ui| {
                self.render_header(ui, &state, autoclicker_running);
            });

        // --- G HUB CONFLICT WARNING BANNER ---
        if state.diagnostics.has_lghub_conflict() {
            egui::TopBottomPanel::top("ghub_conflict_banner")
                .frame(
                    Frame::new()
                        .fill(Color32::from_rgb(66, 36, 10))
                        .inner_margin(Margin::symmetric(16, 8))
                        .stroke(Stroke::new(1.0_f32, ACCENT_AMBER)),
                )
                .show(ctx, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new("⚠ Logitech G HUB is running")
                                .strong()
                                .color(ACCENT_AMBER),
                        );
                        ui.label(
                            RichText::new(format!(
                                "({}) — it competes for the 046D:C53F receiver and can override Onboard Mode.",
                                state.diagnostics.lghub_processes.join(", ")
                            ))
                            .color(TEXT_PRIMARY)
                            .size(12.5),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui
                                .button(RichText::new("Stop G HUB Now").strong())
                                .clicked()
                            {
                                match system::stop_lghub_processes() {
                                    Ok(msg) => {
                                        self.set_toast(msg, ACCENT_GREEN);
                                        self.ipc.send(IpcCommand::RefreshDiagnostics);
                                        self.ipc.send(IpcCommand::Refresh);
                                    }
                                    Err(e) => self.set_toast(e, ACCENT_RED),
                                }
                            }
                        });
                    });
                });
        }

        // --- BOTTOM STATUS / TOAST BAR ---
        egui::TopBottomPanel::bottom("bottom_bar")
            .frame(
                Frame::new()
                    .fill(BG_PANEL)
                    .inner_margin(Margin::symmetric(16, 8))
                    .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    if let Some((ref msg, color, _)) = self.toast {
                        ui.label(RichText::new(msg).color(color).strong());
                    } else if let Some(ref err) = state.last_error {
                        ui.label(RichText::new(err).color(ACCENT_RED));
                    } else {
                        ui.label(RichText::new(&state.status_message).color(TEXT_MUTED));
                    }

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let (usb_text, usb_col) = match (
                            state.diagnostics.usb_suspend_ac,
                            state.diagnostics.usb_suspend_dc,
                            state.diagnostics.usb_receiver_power_mgmt_enabled,
                        ) {
                            (Some(true), _, _) | (_, Some(true), _) => {
                                ("USB Selective Suspend: ON", ACCENT_AMBER)
                            }
                            (_, _, Some(true)) => ("Receiver USB Power Mgmt: ON", ACCENT_AMBER),
                            (Some(false), Some(false), _) => ("USB Suspend: OFF", ACCENT_GREEN),
                            _ => ("USB Suspend: ?", TEXT_MUTED),
                        };
                        ui.label(RichText::new(usb_text).color(usb_col).size(12.0));
                        ui.separator();
                        ui.label(
                            RichText::new(format!(
                                "Session drops: {}",
                                state.disconnect_count_session
                            ))
                            .color(if state.disconnect_count_session > 0 {
                                ACCENT_RED
                            } else {
                                TEXT_MUTED
                            })
                            .size(12.0),
                        );
                    });
                });
            });

        // --- LEFT INTERACTIVE G304 MOUSE PANEL ---
        egui::SidePanel::left("mouse_visual_panel")
            .resizable(false)
            .exact_width(270.0)
            .frame(
                Frame::new()
                    .fill(BG_MAIN)
                    .inner_margin(Margin::same(14))
                    .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE)),
            )
            .show(ctx, |ui| {
                self.render_mouse_panel(ui, &state, autoclicker_running);
            });

        // --- RIGHT MAIN TABBED AREA ---
        egui::CentralPanel::default()
            .frame(Frame::new().fill(BG_MAIN).inner_margin(Margin::same(16)))
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    tab_button(
                        ui,
                        &mut self.active_tab,
                        ActiveTab::Performance,
                        "Performance & DPI",
                    );
                    tab_button(
                        ui,
                        &mut self.active_tab,
                        ActiveTab::Buttons,
                        "Buttons (G1–G6)",
                    );
                    tab_button(
                        ui,
                        &mut self.active_tab,
                        ActiveTab::Diagnostics,
                        "Diagnostics & System",
                    );
                });
                ui.add_space(10.0);

                egui::ScrollArea::vertical().show(ui, |ui| match self.active_tab {
                    ActiveTab::Performance => {
                        self.render_performance_tab(ui, &state, autoclicker_running)
                    }
                    ActiveTab::Buttons => self.render_buttons_tab(ui),
                    ActiveTab::Diagnostics => self.render_diagnostics_tab(ui, &state),
                });
            });
    }
}

impl G304HubApp {
    fn render_header(
        &mut self,
        ui: &mut egui::Ui,
        state: &SharedDeviceState,
        autoclicker_running: bool,
    ) {
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("G304 HUB")
                            .size(19.0)
                            .strong()
                            .color(TEXT_PRIMARY),
                    );
                    let (conn_text, conn_col) = if state.connected {
                        ("ONLINE", ACCENT_GREEN)
                    } else {
                        ("OFFLINE", ACCENT_RED)
                    };
                    pill_badge(ui, conn_text, conn_col);

                    if let Some(ref snap) = state.snapshot {
                        if let Some(mode) = snap.onboard_mode {
                            let (m_text, m_col) = match mode {
                                OnboardMode::Onboard => ("ONBOARD MEMORY", ACCENT_CYAN),
                                OnboardMode::Host => ("HOST MODE (G HUB)", ACCENT_AMBER),
                            };
                            pill_badge(ui, m_text, m_col);
                        }
                    }

                    if autoclicker_running {
                        pill_badge(
                            ui,
                            &format!("AUTOCLICK {} CPS", self.config.autoclicker.cps),
                            ACCENT_GREEN,
                        );
                        if ui
                            .small_button(RichText::new("Stop").strong().color(ACCENT_RED))
                            .clicked()
                        {
                            self.ipc.send(IpcCommand::AutoclickerStop);
                        }
                    }
                });
                let sub = if let Some(ref snap) = state.snapshot {
                    format!(
                        "{} • FW {} • HID++ {} • 046D:C53F",
                        snap.name, snap.firmware, snap.protocol_version
                    )
                } else {
                    "Logitech G304 LIGHTSPEED • VID 046D PID C53F".into()
                };
                ui.label(RichText::new(sub).size(11.5).color(TEXT_MUTED));
            });

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .add_enabled(!state.busy, egui::Button::new("↻ Refresh"))
                    .clicked()
                {
                    self.ipc.send(IpcCommand::Refresh);
                    self.ipc.send(IpcCommand::RefreshDiagnostics);
                }

                ui.add_space(6.0);

                let current_mode = state
                    .snapshot
                    .as_ref()
                    .and_then(|s| s.power_mode)
                    .unwrap_or(self.config.desired_power_mode);

                let lo_btn = egui::Button::new(RichText::new("LO").strong().color(
                    if current_mode == PowerMode::Endurance {
                        Color32::BLACK
                    } else {
                        TEXT_MUTED
                    },
                ))
                .fill(if current_mode == PowerMode::Endurance {
                    ACCENT_GREEN
                } else {
                    BG_ELEVATED
                });

                if ui
                    .add_enabled(state.connected && !state.busy, lo_btn)
                    .on_hover_text("Endurance Mode (125 Hz, max battery life)")
                    .clicked()
                {
                    self.config.desired_power_mode = PowerMode::Endurance;
                    self.save_config();
                    self.ipc.send(IpcCommand::SetPowerMode {
                        mode: PowerMode::Endurance,
                        persist: false,
                    });
                }

                let hi_btn = egui::Button::new(RichText::new("HI").strong().color(
                    if current_mode == PowerMode::Performance {
                        Color32::BLACK
                    } else {
                        TEXT_MUTED
                    },
                ))
                .fill(if current_mode == PowerMode::Performance {
                    ACCENT_CYAN
                } else {
                    BG_ELEVATED
                });

                if ui
                    .add_enabled(state.connected && !state.busy, hi_btn)
                    .on_hover_text("Performance Mode (up to 1000 Hz / 1 ms)")
                    .clicked()
                {
                    self.config.desired_power_mode = PowerMode::Performance;
                    self.save_config();
                    self.ipc.send(IpcCommand::SetPowerMode {
                        mode: PowerMode::Performance,
                        persist: false,
                    });
                }

                ui.add_space(8.0);

                if let Some(ref bat) = state.snapshot.as_ref().and_then(|s| s.battery.clone()) {
                    let col = match bat.percent {
                        Some(p) if p <= 15 => ACCENT_RED,
                        Some(p) if p <= 35 => ACCENT_AMBER,
                        _ => ACCENT_GREEN,
                    };
                    pill_badge(ui, &format!("BAT {}", bat.level_label), col);
                } else {
                    pill_badge(ui, "BAT —", TEXT_MUTED);
                }
            });
        });
    }

    fn render_mouse_panel(
        &mut self,
        ui: &mut egui::Ui,
        state: &SharedDeviceState,
        autoclicker_running: bool,
    ) {
        ui.label(
            RichText::new("LOCAL PRESETS (FLASHES TO G304 SLOT 1)")
                .size(10.5)
                .strong()
                .color(TEXT_MUTED),
        );
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            for idx in 0..5usize {
                let is_sel = self.selected_slot == idx;
                let label = format!("P{}", idx + 1);
                let btn = egui::Button::new(
                    RichText::new(label)
                        .strong()
                        .color(if is_sel { Color32::BLACK } else { TEXT_PRIMARY }),
                )
                .fill(if is_sel { ACCENT_CYAN } else { BG_ELEVATED })
                .min_size(Vec2::new(42.0, 26.0));
                if ui.add(btn).clicked() {
                    self.selected_slot = idx;
                    self.config.active_slot = (idx + 1) as u8;
                    self.save_config();
                }
            }
        });

        ui.add_space(10.0);

        let desired_size = Vec2::new(240.0, 290.0);
        let (rect, response) = ui.allocate_exact_size(desired_size, Sense::click());
        let painter = ui.painter_at(rect);

        let center = rect.center();
        painter.rect(
            Rect::from_center_size(center, Vec2::new(146.0, 248.0)),
            CornerRadius::same(70),
            BG_PANEL,
            Stroke::new(2.0_f32, BORDER_SUBTLE),
            StrokeKind::Inside,
        );

        painter.line_segment(
            [
                Pos2::new(center.x, center.y - 122.0),
                Pos2::new(center.x, center.y - 16.0),
            ],
            Stroke::new(1.5_f32, BORDER_SUBTLE),
        );

        let hotspots: [(usize, Rect, &str); 6] = [
            (
                0,
                Rect::from_min_max(
                    Pos2::new(center.x - 66.0, center.y - 114.0),
                    Pos2::new(center.x - 10.0, center.y - 26.0),
                ),
                "G1\nLMB",
            ),
            (
                1,
                Rect::from_min_max(
                    Pos2::new(center.x + 10.0, center.y - 114.0),
                    Pos2::new(center.x + 66.0, center.y - 26.0),
                ),
                "G2\nRMB",
            ),
            (
                2,
                Rect::from_center_size(Pos2::new(center.x, center.y - 72.0), Vec2::new(22.0, 44.0)),
                "G3",
            ),
            (
                4,
                Rect::from_center_size(
                    Pos2::new(center.x - 74.0, center.y - 16.0),
                    Vec2::new(20.0, 40.0),
                ),
                "G5",
            ),
            (
                3,
                Rect::from_center_size(
                    Pos2::new(center.x - 74.0, center.y + 30.0),
                    Vec2::new(20.0, 40.0),
                ),
                "G4",
            ),
            (
                5,
                Rect::from_center_size(Pos2::new(center.x, center.y - 22.0), Vec2::new(22.0, 26.0)),
                "G6",
            ),
        ];

        let clicked_pos = if response.clicked() {
            response.interact_pointer_pos()
        } else {
            None
        };

        let profile = &self.config.profiles[self.selected_slot];

        for (b_idx, b_rect, short) in hotspots {
            let is_selected = self.selected_button == b_idx;
            let is_disabled = matches!(profile.buttons[b_idx], ButtonAction::Disabled);
            let is_autoclick = matches!(profile.buttons[b_idx], ButtonAction::Autoclicker);
            let fill = if is_autoclick && autoclicker_running {
                Color32::from_rgba_unmultiplied(34, 197, 94, 95)
            } else if is_selected {
                Color32::from_rgba_unmultiplied(0, 184, 252, 55)
            } else if is_autoclick {
                Color32::from_rgba_unmultiplied(34, 197, 94, 40)
            } else if is_disabled {
                Color32::from_rgb(48, 25, 29)
            } else {
                BG_ELEVATED
            };
            let stroke_col = if is_autoclick {
                ACCENT_GREEN
            } else if is_selected {
                ACCENT_CYAN
            } else if is_disabled {
                ACCENT_RED
            } else {
                BORDER_SUBTLE
            };

            painter.rect(
                b_rect,
                CornerRadius::same(8),
                fill,
                Stroke::new(if is_selected { 2.0_f32 } else { 1.0_f32 }, stroke_col),
                StrokeKind::Inside,
            );
            painter.text(
                b_rect.center(),
                Align2::CENTER_CENTER,
                short,
                FontId::proportional(11.0),
                if is_selected { ACCENT_CYAN } else { TEXT_PRIMARY },
            );

            if let Some(pos) = clicked_pos {
                if b_rect.contains(pos) {
                    self.selected_button = b_idx;
                    self.active_tab = ActiveTab::Buttons;
                }
            }
        }

        painter.text(
            Pos2::new(center.x, center.y + 62.0),
            Align2::CENTER_CENTER,
            "G304",
            FontId::proportional(18.0),
            Color32::from_rgb(71, 85, 105),
        );

        let sel_name = G304_BUTTON_NAMES[self.selected_button];
        let sel_action = profile.buttons[self.selected_button].label();
        Frame::new()
            .fill(BG_PANEL)
            .corner_radius(CornerRadius::same(8))
            .inner_margin(Margin::same(10))
            .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
            .show(ui, |ui| {
                ui.label(RichText::new(sel_name).size(11.5).color(TEXT_MUTED));
                ui.label(
                    RichText::new(sel_action)
                        .size(13.5)
                        .strong()
                        .color(ACCENT_CYAN),
                );
            });

        ui.add_space(12.0);

        let flash_btn = egui::Button::new(
            RichText::new(if state.busy {
                "Flashing G304..."
            } else {
                "⚡ Flash to Onboard Memory"
            })
            .strong()
            .size(13.5)
            .color(Color32::BLACK),
        )
        .fill(ACCENT_CYAN)
        .min_size(Vec2::new(240.0, 38.0));

        if ui
            .add_enabled(!state.busy && state.connected, flash_btn)
            .clicked()
        {
            self.save_config();
            self.ipc.send(IpcCommand::FlashProfiles {
                profiles: self.config.profiles.clone(),
                active_slot: (self.selected_slot + 1) as u8,
                power_mode: self.config.desired_power_mode,
            });
        }

        ui.add_space(6.0);

        ui.horizontal(|ui| {
            if ui
                .add_enabled(
                    state.connected && !state.busy,
                    egui::Button::new("Pull From Mouse").min_size(Vec2::new(116.0, 28.0)),
                )
                .clicked()
            {
                if let Some(ref snap) = state.snapshot {
                    if let Some(hw_p) = snap.onboard_profiles.first() {
                        let mut pulled = hw_p.clone();
                        pulled.slot = (self.selected_slot + 1) as u8;
                        self.config.profiles[self.selected_slot] = pulled;
                        self.save_config();
                        self.set_toast(
                            format!(
                                "Pulled live G304 onboard profile into Preset P{}.",
                                self.selected_slot + 1
                            ),
                            ACCENT_CYAN,
                        );
                    }
                }
            }

            if ui
                .add(egui::Button::new("Import G HUB").min_size(Vec2::new(116.0, 28.0)))
                .clicked()
            {
                self.run_ghub_import();
            }
        });
    }

    fn render_performance_tab(
        &mut self,
        ui: &mut egui::Ui,
        state: &SharedDeviceState,
        autoclicker_running: bool,
    ) {
        let mut changed = false;
        let slot_idx = self.selected_slot;

        card_frame(ui, "DPI STAGES & SENSITIVITY (200 – 12,000 DPI)", |ui| {
            let prof = &mut self.config.profiles[slot_idx];

            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(format!("Default DPI: {}", prof.active_dpi_value()))
                        .size(18.0)
                        .strong()
                        .color(ACCENT_CYAN),
                );
                if let Some(live) = state.snapshot.as_ref().and_then(|s| s.live_dpi.as_ref()) {
                    ui.add_space(12.0);
                    pill_badge(
                        ui,
                        &format!("LIVE HARDWARE: {} DPI", live.current_dpi),
                        ACCENT_GREEN,
                    );
                }
            });

            ui.add_space(10.0);

            let mut remove_idx: Option<usize> = None;
            let count = prof.dpi_levels.len();
            for i in 0..count {
                let is_def = prof.default_dpi_index as usize == i;
                let is_shift = prof.shift_dpi_index as usize == i;
                let mut dpi_val = prof.dpi_levels[i];

                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!("Stage {}", i + 1))
                            .strong()
                            .color(if is_def { ACCENT_CYAN } else { TEXT_PRIMARY }),
                    );

                    if ui
                        .add(
                            egui::Slider::new(&mut dpi_val, 200..=12000)
                                .step_by(50.0)
                                .suffix(" DPI"),
                        )
                        .changed()
                    {
                        prof.dpi_levels[i] = snap_dpi(dpi_val);
                        changed = true;
                    }

                    if ui.selectable_label(is_def, "Default").clicked() {
                        prof.default_dpi_index = i as u8;
                        changed = true;
                    }

                    if ui.selectable_label(is_shift, "Shift").clicked() {
                        prof.shift_dpi_index = i as u8;
                        changed = true;
                    }

                    if state.connected && !state.busy {
                        if ui
                            .small_button("Use")
                            .on_hover_text("Activate this DPI stage index on the mouse now")
                            .clicked()
                        {
                            self.ipc.send(IpcCommand::SetActiveDpiIndex(i as u8));
                        }
                    }

                    if count > 1 && ui.small_button("✕").clicked() {
                        remove_idx = Some(i);
                    }
                });
            }

            if let Some(rm) = remove_idx {
                prof.dpi_levels.remove(rm);
                // Preserve default/shift selection when deleting an earlier stage
                if rm < prof.default_dpi_index as usize {
                    prof.default_dpi_index = prof.default_dpi_index.saturating_sub(1);
                }
                if rm < prof.shift_dpi_index as usize {
                    prof.shift_dpi_index = prof.shift_dpi_index.saturating_sub(1);
                }
                prof.normalize();
                changed = true;
            }

            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if prof.dpi_levels.len() < 5 {
                    if ui.button("+ Add DPI Stage").clicked() {
                        let next = prof
                            .dpi_levels
                            .last()
                            .map(|&v| snap_dpi(v.saturating_add(400)))
                            .unwrap_or(1600);
                        prof.dpi_levels.push(next);
                        changed = true;
                    }
                }
                if ui
                    .button("Reset to Your G HUB DPI (400 / 1200 / 1600 / 3200)")
                    .clicked()
                {
                    prof.dpi_levels = vec![400, 1200, 1600, 3200];
                    prof.default_dpi_index = 2;
                    prof.shift_dpi_index = 0;
                    changed = true;
                }
            });
        });

        ui.add_space(12.0);

        card_frame(ui, "POLLING RATE & POWER MODE", |ui| {
            let prof = &mut self.config.profiles[slot_idx];
            let effective_mode = state
                .snapshot
                .as_ref()
                .and_then(|s| s.power_mode)
                .unwrap_or(self.config.desired_power_mode);
            let live_rate_hz = state.snapshot.as_ref().and_then(|s| s.report_rate_hz);

            ui.horizontal(|ui| {
                ui.label(RichText::new("Report Rate (Polling Rate)").strong());
                if let Some(hz) = live_rate_hz {
                    ui.add_space(10.0);
                    let expected_hz = if effective_mode == PowerMode::Endurance {
                        125
                    } else {
                        prof.report_rate_hz
                    };
                    let badge_col = if hz == expected_hz {
                        ACCENT_GREEN
                    } else {
                        ACCENT_AMBER
                    };
                    let mode_tag = if effective_mode == PowerMode::Endurance {
                        " (LO)"
                    } else {
                        " (HI)"
                    };
                    pill_badge(ui, &format!("LIVE HARDWARE: {hz} Hz{mode_tag}"), badge_col);
                }
            });
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                for rate in [125u16, 250, 500, 1000] {
                    let is_lo = effective_mode == PowerMode::Endurance;
                    let locked_by_lo = is_lo && rate > 125;
                    let selected = if is_lo {
                        rate == 125
                    } else {
                        prof.report_rate_hz == rate
                    };
                    let fill = if selected {
                        if is_lo { ACCENT_GREEN } else { ACCENT_CYAN }
                    } else {
                        BG_ELEVATED
                    };
                    let btn = egui::Button::new(
                        RichText::new(format!("{rate} Hz"))
                            .strong()
                            .color(if selected { Color32::BLACK } else { TEXT_PRIMARY }),
                    )
                    .fill(fill)
                    .min_size(Vec2::new(82.0, 30.0));

                    if ui.add_enabled(!locked_by_lo, btn).clicked() && !is_lo {
                        prof.report_rate_hz = rate;
                        changed = true;
                    }
                }
            });
            if effective_mode == PowerMode::Endurance {
                ui.add_space(4.0);
                ui.label(
                    RichText::new(format!(
                        "Endurance (LO) locks hardware polling to 125 Hz (8 ms). Saved HI preset: {} Hz — switch to HI to restore.",
                        prof.report_rate_hz
                    ))
                    .color(ACCENT_AMBER)
                    .size(12.0),
                );
            }

            ui.add_space(12.0);
            ui.label(RichText::new("G304 Hardware Power Mode (HID++ 0x8090)").strong());
            ui.add_space(4.0);

            ui.add_enabled_ui(state.connected && !state.busy, |ui| {
                ui.horizontal_wrapped(|ui| {
                    let perf_sel = effective_mode == PowerMode::Performance;
                    if ui
                        .selectable_label(
                            perf_sel,
                            RichText::new("⚡ HI — Performance (1 ms / 1000 Hz, ~250h)")
                                .strong(),
                        )
                        .clicked()
                    {
                        self.config.desired_power_mode = PowerMode::Performance;
                        changed = true;
                        self.ipc.send(IpcCommand::SetPowerMode {
                            mode: PowerMode::Performance,
                            persist: false,
                        });
                    }

                    let end_sel = effective_mode == PowerMode::Endurance;
                    if ui
                        .selectable_label(
                            end_sel,
                            RichText::new("🔋 LO — Endurance (8 ms / 125 Hz, ~9 mo)")
                                .strong(),
                        )
                        .clicked()
                    {
                        self.config.desired_power_mode = PowerMode::Endurance;
                        changed = true;
                        self.ipc.send(IpcCommand::SetPowerMode {
                            mode: PowerMode::Endurance,
                            persist: false,
                        });
                    }
                });
            });

            ui.add_space(6.0);
            if ui
                .checkbox(
                    &mut self.config.enforce_performance_mode_on_reconnect,
                    "Re-enforce chosen HI/LO power mode automatically if mouse resets it on wake",
                )
                .changed()
            {
                changed = true;
                self.sync_worker_flags();
            }
        });

        ui.add_space(12.0);

        let mut auto_cfg_changed = false;
        card_frame(ui, "AUTOCLICKER (TOGGLE ON / OFF)", |ui| {
            let running = autoclicker_running;
            ui.horizontal(|ui| {
                if running {
                    pill_badge(
                        ui,
                        &format!(
                            "ACTIVE — {} CPS ({})",
                            self.config.autoclicker.cps,
                            self.config.autoclicker.target_button.label()
                        ),
                        ACCENT_GREEN,
                    );
                } else {
                    pill_badge(ui, "IDLE (PRESS ASSIGNED BUTTON TO TOGGLE)", TEXT_MUTED);
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let btn = egui::Button::new(
                        RichText::new(if running { "■ Stop Now" } else { "▶ Test Start" })
                            .strong()
                            .color(if running { TEXT_PRIMARY } else { Color32::BLACK }),
                    )
                    .fill(if running { ACCENT_RED } else { ACCENT_GREEN });
                    if ui.add(btn).clicked() {
                        self.ipc.send(IpcCommand::AutoclickerToggle);
                    }
                });
            });

            ui.add_space(8.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("Speed:").strong());
                if ui
                    .add(
                        egui::Slider::new(&mut self.config.autoclicker.cps, 1..=100)
                            .suffix(" CPS"),
                    )
                    .changed()
                {
                    auto_cfg_changed = true;
                    changed = true;
                }
                for preset in [10u32, 20, 30, 50] {
                    if ui
                        .selectable_label(
                            self.config.autoclicker.cps == preset,
                            format!("{preset}"),
                        )
                        .clicked()
                    {
                        self.config.autoclicker.cps = preset;
                        auto_cfg_changed = true;
                        changed = true;
                    }
                }
            });

            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("Click Button:").strong());
                for choice in [
                    AutoclickButton::Left,
                    AutoclickButton::Right,
                    AutoclickButton::Middle,
                ] {
                    if ui
                        .selectable_label(
                            self.config.autoclicker.target_button == choice,
                            choice.label(),
                        )
                        .clicked()
                    {
                        self.config.autoclicker.target_button = choice;
                        auto_cfg_changed = true;
                        changed = true;
                    }
                }
            });

            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("Trigger Button (G3–G6 only):").strong());
                let prof = &mut self.config.profiles[slot_idx];
                let current_trigger: Option<usize> = (2..6)
                    .find(|&i| matches!(prof.buttons[i], ButtonAction::Autoclicker));

                if ui.selectable_label(current_trigger.is_none(), "None").clicked() {
                    for i in 2..6 {
                        if matches!(prof.buttons[i], ButtonAction::Autoclicker) {
                            prof.buttons[i] = default_non_autoclick_button(i);
                            changed = true;
                        }
                    }
                }
                for (btn_idx, lbl) in [(2usize, "G3 (Middle)"), (3, "G4 (Back)"), (4, "G5 (Forward)"), (5, "G6 (Top)")] {
                    if ui.selectable_label(current_trigger == Some(btn_idx), lbl).clicked() {
                        for i in 2..6 {
                            if i != btn_idx && matches!(prof.buttons[i], ButtonAction::Autoclicker) {
                                prof.buttons[i] = default_non_autoclick_button(i);
                            }
                        }
                        prof.buttons[btn_idx] = ButtonAction::Autoclicker;
                        changed = true;
                    }
                }
            });

            ui.add_space(4.0);
            ui.label(
                RichText::new("G1 & G2 are protected and cannot be assigned. After changing the trigger button, click 'Flash to Onboard Memory' on the left.")
                    .size(11.5)
                    .color(TEXT_MUTED),
            );
        });

        if auto_cfg_changed {
            self.ipc
                .send(IpcCommand::AutoclickerUpdateConfig(self.config.autoclicker));
        }

        if changed {
            self.save_config();
        }
    }

    fn render_buttons_tab(&mut self, ui: &mut egui::Ui) {
        let mut changed = false;
        let slot_idx = self.selected_slot;

        card_frame(ui, &format!("PRESET P{} SETTINGS", slot_idx + 1), |ui| {
            let prof = &mut self.config.profiles[slot_idx];
            ui.horizontal(|ui| {
                ui.label("Preset Name:");
                if ui.text_edit_singleline(&mut prof.name).changed() {
                    changed = true;
                }
                ui.label(
                    RichText::new("(G304 stores 1 active profile in flash; click Flash to write this preset)")
                        .size(11.5)
                        .color(TEXT_MUTED),
                );
            });
        });

        ui.add_space(10.0);

        card_frame(ui, "ALL 6 BUTTONS (CLICK ANY ROW OR MOUSE DIAGRAM)", |ui| {
            let prof = &mut self.config.profiles[slot_idx];
            for i in 0..G304_BUTTON_NAMES.len() {
                let is_sel = self.selected_button == i;
                let action_label = prof.buttons[i].label();
                let row_bg = if is_sel {
                    BG_ELEVATED
                } else {
                    Color32::TRANSPARENT
                };

                Frame::new()
                    .fill(row_bg)
                    .corner_radius(CornerRadius::same(6))
                    .inner_margin(Margin::symmetric(8, 5))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            if ui
                                .selectable_label(
                                    is_sel,
                                    RichText::new(G304_BUTTON_NAMES[i]).strong(),
                                )
                                .clicked()
                            {
                                self.selected_button = i;
                            }
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    let col = match prof.buttons[i] {
                                        ButtonAction::Disabled => ACCENT_RED,
                                        ButtonAction::Autoclicker => ACCENT_GREEN,
                                        _ => ACCENT_CYAN,
                                    };
                                    ui.label(RichText::new(action_label).color(col).strong());
                                },
                            );
                        });
                    });
            }
        });

        ui.add_space(10.0);

        let b_idx = self.selected_button;
        let mut auto_cfg_changed = false;
        card_frame(
            ui,
            &format!("EDIT BINDING: {}", G304_BUTTON_NAMES[b_idx]),
            |ui| {
                let action = &mut self.config.profiles[slot_idx].buttons[b_idx];

                let cat = match action {
                    ButtonAction::MouseButton(_) => 0,
                    ButtonAction::Keyboard { .. } => 1,
                    ButtonAction::Special(_) => 2,
                    ButtonAction::ConsumerControl(_) => 3,
                    ButtonAction::Autoclicker => 5,
                    ButtonAction::Disabled => 4,
                    ButtonAction::Raw(_) => 4,
                };

                ui.horizontal_wrapped(|ui| {
                    if ui.selectable_label(cat == 0, "Mouse Button").clicked() && cat != 0 {
                        *action = ButtonAction::MouseButton((b_idx as u8 + 1).min(5));
                        changed = true;
                    }
                    if ui.selectable_label(cat == 1, "Keyboard Key").clicked() && cat != 1 {
                        *action = ButtonAction::Keyboard {
                            modifiers: 0,
                            hid_key: 0x04,
                        };
                        changed = true;
                    }
                    if ui.selectable_label(cat == 2, "DPI / Mouse Special").clicked() && cat != 2 {
                        *action = ButtonAction::Special(SpecialAction::CycleDpi);
                        changed = true;
                    }
                    if ui.selectable_label(cat == 3, "Media Key").clicked() && cat != 3 {
                        *action = ButtonAction::ConsumerControl(0x00CD);
                        changed = true;
                    }
                    if b_idx >= 2 {
                        if ui
                            .selectable_label(cat == 5, "Autoclicker (Toggle)")
                            .clicked()
                            && cat != 5
                        {
                            *action = ButtonAction::Autoclicker;
                            changed = true;
                        }
                    }
                    if ui.selectable_label(cat == 4, "Disabled").clicked() && cat != 4 {
                        *action = ButtonAction::Disabled;
                        changed = true;
                    }
                });

                if b_idx < 2 {
                    ui.label(
                        RichText::new("Autoclicker cannot be assigned to G1 or G2 (use G3–G6).")
                            .size(11.0)
                            .color(TEXT_MUTED),
                    );
                }

                ui.add_space(8.0);

                match action {
                    ButtonAction::MouseButton(btn_num) => {
                        ui.horizontal_wrapped(|ui| {
                            for (n, lbl) in [
                                (1u8, "Left Click"),
                                (2, "Right Click"),
                                (3, "Middle Click"),
                                (4, "Back (M4)"),
                                (5, "Forward (M5)"),
                            ] {
                                if ui.selectable_label(*btn_num == n, lbl).clicked() {
                                    *btn_num = n;
                                    changed = true;
                                }
                            }
                        });
                    }
                    ButtonAction::Keyboard { modifiers, hid_key } => {
                        ui.horizontal(|ui| {
                            let mut ctrl = (*modifiers & 0x01) != 0;
                            let mut shift = (*modifiers & 0x02) != 0;
                            let mut alt = (*modifiers & 0x04) != 0;
                            let mut win = (*modifiers & 0x08) != 0;
                            if ui.checkbox(&mut ctrl, "Ctrl").changed()
                                | ui.checkbox(&mut shift, "Shift").changed()
                                | ui.checkbox(&mut alt, "Alt").changed()
                                | ui.checkbox(&mut win, "Win").changed()
                            {
                                *modifiers = (if ctrl { 0x01 } else { 0 })
                                    | (if shift { 0x02 } else { 0 })
                                    | (if alt { 0x04 } else { 0 })
                                    | (if win { 0x08 } else { 0 });
                                changed = true;
                            }
                        });
                        ui.add_space(4.0);
                        let cur_key_name = HID_KEY_CHOICES
                            .iter()
                            .find(|&&(k, _)| k == *hid_key)
                            .map(|&(_, s)| s)
                            .unwrap_or("Custom");
                        egui::ComboBox::from_label("Key")
                            .selected_text(cur_key_name)
                            .show_ui(ui, |ui| {
                                for &(code, name) in HID_KEY_CHOICES {
                                    if ui.selectable_value(hid_key, code, name).changed() {
                                        changed = true;
                                    }
                                }
                            });
                    }
                    ButtonAction::Special(sp) => {
                        ui.horizontal_wrapped(|ui| {
                            for &choice in SpecialAction::ALL {
                                if ui.selectable_label(*sp == choice, choice.label()).clicked() {
                                    *sp = choice;
                                    changed = true;
                                }
                            }
                        });
                    }
                    ButtonAction::ConsumerControl(usage) => {
                        ui.horizontal_wrapped(|ui| {
                            for (code, lbl) in [
                                (0x00CDu16, "Play / Pause"),
                                (0x00E9, "Volume Up"),
                                (0x00EA, "Volume Down"),
                                (0x00E2, "Mute"),
                                (0x00B5, "Next Track"),
                                (0x00B6, "Prev Track"),
                            ] {
                                if ui.selectable_label(*usage == code, lbl).clicked() {
                                    *usage = code;
                                    changed = true;
                                }
                            }
                        });
                    }
                    ButtonAction::Autoclicker => {
                        ui.label(
                            RichText::new("Press once to start autoclicking; press again to stop. Flashed to G304 onboard memory as HID F24.")
                                .color(ACCENT_GREEN),
                        );
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            ui.label("Speed:");
                            if ui
                                .add(
                                    egui::Slider::new(&mut self.config.autoclicker.cps, 1..=100)
                                        .suffix(" CPS"),
                                )
                                .changed()
                            {
                                auto_cfg_changed = true;
                                changed = true;
                            }
                        });
                        ui.horizontal(|ui| {
                            ui.label("Click:");
                            for choice in [
                                AutoclickButton::Left,
                                AutoclickButton::Right,
                                AutoclickButton::Middle,
                            ] {
                                if ui
                                    .selectable_label(
                                        self.config.autoclicker.target_button == choice,
                                        choice.label(),
                                    )
                                    .clicked()
                                {
                                    self.config.autoclicker.target_button = choice;
                                    auto_cfg_changed = true;
                                    changed = true;
                                }
                            }
                        });
                    }
                    ButtonAction::Disabled => {
                        ui.label(
                            RichText::new("This button is disabled in onboard hardware (NO-OP).")
                                .color(TEXT_MUTED),
                        );
                    }
                    ButtonAction::Raw(b) => {
                        ui.label(format!(
                            "Raw firmware action: {:02X} {:02X} {:02X} {:02X}",
                            b[0], b[1], b[2], b[3]
                        ));
                    }
                }
            },
        );

        if auto_cfg_changed {
            self.ipc
                .send(IpcCommand::AutoclickerUpdateConfig(self.config.autoclicker));
        }

        if changed {
            self.save_config();
        }
    }

    fn render_diagnostics_tab(&mut self, ui: &mut egui::Ui, state: &SharedDeviceState) {
        let diag = &state.diagnostics;

        card_frame(ui, "DISCONNECT PREVENTION & G HUB HANDOVER", |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("Logitech G HUB Apps:").strong());
                if diag.has_lghub_conflict() {
                    ui.label(
                        RichText::new(diag.lghub_processes.join(", ")).color(ACCENT_AMBER),
                    );
                    if ui.button("Stop G HUB").clicked() {
                        match system::stop_lghub_processes() {
                            Ok(m) => {
                                self.set_toast(m, ACCENT_GREEN);
                                self.ipc.send(IpcCommand::RefreshDiagnostics);
                                self.ipc.send(IpcCommand::Refresh);
                            }
                            Err(e) => self.set_toast(e, ACCENT_RED),
                        }
                    }
                } else {
                    ui.label(RichText::new("Stopped (No active HID++ conflict)").color(ACCENT_GREEN));
                }
            });

            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("Logitech LampArray Service:").strong());
                if diag.logi_lamparray_service_running {
                    ui.label(
                        RichText::new(
                            "Running — attaches 7 virtual slots to 046D:C53F (can cause mid-game drops)",
                        )
                        .color(ACCENT_AMBER),
                    );
                } else {
                    ui.label(RichText::new("Stopped").color(ACCENT_GREEN));
                }
            });

            if diag.lghub_updater_service_running {
                ui.label(
                    RichText::new("Note: LGHUBUpdaterService (LocalSystem) is running in the background.")
                        .size(11.5)
                        .color(TEXT_MUTED),
                );
            }

            ui.horizontal(|ui| {
                ui.label(RichText::new("G HUB Windows Autostart:").strong());
                if diag.lghub_autostart_enabled {
                    ui.label(RichText::new("Enabled").color(ACCENT_AMBER));
                    if ui.button("Disable G HUB Autostart").clicked() {
                        match system::disable_ghub_autostart() {
                            Ok(()) => {
                                self.set_toast(
                                    "Disabled G HUB Windows startup entry (G HUB remains installed).",
                                    ACCENT_GREEN,
                                );
                                self.ipc.send(IpcCommand::RefreshDiagnostics);
                            }
                            Err(e) => self.set_toast(e, ACCENT_RED),
                        }
                    }
                } else {
                    ui.label(RichText::new("Disabled").color(ACCENT_GREEN));
                }
            });

            ui.horizontal(|ui| {
                ui.label(RichText::new("USB Selective Suspend:").strong());
                let ac_str = match diag.usb_suspend_ac {
                    Some(true) => "AC: ON",
                    Some(false) => "AC: OFF",
                    None => "AC: ?",
                };
                let dc_str = match diag.usb_suspend_dc {
                    Some(true) => "DC: ON",
                    Some(false) => "DC: OFF",
                    None => "DC: ?",
                };
                let col = match (diag.usb_suspend_ac, diag.usb_suspend_dc) {
                    (Some(false), Some(false)) => ACCENT_GREEN,
                    (Some(true), _) | (_, Some(true)) => ACCENT_AMBER,
                    _ => TEXT_MUTED,
                };
                ui.label(RichText::new(format!("{ac_str}, {dc_str}")).color(col));

                if diag.usb_suspend_any_enabled() {
                    if ui.button("Disable USB Selective Suspend").clicked() {
                        match system::disable_usb_selective_suspend() {
                            Ok(m) => {
                                self.set_toast(m, ACCENT_GREEN);
                                self.ipc.send(IpcCommand::RefreshDiagnostics);
                            }
                            Err(e) => self.set_toast(e, ACCENT_RED),
                        }
                    }
                }
            });

            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("Receiver USB Power Mgmt (046D:C53F):").strong());
                match diag.usb_receiver_power_mgmt_enabled {
                    Some(true) => {
                        ui.label(
                            RichText::new("Enabled (Windows can sleep receiver even with power-plan suspend OFF)")
                                .color(ACCENT_AMBER),
                        );
                    }
                    Some(false) => {
                        ui.label(RichText::new("Disabled").color(ACCENT_GREEN));
                    }
                    None => {
                        ui.label(RichText::new("Unknown").color(TEXT_MUTED));
                    }
                }
            });

            if diag.has_receiver_hardening_needed() {
                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    if system::is_elevated() {
                        let fix_btn = egui::Button::new(
                            RichText::new(if state.busy {
                                "Applying USB & Service Fixes..."
                            } else {
                                "Disable Receiver USB Sleep & Stop Logi Services"
                            })
                            .strong()
                            .color(Color32::BLACK),
                        )
                        .fill(ACCENT_AMBER);
                        if ui.add_enabled(!state.busy, fix_btn).clicked() {
                            self.ipc.send(IpcCommand::HardenReceiver);
                        }
                    } else if ui
                        .button(
                            RichText::new("Relaunch as Administrator to Fix USB Sleep & Logi Services")
                                .strong(),
                        )
                        .clicked()
                    {
                        self.ipc.send(IpcCommand::RelaunchAdmin);
                    }
                });
            }

            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if ui
                    .button("Import Active Settings from G HUB (settings.db)")
                    .clicked()
                {
                    self.run_ghub_import();
                }
                if ui.button("Re-check System Status").clicked() {
                    self.ipc.send(IpcCommand::RefreshDiagnostics);
                }
            });
        });

        ui.add_space(10.0);

        card_frame(ui, "APP STARTUP & TRAY PREFERENCES", |ui| {
            let mut changed = false;

            let mut autostart = diag.app_autostart_enabled;
            if ui
                .checkbox(
                    &mut autostart,
                    "Start G304 Hub minimized to system tray on Windows login",
                )
                .changed()
            {
                match system::set_app_autostart(autostart) {
                    Ok(msg) => {
                        self.config.start_minimized_on_login = autostart;
                        changed = true;
                        self.set_toast(msg, ACCENT_GREEN);
                        self.ipc.send(IpcCommand::RefreshDiagnostics);
                    }
                    Err(e) => self.set_toast(e, ACCENT_RED),
                }
            }
            if let Some(ref p) = diag.app_autostart_path {
                let col = if diag.app_autostart_valid {
                    TEXT_MUTED
                } else {
                    ACCENT_RED
                };
                ui.label(
                    RichText::new(format!(
                        "Startup entry: {p}{}",
                        if diag.app_autostart_valid { "" } else { " (MISSING EXE!)" }
                    ))
                    .size(11.0)
                    .color(col),
                );
            }

            if ui
                .checkbox(
                    &mut self.config.minimize_to_tray_on_close,
                    "Keep headless tray daemon running when closing window (0 GPU in tray; Quit from tray menu)",
                )
                .changed()
            {
                changed = true;
            }

            ui.label(
                RichText::new(
                    "Background daemon uses 0 GPU while in tray and enters Windows Efficiency Mode after 5 min of mouse inactivity.",
                )
                .size(11.5)
                .color(TEXT_MUTED),
            );

            ui.horizontal(|ui| {
                if ui
                    .checkbox(
                        &mut self.config.low_battery_alert_enabled,
                        "Windows low battery notification at:",
                    )
                    .changed()
                {
                    changed = true;
                }
                if ui
                    .add(
                        egui::Slider::new(&mut self.config.low_battery_threshold_pct, 5..=50)
                            .suffix("%"),
                    )
                    .changed()
                {
                    changed = true;
                }
            });

            if changed {
                self.save_config();
                self.sync_worker_flags();
            }
        });

        ui.add_space(10.0);

        card_frame(ui, "PASSIVE DISCONNECT & EVENT LOG", |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(
                        "Passively monitors COL01 (0x41 RF drops) & COL02 (HID++ 2.0 broadcasts) with zero extra USB traffic mid-game.",
                    )
                    .size(12.0)
                    .color(TEXT_MUTED),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.small_button("Clear Log").clicked() {
                        self.ipc.send(IpcCommand::ClearEventLog);
                    }
                });
            });

            ui.add_space(6.0);

            if state.events.is_empty() {
                ui.label(RichText::new("No events recorded yet.").color(TEXT_MUTED));
            } else {
                for ev in state.events.iter().rev().take(40) {
                    let col = match ev.kind {
                        EventKind::Connected
                        | EventKind::Reconnected
                        | EventKind::ProfileFlashed => ACCENT_GREEN,
                        EventKind::Disconnected => ACCENT_RED,
                        EventKind::Sleep => TEXT_MUTED,
                        EventKind::Warning => ACCENT_AMBER,
                        EventKind::DpiChanged | EventKind::ModeChanged => ACCENT_CYAN,
                    };
                    let bat = ev
                        .battery_pct
                        .map(|p| format!("{p}%"))
                        .unwrap_or_else(|| "—".into());
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(ev.timestamp.format("%Y-%m-%d %H:%M:%S").to_string())
                                .monospace()
                                .size(11.5)
                                .color(TEXT_MUTED),
                        );
                        ui.label(
                            RichText::new(format!("[{}]", ev.kind.label()))
                                .monospace()
                                .strong()
                                .size(11.5)
                                .color(col),
                        );
                        ui.label(RichText::new(&ev.detail).size(12.0));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.label(
                                RichText::new(format!("BAT {bat}"))
                                    .monospace()
                                    .size(11.0)
                                    .color(TEXT_MUTED),
                            );
                        });
                    });
                }
            }
        });
    }

    fn run_ghub_import(&mut self) {
        match ghub_import::import_from_ghub(None) {
            Ok(report) => {
                let tpl = self.config.profiles[0].raw_template.clone();
                let mut imported = report.profile;
                imported.raw_template = tpl;
                self.config.profiles[0] = imported;
                self.config.low_battery_alert_enabled = report.low_battery_notifications;
                self.selected_slot = 0;
                self.config.active_slot = 1;
                self.save_config();
                self.sync_worker_flags();
                let summary = report.notes.join(" | ");
                self.set_toast(summary, ACCENT_GREEN);
            }
            Err(e) => self.set_toast(format!("G HUB import failed: {e}"), ACCENT_RED),
        }
    }
}

fn default_non_autoclick_button(idx: usize) -> ButtonAction {
    match idx {
        0 => ButtonAction::MouseButton(1),
        1 => ButtonAction::MouseButton(2),
        2 => ButtonAction::MouseButton(3),
        3 => ButtonAction::MouseButton(4),
        4 => ButtonAction::MouseButton(5),
        _ => ButtonAction::Disabled,
    }
}

fn extract_hwnd(cc: &eframe::CreationContext<'_>) -> isize {
    if let Ok(handle) = cc.window_handle() {
        if let RawWindowHandle::Win32(win32) = handle.as_raw() {
            return win32.hwnd.get();
        }
    }
    0
}

fn card_frame(ui: &mut egui::Ui, title: &str, add_contents: impl FnOnce(&mut egui::Ui)) {
    Frame::new()
        .fill(BG_PANEL)
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::same(14))
        .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new(title).size(11.5).strong().color(TEXT_MUTED));
            ui.add_space(6.0);
            add_contents(ui);
        });
}

fn tab_button(ui: &mut egui::Ui, current: &mut ActiveTab, target: ActiveTab, label: &str) {
    let selected = *current == target;
    let btn = egui::Button::new(
        RichText::new(label)
            .strong()
            .color(if selected { Color32::BLACK } else { TEXT_PRIMARY }),
    )
    .fill(if selected { ACCENT_CYAN } else { BG_PANEL })
    .min_size(Vec2::new(135.0, 30.0));
    if ui.add(btn).clicked() {
        *current = target;
    }
}

fn pill_badge(ui: &mut egui::Ui, text: &str, color: Color32) {
    Frame::new()
        .fill(Color32::from_rgba_unmultiplied(
            color.r(),
            color.g(),
            color.b(),
            30,
        ))
        .corner_radius(CornerRadius::same(6))
        .inner_margin(Margin::symmetric(8, 3))
        .stroke(Stroke::new(1.0_f32, color))
        .show(ui, |ui| {
            ui.label(RichText::new(text).size(11.5).strong().color(color));
        });
}

fn apply_dark_theme(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.window_fill = BG_MAIN;
    visuals.panel_fill = BG_MAIN;
    visuals.faint_bg_color = BG_PANEL;
    visuals.extreme_bg_color = BG_ELEVATED;
    visuals.widgets.noninteractive.bg_fill = BG_PANEL;
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, TEXT_PRIMARY);
    visuals.widgets.inactive.bg_fill = BG_ELEVATED;
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, TEXT_PRIMARY);
    visuals.widgets.hovered.bg_fill = Color32::from_rgb(42, 50, 65);
    visuals.widgets.active.bg_fill = ACCENT_CYAN;
    visuals.selection.bg_fill = ACCENT_CYAN;
    visuals.selection.stroke = Stroke::new(1.0_f32, Color32::BLACK);
    ctx.set_visuals(visuals);
}
