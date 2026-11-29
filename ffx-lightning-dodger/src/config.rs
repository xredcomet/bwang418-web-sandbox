use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

pub const VK_ESCAPE: u16 = 0x1B;
pub const VK_C: u16 = 0x43;
pub const VK_OEM_4: u16 = 0xDB; // '['
pub const VK_OEM_6: u16 = 0xDD; // ']'

pub const DEFAULT_CHIME_EVERY_N: u32 = 205;
pub const DEFAULT_VOLUME: f32 = 0.65;
pub const DEFAULT_REACTION_DELAY_MS: u32 = 25;
pub const DEFAULT_KEY_HOLD_MS: u32 = 70;
pub const DEFAULT_REFRACTORY_MS: u32 = 150;
pub const DEFAULT_FLASH_THRESHOLD: f32 = 0.80;

pub const MIN_REACTION_DELAY_MS: u32 = 0;
pub const MAX_REACTION_DELAY_MS: u32 = 200;
pub const MIN_KEY_HOLD_MS: u32 = 35;
pub const MAX_KEY_HOLD_MS: u32 = 200;
pub const MIN_REFRACTORY_MS: u32 = 80;
pub const MAX_REFRACTORY_MS: u32 = 1000;
pub const MIN_FLASH_THRESHOLD: f32 = 0.60;
pub const MAX_FLASH_THRESHOLD: f32 = 0.95;

/// Wrapper around a Win32 Virtual-Key code (`u16`) with human-readable formatting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct KeyBinding(pub u16);

impl KeyBinding {
    pub const fn new(vk: u16) -> Self {
        Self(vk)
    }

    pub fn label(self) -> String {
        vk_label(self.0)
    }
}

/// Logical keybinding slots that must never collide with one another.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeySlot {
    StartPause,
    Reset,
    Dodge,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RebindError {
    InvalidKey,
    DuplicateKey(KeySlot),
}

/// Persisted user configuration stored at `%APPDATA%\ffx-lightning-dodger\config.json`.
///
/// Note: `require_ffx_focus` is intentionally excluded so it always resets to `true` on launch.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct UserConfig {
    pub chime_every_n: u32,
    pub volume: f32,
    pub start_pause_vk: u16,
    pub reset_vk: u16,
    pub dodge_vk: u16,
    pub reaction_delay_ms: u32,
    pub key_hold_ms: u32,
    pub refractory_ms: u32,
    pub flash_threshold: f32,
    pub clash_reset: bool,
    pub always_on_top: bool,
}

impl Default for UserConfig {
    fn default() -> Self {
        Self {
            chime_every_n: DEFAULT_CHIME_EVERY_N,
            volume: DEFAULT_VOLUME,
            start_pause_vk: VK_OEM_4,
            reset_vk: VK_OEM_6,
            dodge_vk: VK_C,
            reaction_delay_ms: DEFAULT_REACTION_DELAY_MS,
            key_hold_ms: DEFAULT_KEY_HOLD_MS,
            refractory_ms: DEFAULT_REFRACTORY_MS,
            flash_threshold: DEFAULT_FLASH_THRESHOLD,
            clash_reset: true,
            always_on_top: false,
        }
    }
}

impl UserConfig {
    /// Returns true if any two of `start_pause_vk`, `reset_vk`, and `dodge_vk` share a VK code.
    pub fn has_duplicate_keys(&self) -> bool {
        self.start_pause_vk == self.reset_vk
            || self.start_pause_vk == self.dodge_vk
            || self.reset_vk == self.dodge_vk
    }

