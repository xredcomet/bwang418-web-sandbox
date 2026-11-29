use crate::audio::AudioEvent;
use crate::config::{KeySlot, UserConfig};
use eframe::egui;
use std::sync::RwLock;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU16, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::SyncSender;
use std::time::Instant;

pub const REBIND_NONE: u8 = 0;
pub const REBIND_START_PAUSE: u8 = 1;
pub const REBIND_RESET: u8 = 2;
pub const REBIND_DODGE: u8 = 3;

pub const PHASE_PAUSED: u8 = 0;
pub const PHASE_STANDBY_UNFOCUSED: u8 = 1;
pub const PHASE_ARMED_WATCHING: u8 = 2;
pub const PHASE_REACTION_DELAY: u8 = 3;
pub const PHASE_PRESSING_KEY: u8 = 4;
pub const PHASE_COOLDOWN_WAIT_DARK: u8 = 5;

pub const CLASH_BANNER_DURATION_MS: u64 = 3_000;
pub const DODGE_PULSE_DURATION_MS: u64 = 250;

pub fn slot_to_rebind_code(slot: KeySlot) -> u8 {
    match slot {
        KeySlot::StartPause => REBIND_START_PAUSE,
        KeySlot::Reset => REBIND_RESET,
        KeySlot::Dodge => REBIND_DODGE,
    }
}

pub fn rebind_code_to_slot(code: u8) -> Option<KeySlot> {
    match code {
        REBIND_START_PAUSE => Some(KeySlot::StartPause),
        REBIND_RESET => Some(KeySlot::Reset),
        REBIND_DODGE => Some(KeySlot::Dodge),
        _ => None,
    }
}

/// Lock-free shared application state accessed by all 4 worker threads.
pub struct AppState {
    pub armed: AtomicBool,
    /// Intentionally transient: always initializes to `true` on launch for safety.
    pub require_ffx_focus: AtomicBool,
    pub dodge_count: AtomicU32,
    pub chime_every_n: AtomicU32,
    pub volume_bits: AtomicU32,
    pub start_pause_vk: AtomicU16,
    pub reset_vk: AtomicU16,
    pub dodge_vk: AtomicU16,
    pub reaction_delay_ms: AtomicU32,
    pub key_hold_ms: AtomicU32,
    pub refractory_ms: AtomicU32,
    pub flash_threshold_bits: AtomicU32,
    pub clash_reset: AtomicBool,

    /// Rebind capture state coordinated between UI thread and Thread 2 (`WH_KEYBOARD_LL`).
    pub rebind_slot: AtomicU8,
    pub captured_rebind_vk: AtomicU16,
    pub rebind_cancelled: AtomicBool,

    /// Live OS / capture telemetry published by Thread 3.
    pub ffx_focused: AtomicBool,
    pub ffx_running: AtomicBool,
    pub self_focused: AtomicBool,
    pub uipi_blocked: AtomicBool,
    pub live_mean_y_bits: AtomicU32,
    pub status_phase: AtomicU8,
    pub clash_banner_until_ms: AtomicU64,
    pub last_dodge_ms: AtomicU64,

    pub shutdown: AtomicBool,

    start_instant: Instant,
    egui_ctx: RwLock<Option<egui::Context>>,
    active_window_label: RwLock<String>,
}

impl AppState {
    pub fn from_config(cfg: &UserConfig) -> Self {
        let cfg = cfg.clone().sanitized();
        Self {
            armed: AtomicBool::new(false),
            require_ffx_focus: AtomicBool::new(true),
            dodge_count: AtomicU32::new(0),
            chime_every_n: AtomicU32::new(cfg.chime_every_n.max(1)),
            volume_bits: AtomicU32::new(cfg.volume.to_bits()),
            start_pause_vk: AtomicU16::new(cfg.start_pause_vk),
            reset_vk: AtomicU16::new(cfg.reset_vk),
            dodge_vk: AtomicU16::new(cfg.dodge_vk),
            reaction_delay_ms: AtomicU32::new(cfg.reaction_delay_ms),
            key_hold_ms: AtomicU32::new(cfg.key_hold_ms),
            refractory_ms: AtomicU32::new(cfg.refractory_ms),
            flash_threshold_bits: AtomicU32::new(cfg.flash_threshold.to_bits()),
            clash_reset: AtomicBool::new(cfg.clash_reset),
            rebind_slot: AtomicU8::new(REBIND_NONE),
            captured_rebind_vk: AtomicU16::new(0),
            rebind_cancelled: AtomicBool::new(false),
            ffx_focused: AtomicBool::new(false),
            ffx_running: AtomicBool::new(false),
            self_focused: AtomicBool::new(false),
            uipi_blocked: AtomicBool::new(false),
            live_mean_y_bits: AtomicU32::new(0.0f32.to_bits()),
            status_phase: AtomicU8::new(PHASE_PAUSED),
            clash_banner_until_ms: AtomicU64::new(0),
            last_dodge_ms: AtomicU64::new(0),
            shutdown: AtomicBool::new(false),
            start_instant: Instant::now(),
            egui_ctx: RwLock::new(None),
            active_window_label: RwLock::new(String::new()),
        }
    }

