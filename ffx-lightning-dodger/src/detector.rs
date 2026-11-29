use crate::audio::AudioEvent;
use crate::capture::{CapturePoll, GridMetrics, ScreenCapturer};
use crate::config::{DEFAULT_FLASH_THRESHOLD, MAX_FLASH_THRESHOLD, MIN_FLASH_THRESHOLD};
use crate::input::{
    ForegroundInspector, HeldKeyGuard, HighResTimerGuard, Slot0ClashMonitor, Win32KeySender,
    primary_monitor_target, query_xinput_slot0,
};
use crate::state::{
    AppState, PHASE_ARMED_WATCHING, PHASE_COOLDOWN_WAIT_DARK, PHASE_PAUSED, PHASE_PRESSING_KEY,
    PHASE_REACTION_DELAY, PHASE_STANDBY_UNFOCUSED,
};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc::SyncSender;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

pub const MIN_BRIGHT_FRACTION: f32 = 0.75;
pub const MIN_FLASH_DELTA_Y: f32 = 0.35;
const EMA_ALPHA: f32 = 0.05;

/// Coupled flash detection thresholds derived from the user's `Flash Threshold` setting.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DerivedThresholds {
    pub t_high: f32,
    pub t_rearm: f32,
    pub t_base_max: f32,
}

/// Derives `T_high`, `T_rearm`, and `T_base_max` guaranteeing `T_rearm < T_high` across `[0.60, 0.95]`.
pub fn derive_thresholds(raw_threshold: f32) -> DerivedThresholds {
    let t_high = if raw_threshold.is_finite() {
        raw_threshold.clamp(MIN_FLASH_THRESHOLD, MAX_FLASH_THRESHOLD)
    } else {
        DEFAULT_FLASH_THRESHOLD
    };
    let t_rearm = (t_high - 0.20).min(0.45);
    let t_base_max = (t_high - 0.15).min(0.55);
    DerivedThresholds {
        t_high,
        t_rearm,
        t_base_max,
    }
}

/// Snapshot of runtime settings evaluated on each tick of `FlashDetector`.
#[derive(Debug, Clone, Copy)]
pub struct DetectorConfigSnapshot {
    pub armed: bool,
    pub require_ffx_focus: bool,
    pub ffx_focused: bool,
    pub reaction_delay_ms: u32,
    pub key_hold_ms: u32,
    pub refractory_ms: u32,
    pub flash_threshold: f32,
}

impl DetectorConfigSnapshot {
    pub fn from_state(state: &AppState) -> Self {
        Self {
            armed: state.armed.load(Ordering::Relaxed),
            require_ffx_focus: state.require_ffx_focus.load(Ordering::Relaxed),
            ffx_focused: state.ffx_focused.load(Ordering::Relaxed),
            reaction_delay_ms: state.reaction_delay_ms.load(Ordering::Relaxed),
            key_hold_ms: state.key_hold_ms.load(Ordering::Relaxed),
            refractory_ms: state.refractory_ms.load(Ordering::Relaxed),
            flash_threshold: state.flash_threshold(),
        }
    }
}

/// Side effect requested by `FlashDetector::step`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetectorAction {
    None,
    KeyDown,
    /// Normal completion of `key_hold_ms`: release key, increment dodge counter, and check modulo-N.
    KeyUpAndCount,
    /// Interrupted mid-hold by Pause or Focus Loss: release key immediately without incrementing count.
    KeyUpAbort,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetectorState {
    Paused,
    StandbyUnfocused,
    ArmedWatching,
    ReactionDelay {
        t_trigger: Instant,
    },
    PressingKey {
        t_trigger: Instant,
        t_press_start: Instant,
    },
    CooldownWaitDark {
        t_trigger: Instant,
    },
}

impl DetectorState {
    pub fn phase_code(self) -> u8 {
        match self {
            Self::Paused => PHASE_PAUSED,
            Self::StandbyUnfocused => PHASE_STANDBY_UNFOCUSED,
            Self::ArmedWatching => PHASE_ARMED_WATCHING,
            Self::ReactionDelay { .. } => PHASE_REACTION_DELAY,
            Self::PressingKey { .. } => PHASE_PRESSING_KEY,
            Self::CooldownWaitDark { .. } => PHASE_COOLDOWN_WAIT_DARK,
        }
    }

    pub fn is_timing_critical(self) -> bool {
        matches!(self, Self::ReactionDelay { .. } | Self::PressingKey { .. })
    }
}

/// Pure-Rust hysteresis & interruptible dodge state machine.
pub struct FlashDetector {
    state: DetectorState,
    baseline_y: Option<f32>,
    last_mean_y: f32,
}

