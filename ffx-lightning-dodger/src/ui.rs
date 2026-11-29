use crate::audio::AudioEvent;
use crate::config::{
    KeyBinding, KeySlot, MAX_FLASH_THRESHOLD, MIN_FLASH_THRESHOLD, RebindError, UserConfig,
};
use crate::hotkeys::HotkeyThreadHandle;
use crate::state::{
    AppState, PHASE_PAUSED, PHASE_STANDBY_UNFOCUSED, REBIND_NONE, rebind_code_to_slot,
    slot_to_rebind_code,
};
use eframe::egui::{self, Color32, CornerRadius, Margin, RichText, Stroke, Vec2, ViewportCommand};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc::SyncSender;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub const WINDOW_WIDTH: f32 = 350.0;
pub const WINDOW_HEIGHT_COLLAPSED: f32 = 280.0;
const MIN_WINDOW_HEIGHT: f32 = 240.0;
const MAX_AUTO_WINDOW_HEIGHT: f32 = 720.0;

const BG_DARK: Color32 = Color32::from_rgb(0x14, 0x17, 0x1F);
const SURFACE_CARD: Color32 = Color32::from_rgb(0x1E, 0x22, 0x2D);
const BORDER_SUBTLE: Color32 = Color32::from_rgb(0x2E, 0x34, 0x45);
const ACCENT_BLUE: Color32 = Color32::from_rgb(0x3B, 0x82, 0xF6);
const PULSE_EMERALD: Color32 = Color32::from_rgb(0x10, 0xB9, 0x81);
const WARNING_AMBER: Color32 = Color32::from_rgb(0xF5, 0x9E, 0x0B);
const WARNING_BG: Color32 = Color32::from_rgb(0x2F, 0x24, 0x12);
const TEXT_PRIMARY: Color32 = Color32::from_rgb(0xF1, 0xF5, 0xF9);
const TEXT_MUTED: Color32 = Color32::from_rgb(0x94, 0xA3, 0xB8);

const CONFIG_SAVE_DEBOUNCE: Duration = Duration::from_millis(250);
const REBIND_FEEDBACK_DURATION: Duration = Duration::from_secs(2);

pub struct WorkerHandles {
    pub hotkey_handle: Option<HotkeyThreadHandle>,
    pub detector_thread: Option<JoinHandle<()>>,
    pub audio_thread: Option<JoinHandle<()>>,
}

pub struct DodgerApp {
    state: Arc<AppState>,
    audio_tx: SyncSender<AudioEvent>,
    config: UserConfig,
    chime_input_text: String,
    advanced_open: bool,
    last_window_height: f32,
    last_always_on_top: bool,
    config_dirty_since: Option<Instant>,
    rebind_feedback: Option<(String, Instant)>,
    workers: WorkerHandles,
}