    pub fn apply_config(&self, cfg: &UserConfig) {
        let cfg = cfg.clone().sanitized();
        self.chime_every_n
            .store(cfg.chime_every_n.max(1), Ordering::Relaxed);
        self.volume_bits
            .store(cfg.volume.to_bits(), Ordering::Relaxed);
        self.start_pause_vk
            .store(cfg.start_pause_vk, Ordering::Relaxed);
        self.reset_vk.store(cfg.reset_vk, Ordering::Relaxed);
        self.dodge_vk.store(cfg.dodge_vk, Ordering::Relaxed);
        self.reaction_delay_ms
            .store(cfg.reaction_delay_ms, Ordering::Relaxed);
        self.key_hold_ms.store(cfg.key_hold_ms, Ordering::Relaxed);
        self.refractory_ms
            .store(cfg.refractory_ms, Ordering::Relaxed);
        self.flash_threshold_bits
            .store(cfg.flash_threshold.to_bits(), Ordering::Relaxed);
        self.clash_reset.store(cfg.clash_reset, Ordering::Relaxed);
    }

    pub fn set_egui_ctx(&self, ctx: egui::Context) {
        if let Ok(mut guard) = self.egui_ctx.write() {
            *guard = Some(ctx);
        }
    }

    pub fn request_repaint(&self) {
        if let Ok(guard) = self.egui_ctx.read()
            && let Some(ctx) = guard.as_ref()
        {
            ctx.request_repaint();
        }
    }

    /// Monotonic milliseconds elapsed since `AppState` creation (1-based so `0` means "never").
    pub fn now_ms(&self) -> u64 {
        self.start_instant.elapsed().as_millis() as u64 + 1
    }

    pub fn volume(&self) -> f32 {
        f32::from_bits(self.volume_bits.load(Ordering::Relaxed)).clamp(0.0, 1.0)
    }

    pub fn flash_threshold(&self) -> f32 {
        f32::from_bits(self.flash_threshold_bits.load(Ordering::Relaxed))
    }

    pub fn live_mean_y(&self) -> f32 {
        f32::from_bits(self.live_mean_y_bits.load(Ordering::Relaxed))
    }