impl FlashDetector {
    pub fn new() -> Self {
        Self {
            state: DetectorState::Paused,
            baseline_y: None,
            last_mean_y: 0.0,
        }
    }

    pub fn state(&self) -> DetectorState {
        self.state
    }

    /// Advances the state machine using `now`, current config snapshot, and optional fresh frame metrics.
    pub fn step(
        &mut self,
        now: Instant,
        cfg: &DetectorConfigSnapshot,
        frame: Option<GridMetrics>,
    ) -> DetectorAction {
        // 1. Immediate pause interruption
        if !cfg.armed {
            let was_pressing = matches!(self.state, DetectorState::PressingKey { .. });
            self.state = DetectorState::Paused;
            self.baseline_y = None;
            return if was_pressing {
                DetectorAction::KeyUpAbort
            } else {
                DetectorAction::None
            };
        }

        // 2. Immediate foreground window guard interruption
        if cfg.require_ffx_focus && !cfg.ffx_focused {
            let was_pressing = matches!(self.state, DetectorState::PressingKey { .. });
            self.state = DetectorState::StandbyUnfocused;
            self.baseline_y = None;
            return if was_pressing {
                DetectorAction::KeyUpAbort
            } else {
                DetectorAction::None
            };
        }

        let th = derive_thresholds(cfg.flash_threshold);

        // 3. Update ambient EMA baseline only on dark frames (`mean_y < T_base_max`)
        if let Some(m) = frame {
            self.last_mean_y = m.mean_y;
            if m.mean_y < th.t_base_max {
                self.baseline_y = Some(match self.baseline_y {
                    None => m.mean_y,
                    Some(prev) => prev + EMA_ALPHA * (m.mean_y - prev),
                });
            }
        }

        // 4. Advance active state transitions
        match self.state {
            DetectorState::Paused | DetectorState::StandbyUnfocused => {
                self.state = DetectorState::ArmedWatching;
                DetectorAction::None
            }
            DetectorState::ArmedWatching => {
                if let (Some(m), Some(base)) = (frame, self.baseline_y)
                    && m.bright_fraction >= MIN_BRIGHT_FRACTION
                    && (m.mean_y - base) >= MIN_FLASH_DELTA_Y
                {
                    if cfg.reaction_delay_ms == 0 {
                        self.state = DetectorState::PressingKey {
                            t_trigger: now,
                            t_press_start: now,
                        };
                        return DetectorAction::KeyDown;
                    }
                    self.state = DetectorState::ReactionDelay { t_trigger: now };
                }
                DetectorAction::None
            }
            DetectorState::ReactionDelay { t_trigger } => {
                if now.saturating_duration_since(t_trigger)
                    >= Duration::from_millis(cfg.reaction_delay_ms as u64)
                {
                    self.state = DetectorState::PressingKey {
                        t_trigger,
                        t_press_start: now,
                    };
                    return DetectorAction::KeyDown;
                }
                DetectorAction::None
            }
            DetectorState::PressingKey {
                t_trigger,
                t_press_start,
            } => {
                if now.saturating_duration_since(t_press_start)
                    >= Duration::from_millis(cfg.key_hold_ms as u64)
                {
                    self.state = DetectorState::CooldownWaitDark { t_trigger };
                    return DetectorAction::KeyUpAndCount;
                }
                DetectorAction::None
            }
            DetectorState::CooldownWaitDark { t_trigger } => {
                let current_y = frame.map(|m| m.mean_y).unwrap_or(self.last_mean_y);
                if now.saturating_duration_since(t_trigger)
                    >= Duration::from_millis(cfg.refractory_ms as u64)
                    && current_y <= th.t_rearm
                {
                    self.state = DetectorState::ArmedWatching;
                }
                DetectorAction::None
            }
        }
    }
}

impl Default for FlashDetector {
    fn default() -> Self {
        Self::new()
    }
}