    /// Validates and clamps all fields, falling back to default keybindings on invalid or duplicate VKs.
    pub fn sanitized(mut self) -> Self {
        self.chime_every_n = self.chime_every_n.max(1);
        self.volume = if self.volume.is_finite() {
            self.volume.clamp(0.0, 1.0)
        } else {
            DEFAULT_VOLUME
        };
        self.reaction_delay_ms = self
            .reaction_delay_ms
            .clamp(MIN_REACTION_DELAY_MS, MAX_REACTION_DELAY_MS);
        self.key_hold_ms = self.key_hold_ms.clamp(MIN_KEY_HOLD_MS, MAX_KEY_HOLD_MS);
        self.refractory_ms = self
            .refractory_ms
            .clamp(MIN_REFRACTORY_MS, MAX_REFRACTORY_MS);
        self.flash_threshold = if self.flash_threshold.is_finite() {
            self.flash_threshold
                .clamp(MIN_FLASH_THRESHOLD, MAX_FLASH_THRESHOLD)
        } else {
            DEFAULT_FLASH_THRESHOLD
        };

        let any_invalid = !is_bindable_vk(self.start_pause_vk)
            || !is_bindable_vk(self.reset_vk)
            || !is_bindable_vk(self.dodge_vk);

        if any_invalid || self.has_duplicate_keys() {
            self.start_pause_vk = VK_OEM_4;
            self.reset_vk = VK_OEM_6;
            self.dodge_vk = VK_C;
        }

        self
    }

    /// Attempts to rebind `slot` to `new_vk`, rejecting invalid keys or collisions with other slots.
    pub fn try_rebind(&mut self, slot: KeySlot, new_vk: u16) -> Result<(), RebindError> {
        if !is_bindable_vk(new_vk) {
            return Err(RebindError::InvalidKey);
        }

        let others = match slot {
            KeySlot::StartPause => [
                (KeySlot::Reset, self.reset_vk),
                (KeySlot::Dodge, self.dodge_vk),
            ],
            KeySlot::Reset => [
                (KeySlot::StartPause, self.start_pause_vk),
                (KeySlot::Dodge, self.dodge_vk),
            ],
            KeySlot::Dodge => [
                (KeySlot::StartPause, self.start_pause_vk),
                (KeySlot::Reset, self.reset_vk),
            ],
        };

        for (other_slot, other_vk) in others {
            if other_vk == new_vk {
                return Err(RebindError::DuplicateKey(other_slot));
            }
        }

        match slot {
            KeySlot::StartPause => self.start_pause_vk = new_vk,
            KeySlot::Reset => self.reset_vk = new_vk,
            KeySlot::Dodge => self.dodge_vk = new_vk,
        }

        Ok(())
    }

    pub fn config_path() -> Option<PathBuf> {
        dirs::config_dir().map(|dir| dir.join("ffx-lightning-dodger").join("config.json"))
    }

    pub fn load() -> Self {
        match Self::config_path() {
            Some(path) => Self::load_from_path(&path),
            None => Self::default(),
        }
    }

    pub fn load_from_path(path: &Path) -> Self {
        let Ok(raw) = fs::read_to_string(path) else {
            return Self::default();
        };
        match serde_json::from_str::<UserConfig>(&raw) {
            Ok(cfg) => cfg.sanitized(),
            Err(_) => Self::default(),
        }
    }

    pub fn save(&self) -> io::Result<()> {
        if let Some(path) = Self::config_path() {
            self.save_to_path(&path)?;
        }
        Ok(())
    }

    pub fn save_to_path(&self, path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let sanitized = self.clone().sanitized();
        let json = serde_json::to_string_pretty(&sanitized)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        fs::write(path, json)
    }
}

/// Returns true if a Win32 Virtual-Key code is valid for user rebinding.
pub fn is_bindable_vk(vk: u16) -> bool {
    vk != 0 && vk != VK_ESCAPE && vk <= 0xFE
}