impl DodgerApp {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        state: Arc<AppState>,
        audio_tx: SyncSender<AudioEvent>,
        config: UserConfig,
        workers: WorkerHandles,
    ) -> Self {
        apply_dark_theme(&cc.egui_ctx);
        state.set_egui_ctx(cc.egui_ctx.clone());

        let always_on_top = config.always_on_top;
        if always_on_top {
            cc.egui_ctx
                .send_viewport_cmd(ViewportCommand::WindowLevel(egui::WindowLevel::AlwaysOnTop));
        }

        let chime_input_text = config.chime_every_n.to_string();

        Self {
            state,
            audio_tx,
            config,
            chime_input_text,
            advanced_open: false,
            last_window_height: WINDOW_HEIGHT_COLLAPSED,
            last_always_on_top: always_on_top,
            config_dirty_since: None,
            rebind_feedback: None,
            workers,
        }
    }

    fn mark_config_dirty(&mut self) {
        self.state.apply_config(&self.config);
        self.config_dirty_since = Some(Instant::now());
    }

    fn flush_config_if_due(&mut self, force: bool) {
        if let Some(since) = self.config_dirty_since
            && (force || since.elapsed() >= CONFIG_SAVE_DEBOUNCE)
        {
            let _ = self.config.save();
            self.config_dirty_since = None;
        }
    }

    fn poll_rebind_capture(&mut self) {
        if self.state.rebind_cancelled.swap(false, Ordering::AcqRel) {
            self.rebind_feedback = Some(("Rebind cancelled".into(), Instant::now()));
            return;
        }

        let captured_vk = self.state.captured_rebind_vk.swap(0, Ordering::AcqRel);
        if captured_vk == 0 {
            return;
        }

        let slot_code = self.state.rebind_slot.swap(REBIND_NONE, Ordering::AcqRel);
        if let Some(slot) = rebind_code_to_slot(slot_code) {
            match self.config.try_rebind(slot, captured_vk) {
                Ok(()) => {
                    self.mark_config_dirty();
                    self.rebind_feedback = None;
                }
                Err(RebindError::DuplicateKey(other)) => {
                    let other_name = match other {
                        KeySlot::StartPause => "Start/Pause",
                        KeySlot::Reset => "Reset",
                        KeySlot::Dodge => "Dodge",
                    };
                    self.rebind_feedback = Some((
                        format!(
                            "'{}' is already assigned to {other_name}",
                            KeyBinding::new(captured_vk).label()
                        ),
                        Instant::now(),
                    ));
                }
                Err(RebindError::InvalidKey) => {
                    self.rebind_feedback =
                        Some(("That key cannot be bound".into(), Instant::now()));
                }
            }
        }
    }

    fn start_rebind(&mut self, slot: KeySlot) {
        let code = slot_to_rebind_code(slot);
        let current = self.state.rebind_slot.load(Ordering::Acquire);
        if current == code {
            self.state.rebind_slot.store(REBIND_NONE, Ordering::Release);
        } else {
            self.state.captured_rebind_vk.store(0, Ordering::Release);
            self.state.rebind_cancelled.store(false, Ordering::Release);
            self.state.rebind_slot.store(code, Ordering::Release);
            self.rebind_feedback = None;
        }
    }

    fn render_rebind_button(&mut self, ui: &mut egui::Ui, slot: KeySlot, current_vk: u16) {
        let capturing = self.state.rebind_slot.load(Ordering::Relaxed) == slot_to_rebind_code(slot);
        let label = if capturing {
            "Press key... (Esc)".to_string()
        } else {
            KeyBinding::new(current_vk).label()
        };

        let btn = if capturing {
            egui::Button::new(RichText::new(label).size(11.0).color(BG_DARK))
                .fill(WARNING_AMBER)
                .min_size(Vec2::new(62.0, 22.0))
        } else {
            egui::Button::new(RichText::new(label).size(11.5).monospace())
                .fill(SURFACE_CARD)
                .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                .min_size(Vec2::new(56.0, 22.0))
        };

        if ui.add(btn).clicked() {
            self.start_rebind(slot);
        }
    }

    fn render_ui(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        self.poll_rebind_capture();
        self.flush_config_if_due(false);

        if let Some((_, since)) = &self.rebind_feedback
            && since.elapsed() >= REBIND_FEEDBACK_DURATION
        {
            self.rebind_feedback = None;
        }

        // Sync Always-on-Top window level
        if self.config.always_on_top != self.last_always_on_top {
            self.last_always_on_top = self.config.always_on_top;
            ctx.send_viewport_cmd(ViewportCommand::WindowLevel(if self.config.always_on_top {
                egui::WindowLevel::AlwaysOnTop
            } else {
                egui::WindowLevel::Normal
            }));
        }

        let uipi_blocked = self.state.uipi_blocked.load(Ordering::Relaxed);
        let clash_banner = self.state.is_clash_banner_active();

        let armed = self.state.armed.load(Ordering::Relaxed);
        let phase = self.state.status_phase.load(Ordering::Relaxed);
        let ffx_running = self.state.ffx_running.load(Ordering::Relaxed);
        let require_ffx_focus = self.state.require_ffx_focus.load(Ordering::Relaxed);
        let dodge_count = self.state.dodge_count.load(Ordering::Relaxed);
        let dodge_pulse = self.state.is_dodge_pulse_active();
        let live_mean_y = self.state.live_mean_y();

        // Top Bar
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("⚡ FFX Lightning Dodger")
                    .strong()
                    .size(14.0)
                    .color(TEXT_PRIMARY),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let on_top_color = if self.config.always_on_top {
                    TEXT_PRIMARY
                } else {
                    TEXT_MUTED
                };
                let resp = ui
                    .checkbox(
                        &mut self.config.always_on_top,
                        RichText::new("Always on top").size(11.5).color(on_top_color),
                    )
                    .on_hover_text(
                        "Keep this window floating above other windows (works over FFX in Borderless Windowed mode).",
                    );
                if resp.changed() {
                    self.mark_config_dirty();
                }
            });
        });

        ui.add_space(2.0);
        ui.separator();

        // Conditional warning banner (UIPI Admin Elevation or 3-second Clash Reset notice)
        if uipi_blocked {
            egui::Frame::new()
                .fill(WARNING_BG)
                .stroke(Stroke::new(1.0, WARNING_AMBER))
                .corner_radius(CornerRadius::same(4))
                .inner_margin(Margin::symmetric(6, 4))
                .show(ui, |ui| {
                    ui.label(
                        RichText::new(
                            "⚠ FFX is running as Administrator — restart this app as Admin so keypresses can reach the game.",
                        )
                        .size(10.5)
                        .color(WARNING_AMBER),
                    );
                });
            ui.add_space(4.0);
        } else if clash_banner {
            egui::Frame::new()
                .fill(WARNING_BG)
                .stroke(Stroke::new(1.0, WARNING_AMBER))
                .corner_radius(CornerRadius::same(4))
                .inner_margin(Margin::symmetric(6, 4))
                .show(ui, |ui| {
                    ui.label(
                        RichText::new("⚠ Manual 'A' / Confirm pressed — Counter Reset")
                            .size(11.0)
                            .color(WARNING_AMBER),
                    );
                });
            ui.add_space(4.0);
        }

        // Status indicator row
        let (status_color, status_text) = if !armed || phase == PHASE_PAUSED {
            (TEXT_MUTED, "● PAUSED")
        } else if phase == PHASE_STANDBY_UNFOCUSED {
            if ffx_running {
                (WARNING_AMBER, "● STANDBY — Click into FFX")
            } else {
                (WARNING_AMBER, "● STANDBY — FFX.exe not running")
            }
        } else if dodge_pulse {
            (PULSE_EMERALD, "● ARMED — Dodge Triggered!")
        } else if !require_ffx_focus {
            (ACCENT_BLUE, "● ARMED — Watching Screen (Dry Run)")
        } else {
            (ACCENT_BLUE, "● ARMED — Watching FFX")
        };

        ui.horizontal(|ui| {
            ui.label(RichText::new("Status:").size(12.0).color(TEXT_MUTED));
            ui.label(
                RichText::new(status_text)
                    .size(12.0)
                    .strong()
                    .color(status_color),
            );
        });

        ui.add_space(4.0);

        // Counter card
        let card_stroke = if dodge_pulse {
            Stroke::new(1.5, PULSE_EMERALD)
        } else if armed && phase != PHASE_STANDBY_UNFOCUSED {
            Stroke::new(1.0, ACCENT_BLUE)
        } else {
            Stroke::new(1.0, BORDER_SUBTLE)
        };

        egui::Frame::new()
            .fill(SURFACE_CARD)
            .stroke(card_stroke)
            .corner_radius(CornerRadius::same(8))
            .inner_margin(Margin::symmetric(12, 8))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.vertical_centered(|ui| {
                    let count_color = if dodge_pulse {
                        PULSE_EMERALD
                    } else {
                        TEXT_PRIMARY
                    };
                    ui.label(
                        RichText::new(dodge_count.to_string())
                            .monospace()
                            .strong()
                            .size(34.0)
                            .color(count_color),
                    );
                    ui.add_space(2.0);
                    ui.horizontal(|ui| {
                        let reset_label =
                            format!("Reset ({})", KeyBinding::new(self.config.reset_vk).label());
                        let content_w = 152.0;
                        let pad = ((ui.available_width() - content_w) * 0.5).max(0.0);
                        ui.add_space(pad);
                        ui.label(
                            RichText::new("DODGES")
                                .size(11.5)
                                .strong()
                                .color(TEXT_MUTED),
                        );
                        ui.add_space(8.0);
                        if ui
                            .add(
                                egui::Button::new(RichText::new(reset_label).size(11.5))
                                    .fill(BG_DARK)
                                    .stroke(Stroke::new(1.0, BORDER_SUBTLE)),
                            )
                            .clicked()
                        {
                            self.state.reset_counter();
                        }
                    });
                });
            });

        ui.add_space(6.0);

        // Primary Start / Pause CTA button
        let start_key_label = KeyBinding::new(self.config.start_pause_vk).label();
        let (cta_text, cta_fill, cta_stroke) = if armed {
            (
                format!("⏸ PAUSE AUTO-DODGE ({start_key_label})"),
                SURFACE_CARD,
                Stroke::new(1.5, ACCENT_BLUE),
            )
        } else {
            (
                format!("▶ START AUTO-DODGE ({start_key_label})"),
                ACCENT_BLUE,
                Stroke::new(1.0, ACCENT_BLUE),
            )
        };

        let cta = egui::Button::new(
            RichText::new(cta_text)
                .strong()
                .size(13.0)
                .color(TEXT_PRIMARY),
        )
        .fill(cta_fill)
        .stroke(cta_stroke)
        .corner_radius(CornerRadius::same(6))
        .min_size(Vec2::new(ui.available_width(), 32.0));

        if ui.add(cta).clicked() {
            let now_armed = self.state.toggle_armed(&self.audio_tx);
            if now_armed && self.state.require_ffx_focus.load(Ordering::Relaxed) {
                crate::input::focus_ffx_window();
            }
        }

        ui.add_space(6.0);

        // Chime Every N row + preview button
        ui.horizontal(|ui| {
            ui.label(RichText::new("Chime Every:").size(12.0).color(TEXT_MUTED));

            let te = egui::TextEdit::singleline(&mut self.chime_input_text)
                .desired_width(44.0)
                .align(egui::Align2::CENTER_CENTER)
                .font(egui::TextStyle::Monospace);
            let resp = ui.add(te);
            if resp.changed() {
                let digits: String = self
                    .chime_input_text
                    .chars()
                    .filter(|c| c.is_ascii_digit())
                    .collect();
                if digits != self.chime_input_text {
                    self.chime_input_text = digits;
                }
                if let Ok(val) = self.chime_input_text.parse::<u32>()
                    && val >= 1
                {
                    self.config.chime_every_n = val;
                    self.mark_config_dirty();
                }
            }
            if resp.lost_focus() {
                let parsed = self
                    .chime_input_text
                    .parse::<u32>()
                    .unwrap_or(self.config.chime_every_n)
                    .max(1);
                self.config.chime_every_n = parsed;
                self.chime_input_text = parsed.to_string();
                self.mark_config_dirty();
            }

            if ui
                .add(egui::Button::new("-").min_size(Vec2::new(20.0, 20.0)))
                .clicked()
            {
                self.config.chime_every_n = self.config.chime_every_n.saturating_sub(1).max(1);
                self.chime_input_text = self.config.chime_every_n.to_string();
                self.mark_config_dirty();
            }
            if ui
                .add(egui::Button::new("+").min_size(Vec2::new(20.0, 20.0)))
                .clicked()
            {
                self.config.chime_every_n = self.config.chime_every_n.saturating_add(1);
                self.chime_input_text = self.config.chime_every_n.to_string();
                self.mark_config_dirty();
            }

            ui.label(RichText::new("dodges").size(11.5).color(TEXT_MUTED));

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .add(
                        egui::Button::new(RichText::new("🔊").size(12.0))
                            .fill(SURFACE_CARD)
                            .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                            .min_size(Vec2::new(28.0, 22.0)),
                    )
                    .on_hover_text("Preview Victory Fanfare chime")
                    .clicked()
                {
                    let _ = self.audio_tx.try_send(AudioEvent::MilestoneFanfare);
                }
            });
        });

        ui.add_space(2.0);

        // Volume slider row
        ui.horizontal(|ui| {
            ui.label(RichText::new("Volume:").size(12.0).color(TEXT_MUTED));
            ui.add_space(22.0);
            let mut pct = (self.config.volume * 100.0).round() as u32;
            let slider = egui::Slider::new(&mut pct, 0..=100).suffix("%");
            if ui.add(slider).changed() {
                self.config.volume = (pct as f32 / 100.0).clamp(0.0, 1.0);
                self.mark_config_dirty();
            }
        });

        ui.add_space(4.0);

        // Collapsible Hotkeys & Advanced Settings header
        let toggle_label = if self.advanced_open {
            "▾ Hotkeys & Advanced Settings"
        } else {
            "▸ Hotkeys & Advanced Settings"
        };
        if ui
            .add(
                egui::Button::new(RichText::new(toggle_label).size(12.0).color(TEXT_PRIMARY))
                    .frame(false),
            )
            .clicked()
        {
            self.advanced_open = !self.advanced_open;
            if !self.advanced_open {
                self.state.rebind_slot.store(REBIND_NONE, Ordering::Release);
            }
        }

        if self.advanced_open {
            ui.separator();
            ui.add_space(2.0);

            // Keybindings
            ui.horizontal(|ui| {
                ui.label(RichText::new("Start/Pause:").size(11.5).color(TEXT_MUTED));
                self.render_rebind_button(ui, KeySlot::StartPause, self.config.start_pause_vk);
                ui.add_space(8.0);
                ui.label(RichText::new("Reset:").size(11.5).color(TEXT_MUTED));
                self.render_rebind_button(ui, KeySlot::Reset, self.config.reset_vk);
            });

            ui.horizontal(|ui| {
                ui.label(RichText::new("FFX Dodge Key:").size(11.5).color(TEXT_MUTED));
                self.render_rebind_button(ui, KeySlot::Dodge, self.config.dodge_vk);
                ui.label(
                    RichText::new("(Confirm scan code)")
                        .size(10.5)
                        .color(TEXT_MUTED),
                )
                .on_hover_text(
                    "FFX PC ignores keyboard Confirm while a gamepad stick is actively tilted — move with keyboard arrows/WASD while dodging.",
                );
            });

            if let Some((msg, _)) = &self.rebind_feedback {
                ui.label(RichText::new(msg).size(10.5).color(WARNING_AMBER));
            }

            ui.add_space(3.0);

            // Timing & Threshold Sliders
            egui::Grid::new("advanced_sliders")
                .num_columns(2)
                .spacing([8.0, 3.0])
                .show(ui, |ui| {
                    ui.label(RichText::new("Reaction Delay:").size(11.5).color(TEXT_MUTED));
                    if ui
                        .add(
                            egui::Slider::new(&mut self.config.reaction_delay_ms, 0..=150)
                                .suffix(" ms"),
                        )
                        .changed()
                    {
                        self.mark_config_dirty();
                    }
                    ui.end_row();

                    ui.label(RichText::new("Key Hold Time:").size(11.5).color(TEXT_MUTED));
                    if ui
                        .add(
                            egui::Slider::new(&mut self.config.key_hold_ms, 35..=150)
                                .suffix(" ms"),
                        )
                        .on_hover_text("Hold >= 65 ms (~2 full 30 FPS frames) so FFX registers it reliably.")
                        .changed()
                    {
                        self.mark_config_dirty();
                    }
                    ui.end_row();

                    ui.label(RichText::new("Refractory Wait:").size(11.5).color(TEXT_MUTED));
                    if ui
                        .add(
                            egui::Slider::new(&mut self.config.refractory_ms, 80..=600)
                                .suffix(" ms"),
                        )
                        .on_hover_text("Measured from flash trigger; 150 ms supports 1x, 2x, and 4x speeds.")
                        .changed()
                    {
                        self.mark_config_dirty();
                    }
                    ui.end_row();

                    ui.label(RichText::new("Flash Threshold:").size(11.5).color(TEXT_MUTED));
                    let mut thresh_pct = (self.config.flash_threshold * 100.0).round() as u32;
                    let min_pct = (MIN_FLASH_THRESHOLD * 100.0) as u32;
                    let max_pct = (MAX_FLASH_THRESHOLD * 100.0) as u32;
                    if ui
                        .add(egui::Slider::new(&mut thresh_pct, min_pct..=max_pct).suffix("%"))
                        .changed()
                    {
                        self.config.flash_threshold = (thresh_pct as f32 / 100.0)
                            .clamp(MIN_FLASH_THRESHOLD, MAX_FLASH_THRESHOLD);
                        self.mark_config_dirty();
                    }
                    ui.end_row();

                    ui.label(RichText::new("Live Brightness:").size(11.5).color(TEXT_MUTED))
                        .on_hover_text(
                            "Borderless Windowed mode in FFX is recommended if your GPU driver blocks exclusive Fullscreen DXGI capture.",
                        );
                    let state_tag = if live_mean_y >= self.config.flash_threshold {
                        "Flash"
                    } else {
                        "Dark"
                    };
                    let bar = egui::ProgressBar::new(live_mean_y.clamp(0.0, 1.0))
                        .text(format!("{live_mean_y:.2} ({state_tag})"))
                        .desired_height(15.0)
                        .fill(if live_mean_y >= self.config.flash_threshold {
                            PULSE_EMERALD
                        } else {
                            ACCENT_BLUE
                        });
                    ui.add(bar);
                    ui.end_row();

                    ui.label(RichText::new("Active Window:").size(11.5).color(TEXT_MUTED));
                    let ffx_focused = self.state.ffx_focused.load(Ordering::Relaxed);
                    let active_label = self.state.active_window_label();
                    let (win_text, win_color) = if ffx_focused {
                        ("FFX.exe (focused)".to_string(), PULSE_EMERALD)
                    } else {
                        let base = if active_label.is_empty() {
                            "—"
                        } else {
                            active_label.as_str()
                        };
                        if ffx_running {
                            (format!("{base} (FFX running)"), TEXT_MUTED)
                        } else {
                            (format!("{base} (FFX not found)"), WARNING_AMBER)
                        }
                    };
                    ui.add(
                        egui::Label::new(RichText::new(win_text).size(11.0).color(win_color))
                            .truncate(),
                    );
                    ui.end_row();
                });

            ui.add_space(3.0);

            // Safety checkboxes
            let mut req_focus = self.state.require_ffx_focus.load(Ordering::Relaxed);
            if ui
                .checkbox(
                    &mut req_focus,
                    RichText::new("Only active when FINAL FANTASY X is focused").size(11.5),
                )
                .on_hover_text(
                    "Resets to On every time the app launches for safety. Uncheck only for desktop dry-run testing.",
                )
                .changed()
            {
                self.state
                    .require_ffx_focus
                    .store(req_focus, Ordering::Relaxed);
            }

            if ui
                .checkbox(
                    &mut self.config.clash_reset,
                    RichText::new("Reset counter on manual 'A' / Confirm press").size(11.5),
                )
                .on_hover_text(
                    "Passively monitors XInput Slot 0 'A' and physical Confirm keypresses while Armed. DirectInput-only gamepads without Steam Input/XInput are not detected — pause before opening menus or Save Spheres.",
                )
                .changed()
            {
                self.mark_config_dirty();
            }

            ui.add_space(4.0);
            ui.label(
                RichText::new("Tip: Use keyboard arrows/WASD to move — FFX PC ignores keyboard 'C' while a gamepad stick is tilted.")
                    .size(10.5)
                    .color(TEXT_MUTED),
            );
            ui.add_space(2.0);
            ui.horizontal(|ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add(
                            egui::Button::new(RichText::new("Reset Defaults").size(10.5))
                                .fill(SURFACE_CARD)
                                .stroke(Stroke::new(1.0, BORDER_SUBTLE)),
                        )
                        .clicked()
                    {
                        self.config = UserConfig::default();
                        self.chime_input_text = self.config.chime_every_n.to_string();
                        self.state.rebind_slot.store(REBIND_NONE, Ordering::Release);
                        self.rebind_feedback =
                            Some(("Restored default settings".into(), Instant::now()));
                        self.mark_config_dirty();
                    }
                });
            });
        }

        // Reactive + lightweight telemetry repaint cadence
        let repaint_interval = if armed || self.advanced_open || clash_banner || dodge_pulse {
            Duration::from_millis(33)
        } else {
            Duration::from_millis(250)
        };
        ctx.request_repaint_after(repaint_interval);
    }
}