/// Spawns Thread 3: high-precision screen capture, Slot 0 XInput clash check, and dodge worker loop.
pub fn spawn_detector_thread(
    state: Arc<AppState>,
    audio_tx: SyncSender<AudioEvent>,
) -> JoinHandle<()> {
    thread::Builder::new()
        .name("ffx-detector".into())
        .spawn(move || {
            let mut inspector = ForegroundInspector::new();
            let mut capturer = ScreenCapturer::new();
            let mut detector = FlashDetector::new();
            let mut clash_monitor = Slot0ClashMonitor::new();
            let mut held_key = HeldKeyGuard::new(Win32KeySender);
            let mut timer_guard = HighResTimerGuard::new();
            let mut last_idle_sample = Instant::now() - Duration::from_secs(1);

            while !state.shutdown.load(Ordering::Relaxed) {
                let now = Instant::now();

                // 1. Update foreground / UIPI / FFX running status
                let fg = inspector.inspect();
                let prev_ffx = state.ffx_focused.swap(fg.ffx_focused, Ordering::Relaxed);
                let prev_running = state.ffx_running.swap(fg.ffx_running, Ordering::Relaxed);
                let prev_self = state.self_focused.swap(fg.self_focused, Ordering::Relaxed);
                let prev_uipi = state.uipi_blocked.swap(fg.uipi_blocked, Ordering::Relaxed);
                let label_changed = state.set_active_window_label(&fg.active_window_label);
                if prev_ffx != fg.ffx_focused
                    || prev_running != fg.ffx_running
                    || prev_self != fg.self_focused
                    || prev_uipi != fg.uipi_blocked
                    || label_changed
                {
                    state.request_repaint();
                }

                let cfg = DetectorConfigSnapshot::from_state(&state);
                timer_guard.set_active(cfg.armed);

                // 2. Passive Slot 0 XInput 'A' rising-edge clash monitor (only while Armed & watching)
                let actively_watching = cfg.armed && (cfg.ffx_focused || !cfg.require_ffx_focus);
                let clash_enabled = actively_watching && state.clash_reset.load(Ordering::Relaxed);
                if clash_monitor.poll_with(now, clash_enabled, query_xinput_slot0) {
                    state.trigger_clash_reset(&audio_tx);
                }

                let target = if fg.ffx_focused {
                    fg.capture_target
                } else if !cfg.require_ffx_focus {
                    primary_monitor_target()
                } else {
                    None
                };

                let th = derive_thresholds(cfg.flash_threshold);

                // 3. Poll screen capture according to current state cadence
                let frame = if detector.state().is_timing_critical() {
                    // During ReactionDelay / PressingKey: never block on DXGI; slice at 1 ms.
                    None
                } else if actively_watching {
                    if let Some(t) = target {
                        match capturer.poll(
                            t.client_rect,
                            t.monitor_rect,
                            t.monitor_handle,
                            th.t_high,
                            8,
                        ) {
                            CapturePoll::Sampled(m) => {
                                state.set_live_mean_y(m.mean_y);
                                Some(m)
                            }
                            CapturePoll::Unchanged | CapturePoll::Unavailable => None,
                        }
                    } else {
                        None
                    }
                } else {
                    // Paused / StandbyUnfocused: sample at ~10 Hz when a target is visible so the
                    // Advanced Settings Live Brightness calibration bar remains responsive.
                    if let Some(t) = target
                        && now.saturating_duration_since(last_idle_sample)
                            >= Duration::from_millis(100)
                    {
                        last_idle_sample = now;
                        if let CapturePoll::Sampled(m) = capturer.poll(
                            t.client_rect,
                            t.monitor_rect,
                            t.monitor_handle,
                            th.t_high,
                            0,
                        ) {
                            state.set_live_mean_y(m.mean_y);
                        }
                    }
                    None
                };

                // 4. Advance detector state machine and execute side effects
                let action = detector.step(Instant::now(), &cfg, frame);
                match action {
                    DetectorAction::None => {}
                    DetectorAction::KeyDown => {
                        let dodge_vk = state.dodge_vk.load(Ordering::Relaxed);
                        held_key.press(dodge_vk);
                    }
                    DetectorAction::KeyUpAndCount => {
                        held_key.release();
                        state.record_dodge(&audio_tx);
                    }
                    DetectorAction::KeyUpAbort => {
                        held_key.release();
                    }
                }

                let new_phase = detector.state().phase_code();
                let prev_phase = state.status_phase.swap(new_phase, Ordering::Relaxed);
                if prev_phase != new_phase {
                    state.request_repaint();
                }

                // 5. Adaptive loop pacing
                if detector.state().is_timing_critical() {
                    thread::sleep(Duration::from_millis(1));
                } else if actively_watching {
                    if !capturer.using_dxgi() {
                        thread::sleep(Duration::from_millis(8));
                    }
                } else {
                    thread::sleep(Duration::from_millis(50));
                }
            }

            // Explicit cleanup on exit (also enforced by RAII Drop guards).
            held_key.release();
            timer_guard.set_active(false);
        })
        .expect("failed to spawn detector thread")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn armed_cfg() -> DetectorConfigSnapshot {
        DetectorConfigSnapshot {
            armed: true,
            require_ffx_focus: true,
            ffx_focused: true,
            reaction_delay_ms: 25,
            key_hold_ms: 50,
            refractory_ms: 150,
            flash_threshold: 0.80,
        }
    }

    fn dark_frame() -> GridMetrics {
        GridMetrics {
            mean_y: 0.20,
            bright_fraction: 0.0,
        }
    }

    fn flash_frame() -> GridMetrics {
        GridMetrics {
            mean_y: 0.92,
            bright_fraction: 0.95,
        }
    }

    #[test]
    fn local_bright_patches_during_camera_panning_produce_zero_triggers() {
        let mut det = FlashDetector::new();
        let cfg = armed_cfg();
        let t0 = Instant::now();

        // Enter ArmedWatching and establish dark baseline
        det.step(t0, &cfg, Some(dark_frame()));
        det.step(t0 + Duration::from_millis(8), &cfg, Some(dark_frame()));
        assert_eq!(det.state(), DetectorState::ArmedWatching);

        // Local bright patch covering only 20% of grid (bright_fraction = 0.20 < 0.75)
        let local_patch = GridMetrics {
            mean_y: 0.60,
            bright_fraction: 0.20,
        };
        for i in 1..=20 {
            let action = det.step(
                t0 + Duration::from_millis(8 * (i + 1)),
                &cfg,
                Some(local_patch),
            );
            assert_eq!(action, DetectorAction::None);
            assert_eq!(det.state(), DetectorState::ArmedWatching);
        }
    }

    #[test]
    fn lingering_200ms_flash_produces_exactly_one_trigger_until_dark_return() {
        let mut det = FlashDetector::new();
        let cfg = armed_cfg();
        let t0 = Instant::now();

        det.step(t0, &cfg, Some(dark_frame()));
        det.step(t0 + Duration::from_millis(8), &cfg, Some(dark_frame()));

        let mut key_downs = 0;
        let mut key_ups = 0;

        // Flash starts at t_flash = t0 + 16ms and stays bright for 200ms (> 150ms refractory!)
        let t_flash = t0 + Duration::from_millis(16);
        for ms in (0..=200).step_by(5) {
            let now = t_flash + Duration::from_millis(ms);
            match det.step(now, &cfg, Some(flash_frame())) {
                DetectorAction::KeyDown => key_downs += 1,
                DetectorAction::KeyUpAndCount => key_ups += 1,
                DetectorAction::KeyUpAbort => panic!("unexpected abort"),
                DetectorAction::None => {}
            }
        }

        assert_eq!(key_downs, 1);
        assert_eq!(key_ups, 1);
        // Still held in CooldownWaitDark because mean_y (0.92) > T_rearm (0.45)!
        assert!(matches!(
            det.state(),
            DetectorState::CooldownWaitDark { .. }
        ));

        // Once dark returns, immediately re-arms because refractory (150ms) already elapsed.
        det.step(
            t_flash + Duration::from_millis(210),
            &cfg,
            Some(dark_frame()),
        );
        assert_eq!(det.state(), DetectorState::ArmedWatching);
    }

    #[test]
    fn simulated_4x_turbo_north_crater_double_strike_produces_two_triggers() {
        let mut det = FlashDetector::new();
        let cfg = armed_cfg();
        let t0 = Instant::now();

        // Establish dark baseline
        det.step(t0, &cfg, Some(dark_frame()));
        det.step(t0 + Duration::from_millis(8), &cfg, Some(dark_frame()));

        let t_strike1 = t0 + Duration::from_millis(16);
        let mut key_downs = 0;
        let mut dodges_counted = 0;

        // Tick at 1 ms resolution through Strike 1 (0..60ms bright, 60..200ms dark)
        // and Strike 2 (200..260ms bright, 260..320ms dark)
        for ms in 0..=320 {
            let now = t_strike1 + Duration::from_millis(ms);
            let frame = if ms < 60 || (200..260).contains(&ms) {
                flash_frame()
            } else {
                dark_frame()
            };
            match det.step(now, &cfg, Some(frame)) {
                DetectorAction::KeyDown => key_downs += 1,
                DetectorAction::KeyUpAndCount => dodges_counted += 1,
                DetectorAction::KeyUpAbort => panic!("unexpected abort"),
                DetectorAction::None => {}
            }
        }

        assert_eq!(
            key_downs, 2,
            "must trigger on both 4x double-strike flashes"
        );
        assert_eq!(dodges_counted, 2, "must complete and count both 4x dodges");
    }

    #[test]
    fn lowered_60_percent_threshold_derives_t_rearm_040_and_never_deadlocks() {
        let th = derive_thresholds(0.60);
        assert!((th.t_high - 0.60).abs() < 1e-6);
        assert!((th.t_rearm - 0.40).abs() < 1e-6);
        assert!((th.t_base_max - 0.45).abs() < 1e-6);
        assert!(th.t_rearm < th.t_high);

        let mut det = FlashDetector::new();
        let cfg = DetectorConfigSnapshot {
            flash_threshold: 0.60,
            ..armed_cfg()
        };
        let t0 = Instant::now();
        det.step(t0, &cfg, Some(dark_frame()));
        det.step(t0 + Duration::from_millis(8), &cfg, Some(dark_frame()));

        // Trigger flash and complete dodge
        let t_flash = t0 + Duration::from_millis(16);
        det.step(t_flash, &cfg, Some(flash_frame()));
        assert_eq!(
            det.step(t_flash + Duration::from_millis(25), &cfg, None),
            DetectorAction::KeyDown
        );
        assert_eq!(
            det.step(t_flash + Duration::from_millis(75), &cfg, None),
            DetectorAction::KeyUpAndCount
        );
        assert!(matches!(
            det.state(),
            DetectorState::CooldownWaitDark { .. }
        ));

        // Frame at 0.42 (> 0.40) keeps it in cooldown; frame at 0.38 (<= 0.40) clears cleanly!
        det.step(
            t_flash + Duration::from_millis(160),
            &cfg,
            Some(GridMetrics {
                mean_y: 0.42,
                bright_fraction: 0.0,
            }),
        );
        assert!(matches!(
            det.state(),
            DetectorState::CooldownWaitDark { .. }
        ));

        det.step(
            t_flash + Duration::from_millis(168),
            &cfg,
            Some(GridMetrics {
                mean_y: 0.38,
                bright_fraction: 0.0,
            }),
        );
        assert_eq!(det.state(), DetectorState::ArmedWatching);
    }

    #[test]
    fn mid_reaction_delay_focus_loss_aborts_without_keydown() {
        let mut det = FlashDetector::new();
        let cfg = armed_cfg();
        let t0 = Instant::now();
        det.step(t0, &cfg, Some(dark_frame()));
        det.step(t0 + Duration::from_millis(8), &cfg, Some(dark_frame()));

        let t_flash = t0 + Duration::from_millis(16);
        assert_eq!(
            det.step(t_flash, &cfg, Some(flash_frame())),
            DetectorAction::None
        );
        assert!(matches!(det.state(), DetectorState::ReactionDelay { .. }));

        // User Alt-Tabs at +10 ms (before 25 ms ReactionDelay completes)
        let unfocused = DetectorConfigSnapshot {
            ffx_focused: false,
            ..cfg
        };
        assert_eq!(
            det.step(t_flash + Duration::from_millis(10), &unfocused, None),
            DetectorAction::None
        );
        assert_eq!(det.state(), DetectorState::StandbyUnfocused);

        // Even past 25 ms, no KeyDown is ever emitted
        assert_eq!(
            det.step(t_flash + Duration::from_millis(30), &unfocused, None),
            DetectorAction::None
        );
    }

    #[test]
    fn mid_pressing_key_pause_or_focus_loss_emits_immediate_keyup_abort() {
        for pause_instead_of_focus_loss in [true, false] {
            let mut det = FlashDetector::new();
            let cfg = armed_cfg();
            let t0 = Instant::now();
            det.step(t0, &cfg, Some(dark_frame()));
            det.step(t0 + Duration::from_millis(8), &cfg, Some(dark_frame()));

            let t_flash = t0 + Duration::from_millis(16);
            det.step(t_flash, &cfg, Some(flash_frame()));
            assert_eq!(
                det.step(t_flash + Duration::from_millis(25), &cfg, None),
                DetectorAction::KeyDown
            );
            assert!(matches!(det.state(), DetectorState::PressingKey { .. }));

            let interrupted_cfg = if pause_instead_of_focus_loss {
                DetectorConfigSnapshot {
                    armed: false,
                    ..cfg
                }
            } else {
                DetectorConfigSnapshot {
                    ffx_focused: false,
                    ..cfg
                }
            };

            let action = det.step(t_flash + Duration::from_millis(40), &interrupted_cfg, None);
            assert_eq!(action, DetectorAction::KeyUpAbort);
            assert_eq!(
                det.state(),
                if pause_instead_of_focus_loss {
                    DetectorState::Paused
                } else {
                    DetectorState::StandbyUnfocused
                }
            );
        }
    }
}