/// Formats a Win32 Virtual-Key code into a concise human-readable label.
pub fn vk_label(vk: u16) -> String {
    match vk {
        0x08 => "Backspace".into(),
        0x09 => "Tab".into(),
        0x0D => "Enter".into(),
        0x10 => "Shift".into(),
        0x11 => "Ctrl".into(),
        0x12 => "Alt".into(),
        0x13 => "Pause".into(),
        0x14 => "CapsLock".into(),
        0x1B => "Esc".into(),
        0x20 => "Space".into(),
        0x21 => "PgUp".into(),
        0x22 => "PgDn".into(),
        0x23 => "End".into(),
        0x24 => "Home".into(),
        0x25 => "Left".into(),
        0x26 => "Up".into(),
        0x27 => "Right".into(),
        0x28 => "Down".into(),
        0x2C => "PrtScr".into(),
        0x2D => "Insert".into(),
        0x2E => "Delete".into(),
        0x30..=0x39 => ((vk as u8) as char).to_string(),
        0x41..=0x5A => ((vk as u8) as char).to_string(),
        0x60..=0x69 => format!("Num {}", vk - 0x60),
        0x6A => "Num *".into(),
        0x6B => "Num +".into(),
        0x6D => "Num -".into(),
        0x6E => "Num .".into(),
        0x6F => "Num /".into(),
        0x70..=0x87 => format!("F{}", vk - 0x6F),
        0x90 => "NumLock".into(),
        0x91 => "ScrollLock".into(),
        0xA0 => "LShift".into(),
        0xA1 => "RShift".into(),
        0xA2 => "LCtrl".into(),
        0xA3 => "RCtrl".into(),
        0xA4 => "LAlt".into(),
        0xA5 => "RAlt".into(),
        0xBA => ";".into(),
        0xBB => "=".into(),
        0xBC => ",".into(),
        0xBD => "-".into(),
        0xBE => ".".into(),
        0xBF => "/".into(),
        0xC0 => "`".into(),
        0xDB => "[".into(),
        0xDC => "\\".into(),
        0xDD => "]".into(),
        0xDE => "'".into(),
        _ => format!("VK 0x{vk:02X}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_temp_path(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir()
            .join(format!("ffx_ld_test_{name}_{nanos}"))
            .join("config.json")
    }

    #[test]
    fn defaults_match_spec() {
        let cfg = UserConfig::default();
        assert_eq!(cfg.chime_every_n, 205);
        assert!((cfg.volume - 0.65).abs() < 1e-6);
        assert_eq!(cfg.start_pause_vk, VK_OEM_4);
        assert_eq!(cfg.reset_vk, VK_OEM_6);
        assert_eq!(cfg.dodge_vk, VK_C);
        assert_eq!(cfg.reaction_delay_ms, 25);
        assert_eq!(cfg.key_hold_ms, 70);
        assert_eq!(cfg.refractory_ms, 150);
        assert!((cfg.flash_threshold - 0.80).abs() < 1e-6);
        assert!(cfg.clash_reset);
        assert!(!cfg.always_on_top);
        assert!(!cfg.has_duplicate_keys());
    }

    #[test]
    fn sanitize_clamps_out_of_range_and_fixes_duplicates() {
        let cfg = UserConfig {
            chime_every_n: 0,
            volume: 2.5,
            start_pause_vk: VK_OEM_4,
            reset_vk: VK_OEM_4, // duplicate!
            dodge_vk: VK_C,
            reaction_delay_ms: 999,
            key_hold_ms: 10,
            refractory_ms: 10,
            flash_threshold: 0.30,
            clash_reset: false,
            always_on_top: true,
        }
        .sanitized();

        assert_eq!(cfg.chime_every_n, 1);
        assert!((cfg.volume - 1.0).abs() < 1e-6);
        assert_eq!(cfg.reaction_delay_ms, MAX_REACTION_DELAY_MS);
        assert_eq!(cfg.key_hold_ms, MIN_KEY_HOLD_MS);
        assert_eq!(cfg.refractory_ms, MIN_REFRACTORY_MS);
        assert!((cfg.flash_threshold - MIN_FLASH_THRESHOLD).abs() < 1e-6);
        // Duplicate keys fell back to defaults
        assert_eq!(cfg.start_pause_vk, VK_OEM_4);
        assert_eq!(cfg.reset_vk, VK_OEM_6);
        assert_eq!(cfg.dodge_vk, VK_C);
    }

    #[test]
    fn sanitize_clamps_upper_flash_threshold_and_handles_nan() {
        let cfg = UserConfig {
            volume: f32::NAN,
            flash_threshold: 1.40,
            ..UserConfig::default()
        }
        .sanitized();
        assert!((cfg.volume - DEFAULT_VOLUME).abs() < 1e-6);
        assert!((cfg.flash_threshold - MAX_FLASH_THRESHOLD).abs() < 1e-6);

        let nan_thresh = UserConfig {
            flash_threshold: f32::NAN,
            ..UserConfig::default()
        }
        .sanitized();
        assert!((nan_thresh.flash_threshold - DEFAULT_FLASH_THRESHOLD).abs() < 1e-6);
    }

    #[test]
    fn try_rebind_rejects_duplicates_and_escape() {
        let mut cfg = UserConfig::default();
        assert_eq!(
            cfg.try_rebind(KeySlot::StartPause, VK_OEM_6),
            Err(RebindError::DuplicateKey(KeySlot::Reset))
        );
        assert_eq!(
            cfg.try_rebind(KeySlot::Reset, VK_C),
            Err(RebindError::DuplicateKey(KeySlot::Dodge))
        );
        assert_eq!(
            cfg.try_rebind(KeySlot::Dodge, VK_ESCAPE),
            Err(RebindError::InvalidKey)
        );
        assert_eq!(
            cfg.try_rebind(KeySlot::Dodge, 0),
            Err(RebindError::InvalidKey)
        );

        // Rebinding to same key succeeds as no-op
        assert_eq!(cfg.try_rebind(KeySlot::StartPause, VK_OEM_4), Ok(()));
        // Rebinding to an unused key succeeds (e.g. F6 = 0x75)
        assert_eq!(cfg.try_rebind(KeySlot::StartPause, 0x75), Ok(()));
        assert_eq!(cfg.start_pause_vk, 0x75);
    }

    #[test]
    fn json_round_trip_and_corrupt_fallback() {
        let path = unique_temp_path("roundtrip");
        let original = UserConfig {
            chime_every_n: 21,
            volume: 0.42,
            start_pause_vk: 0x75, // F6
            reset_vk: 0x76,       // F7
            dodge_vk: 0x0D,       // Enter
            reaction_delay_ms: 30,
            key_hold_ms: 55,
            refractory_ms: 180,
            flash_threshold: 0.72,
            clash_reset: false,
            always_on_top: true,
        };

        original.save_to_path(&path).unwrap();
        let loaded = UserConfig::load_from_path(&path);
        assert_eq!(loaded, original);

        // Corrupt JSON falls back silently to defaults
        fs::write(&path, "{ not valid json").unwrap();
        assert_eq!(UserConfig::load_from_path(&path), UserConfig::default());

        // Missing file falls back silently to defaults
        let _ = fs::remove_dir_all(path.parent().unwrap());
        assert_eq!(UserConfig::load_from_path(&path), UserConfig::default());
    }

    #[test]
    fn vk_labels_cover_common_and_extended_keys() {
        assert_eq!(KeyBinding::new(VK_OEM_4).label(), "[");
        assert_eq!(KeyBinding::new(VK_OEM_6).label(), "]");
        assert_eq!(KeyBinding::new(0x77).label(), "F8");
        assert_eq!(KeyBinding::new(0x78).label(), "F9");
        assert_eq!(KeyBinding::new(0x87).label(), "F24");
        assert_eq!(KeyBinding::new(VK_C).label(), "C");
        assert_eq!(KeyBinding::new(0x35).label(), "5");
        assert_eq!(KeyBinding::new(0x20).label(), "Space");
        assert_eq!(KeyBinding::new(0x0D).label(), "Enter");
        assert_eq!(KeyBinding::new(0x26).label(), "Up");
        assert_eq!(KeyBinding::new(0x60).label(), "Num 0");
        assert_eq!(KeyBinding::new(0xA3).label(), "RCtrl");
    }
}