    pub fn set_live_mean_y(&self, value: f32) {
        self.live_mean_y_bits
            .store(value.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    }

    pub fn active_window_label(&self) -> String {
        self.active_window_label
            .read()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }

    /// Updates the active foreground window label only when changed, returning `true` if modified.
    pub fn set_active_window_label(&self, label: &str) -> bool {
        if let Ok(guard) = self.active_window_label.read()
            && guard.as_str() == label
        {
            return false;
        }
        if let Ok(mut guard) = self.active_window_label.write() {
            guard.clear();
            guard.push_str(label);
            return true;
        }
        false
    }

    /// Toggles `armed` while preserving `dodge_count`, enqueuing `Start` or `Stop` audio cue.
    pub fn toggle_armed(&self, audio_tx: &SyncSender<AudioEvent>) -> bool {
        let was_armed = self.armed.fetch_xor(true, Ordering::AcqRel);
        let now_armed = !was_armed;
        let cue = if now_armed {
            AudioEvent::Start
        } else {
            AudioEvent::Stop
        };
        let _ = audio_tx.try_send(cue);
        self.request_repaint();
        now_armed
    }

    /// Explicitly resets `dodge_count` to `0` (works whether Armed or Paused).
    pub fn reset_counter(&self) {
        self.dodge_count.store(0, Ordering::Relaxed);
        self.request_repaint();
    }

    /// Increments `dodge_count` after a completed dodge and triggers `MilestoneFanfare` on every Nth dodge.
    pub fn record_dodge(&self, audio_tx: &SyncSender<AudioEvent>) -> u32 {
        let new_count = self.dodge_count.fetch_add(1, Ordering::Relaxed) + 1;
        self.last_dodge_ms.store(self.now_ms(), Ordering::Relaxed);
        let interval = self.chime_every_n.load(Ordering::Relaxed).max(1);
        if new_count.is_multiple_of(interval) {
            let _ = audio_tx.try_send(AudioEvent::MilestoneFanfare);
        }
        self.request_repaint();
        new_count
    }

    /// Resets `dodge_count` on a manual controller 'A' / physical Confirm clash while Armed & watching.
    /// Plays `ClashReset` only if `previous_count > 0`, and displays a 3-second amber notice.
    pub fn trigger_clash_reset(&self, audio_tx: &SyncSender<AudioEvent>) -> u32 {
        let prev = self.dodge_count.swap(0, Ordering::Relaxed);
        let until = self.now_ms().saturating_add(CLASH_BANNER_DURATION_MS);
        self.clash_banner_until_ms.store(until, Ordering::Relaxed);
        if prev > 0 {
            let _ = audio_tx.try_send(AudioEvent::ClashReset);
        }
        self.request_repaint();
        prev
    }

    pub fn is_clash_banner_active(&self) -> bool {
        let until = self.clash_banner_until_ms.load(Ordering::Relaxed);
        until > 0 && self.now_ms() < until
    }

    pub fn is_dodge_pulse_active(&self) -> bool {
        let last = self.last_dodge_ms.load(Ordering::Relaxed);
        last > 0 && self.now_ms().saturating_sub(last) < DODGE_PULSE_DURATION_MS
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn require_ffx_focus_always_starts_true() {
        let cfg = UserConfig::default();
        let state = AppState::from_config(&cfg);
        assert!(state.require_ffx_focus.load(Ordering::Relaxed));
        assert!(!state.armed.load(Ordering::Relaxed));
        assert_eq!(state.dodge_count.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn toggle_armed_preserves_counter_and_emits_start_stop() {
        let state = AppState::from_config(&UserConfig::default());
        let (tx, rx) = mpsc::sync_channel(16);

        state.dodge_count.store(42, Ordering::Relaxed);
        assert!(state.toggle_armed(&tx));
        assert_eq!(rx.try_recv().unwrap(), AudioEvent::Start);
        assert_eq!(state.dodge_count.load(Ordering::Relaxed), 42);

        assert!(!state.toggle_armed(&tx));
        assert_eq!(rx.try_recv().unwrap(), AudioEvent::Stop);
        assert_eq!(state.dodge_count.load(Ordering::Relaxed), 42);
    }

    #[test]
    fn record_dodge_triggers_fanfare_on_exact_multiples() {
        for interval in [1u32, 21, 205] {
            let cfg = UserConfig {
                chime_every_n: interval,
                ..UserConfig::default()
            };
            let state = AppState::from_config(&cfg);
            let (tx, rx) = mpsc::sync_channel(16);

            let limit = interval * 2;
            let mut fanfare_at = Vec::new();
            for _ in 0..limit {
                let count = state.record_dodge(&tx);
                if let Ok(AudioEvent::MilestoneFanfare) = rx.try_recv() {
                    fanfare_at.push(count);
                }
            }
            if interval == 1 {
                assert_eq!(fanfare_at, vec![1, 2]);
            } else {
                assert_eq!(fanfare_at, vec![interval, interval * 2]);
            }
        }
    }

    #[test]
    fn clash_reset_zeroes_counter_and_only_chimes_when_nonzero() {
        let state = AppState::from_config(&UserConfig::default());
        let (tx, rx) = mpsc::sync_channel(16);

        // When count is 0: banner activates, no ClashReset chime
        assert_eq!(state.trigger_clash_reset(&tx), 0);
        assert!(state.is_clash_banner_active());
        assert!(rx.try_recv().is_err());

        // When count > 0: resets to 0 and emits ClashReset chime
        state.dodge_count.store(17, Ordering::Relaxed);
        assert_eq!(state.trigger_clash_reset(&tx), 17);
        assert_eq!(state.dodge_count.load(Ordering::Relaxed), 0);
        assert_eq!(rx.try_recv().unwrap(), AudioEvent::ClashReset);
    }

    #[test]
    fn active_window_label_tracks_changes() {
        let state = AppState::from_config(&UserConfig::default());
        assert_eq!(state.active_window_label(), "");
        assert!(!state.set_active_window_label(""));
        assert!(state.set_active_window_label("FFX.exe"));
        assert_eq!(state.active_window_label(), "FFX.exe");
        assert!(!state.set_active_window_label("FFX.exe"));
        assert!(state.set_active_window_label("notepad.exe"));
        assert_eq!(state.active_window_label(), "notepad.exe");
    }
}