impl eframe::App for DodgerApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(BG_DARK)
                    .inner_margin(Margin::symmetric(12, 8)),
            )
            .show(ui, |ui| {
                let mut content_height = 0.0f32;
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        let resp = ui.vertical(|ui| {
                            self.render_ui(ui);
                        });
                        content_height = resp.response.rect.height();
                    });

                // Auto-fit window height to rendered content so Advanced Settings & checkboxes never clip.
                let target_h = (content_height + 20.0)
                    .ceil()
                    .clamp(MIN_WINDOW_HEIGHT, MAX_AUTO_WINDOW_HEIGHT);
                if (target_h - self.last_window_height).abs() >= 2.0 {
                    self.last_window_height = target_h;
                    ctx.send_viewport_cmd(ViewportCommand::InnerSize(Vec2::new(
                        WINDOW_WIDTH,
                        target_h,
                    )));
                }
            });
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.flush_config_if_due(true);
        self.state.shutdown.store(true, Ordering::Release);

        if let Some(hotkey) = self.workers.hotkey_handle.take() {
            hotkey.shutdown();
        }
        if let Some(det) = self.workers.detector_thread.take() {
            let _ = det.join();
        }
        if let Some(aud) = self.workers.audio_thread.take() {
            let _ = aud.join();
        }
    }
}

fn apply_dark_theme(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.window_fill = BG_DARK;
    visuals.panel_fill = BG_DARK;
    visuals.faint_bg_color = SURFACE_CARD;
    visuals.extreme_bg_color = Color32::from_rgb(0x0D, 0x10, 0x16);
    visuals.widgets.noninteractive.bg_fill = SURFACE_CARD;
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, TEXT_PRIMARY);
    visuals.widgets.inactive.bg_fill = SURFACE_CARD;
    visuals.widgets.inactive.weak_bg_fill = SURFACE_CARD;
    visuals.widgets.hovered.bg_fill = Color32::from_rgb(0x28, 0x2F, 0x40);
    visuals.widgets.active.bg_fill = ACCENT_BLUE;
    visuals.selection.bg_fill = ACCENT_BLUE;
    ctx.set_visuals(visuals);
}
