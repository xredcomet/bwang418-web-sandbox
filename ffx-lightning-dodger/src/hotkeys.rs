#![cfg_attr(not(windows), allow(dead_code))]

use crate::audio::AudioEvent;
use crate::config::VK_ESCAPE;
use crate::state::{AppState, REBIND_NONE};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc::SyncSender;

/// Logical action decided by the pure-Rust low-level keyboard rule engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyAction {
    None,
    ToggleArmed,
    ResetCounter,
    ClashReset,
    CapturedRebind(u16),
    CancelRebind,
}

/// Decision returned to the `WH_KEYBOARD_LL` callback: whether to swallow (`LRESULT(1)`)
/// and what action to dispatch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyDecision {
    pub swallow: bool,
    pub action: KeyAction,
}

impl KeyDecision {
    pub const PASS: Self = Self {
        swallow: false,
        action: KeyAction::None,
    };
}

/// Snapshot of runtime flags needed to evaluate a low-level keyboard event.
#[derive(Debug, Clone, Copy)]
pub struct KeyHookContext {
    pub start_pause_vk: u16,
    pub reset_vk: u16,
    pub dodge_vk: u16,
    pub armed: bool,
    pub require_ffx_focus: bool,
    pub ffx_focused: bool,
    pub self_focused: bool,
    pub clash_reset_enabled: bool,
    pub rebind_active: bool,
}

impl KeyHookContext {
    pub fn from_state(state: &AppState) -> Self {
        Self {
            start_pause_vk: state.start_pause_vk.load(Ordering::Relaxed),
            reset_vk: state.reset_vk.load(Ordering::Relaxed),
            dodge_vk: state.dodge_vk.load(Ordering::Relaxed),
            armed: state.armed.load(Ordering::Relaxed),
            require_ffx_focus: state.require_ffx_focus.load(Ordering::Relaxed),
            ffx_focused: state.ffx_focused.load(Ordering::Relaxed),
            self_focused: state.self_focused.load(Ordering::Relaxed),
            clash_reset_enabled: state.clash_reset.load(Ordering::Relaxed),
            rebind_active: state.rebind_slot.load(Ordering::Relaxed) != REBIND_NONE,
        }
    }
}

/// Single keyboard transition observed by `WH_KEYBOARD_LL`.
#[derive(Debug, Clone, Copy)]
pub struct KeyEventInput {
    pub vk: u16,
    pub is_down: bool,
    pub injected: bool,
}

/// Pure-Rust rule engine implementing debounced key-repeat filtering, rebind capture,
/// context-aware hotkey swallowing, and non-injected physical Confirm clash detection.
#[derive(Default)]
pub struct KeyRuleEngine {
    held_vks: [u64; 4],
    swallowed_vks: [u64; 4],
}

impl KeyRuleEngine {
    pub fn new() -> Self {
        Self::default()
    }

    fn get_bit(table: &[u64; 4], vk: u16) -> bool {
        if vk >= 256 {
            return false;
        }
        let word = (vk / 64) as usize;
        let bit = vk % 64;
        (table[word] & (1u64 << bit)) != 0
    }

    fn set_bit(table: &mut [u64; 4], vk: u16, val: bool) {
        if vk >= 256 {
            return;
        }
        let word = (vk / 64) as usize;
        let bit = vk % 64;
        if val {
            table[word] |= 1u64 << bit;
        } else {
            table[word] &= !(1u64 << bit);
        }
    }

    pub fn evaluate(&mut self, event: KeyEventInput, ctx: &KeyHookContext) -> KeyDecision {
        // Synthetic `SendInput` events (`LLKHF_INJECTED`) never trigger hotkeys or clash resets.
        if event.injected {
            return KeyDecision::PASS;
        }

        if !event.is_down {
            Self::set_bit(&mut self.held_vks, event.vk, false);
            let was_swallowed = Self::get_bit(&self.swallowed_vks, event.vk);
            Self::set_bit(&mut self.swallowed_vks, event.vk, false);
            return KeyDecision {
                swallow: was_swallowed,
                action: KeyAction::None,
            };
        }

        // Key-down event: suppress OS auto-repeat while maintaining swallow consistency.
        let was_down = Self::get_bit(&self.held_vks, event.vk);
        Self::set_bit(&mut self.held_vks, event.vk, true);
        if was_down {
            return KeyDecision {
                swallow: Self::get_bit(&self.swallowed_vks, event.vk),
                action: KeyAction::None,
            };
        }

        // Priority 1: Active UI key rebind capture (`Esc` cancels, any other key captured).
        if ctx.rebind_active {
            Self::set_bit(&mut self.swallowed_vks, event.vk, true);
            if event.vk == VK_ESCAPE {
                return KeyDecision {
                    swallow: true,
                    action: KeyAction::CancelRebind,
                };
            }
            if event.vk != 0 {
                return KeyDecision {
                    swallow: true,
                    action: KeyAction::CapturedRebind(event.vk),
                };
            }
            return KeyDecision {
                swallow: true,
                action: KeyAction::None,
            };
        }

        // Priority 2: Context-aware global hotkeys (`[` / `]`).
        let hotkeys_active =
            ctx.ffx_focused || ctx.self_focused || ctx.armed || !ctx.require_ffx_focus;
        if hotkeys_active {
            if event.vk == ctx.start_pause_vk {
                Self::set_bit(&mut self.swallowed_vks, event.vk, true);
                return KeyDecision {
                    swallow: true,
                    action: KeyAction::ToggleArmed,
                };
            }
            if event.vk == ctx.reset_vk {
                Self::set_bit(&mut self.swallowed_vks, event.vk, true);
                return KeyDecision {
                    swallow: true,
                    action: KeyAction::ResetCounter,
                };
            }
        }

        // Priority 3: Physical Confirm (`dodge_vk`) rising-edge clash reset while Armed & watching.
        let actively_watching = ctx.armed && (ctx.ffx_focused || !ctx.require_ffx_focus);
        if actively_watching && ctx.clash_reset_enabled && event.vk == ctx.dodge_vk {
            return KeyDecision {
                swallow: false,
                action: KeyAction::ClashReset,
            };
        }

        KeyDecision::PASS
    }
}

/// Applies a `KeyAction` to shared `AppState` and non-blocking `AudioEvent` channel.
pub fn dispatch_key_action(action: KeyAction, state: &AppState, audio_tx: &SyncSender<AudioEvent>) {
    match action {
        KeyAction::None => {}
        KeyAction::ToggleArmed => {
            state.toggle_armed(audio_tx);
        }
        KeyAction::ResetCounter => {
            state.reset_counter();
        }
        KeyAction::ClashReset => {
            state.trigger_clash_reset(audio_tx);
        }
        KeyAction::CapturedRebind(vk) => {
            state.captured_rebind_vk.store(vk, Ordering::Release);
            state.request_repaint();
        }
        KeyAction::CancelRebind => {
            state.rebind_cancelled.store(true, Ordering::Release);
            state.rebind_slot.store(REBIND_NONE, Ordering::Release);
            state.request_repaint();
        }
    }
}

// ============================================================================
// Platform Thread 2: Dedicated WH_KEYBOARD_LL + GetMessageW Pump
// ============================================================================

#[cfg(windows)]
mod platform {
    use super::*;
    use std::cell::RefCell;
    use std::sync::atomic::AtomicU32;
    use std::thread::{self, JoinHandle};
    use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, DispatchMessageW, GetMessageW, KBDLLHOOKSTRUCT, LLKHF_INJECTED, MSG,
        PostThreadMessageW, SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx,
        WH_KEYBOARD_LL, WM_KEYDOWN, WM_KEYUP, WM_QUIT, WM_SYSKEYDOWN, WM_SYSKEYUP,
    };

    struct HookThreadLocal {
        state: Arc<AppState>,
        audio_tx: SyncSender<AudioEvent>,
        engine: KeyRuleEngine,
    }

    thread_local! {
        static HOOK_CTX: RefCell<Option<HookThreadLocal>> = const { RefCell::new(None) };
    }

    unsafe extern "system" fn ll_keyboard_proc(
        code: i32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if code >= 0 && lparam.0 != 0 {
            let msg = wparam.0 as u32;
            let is_down = matches!(msg, WM_KEYDOWN | WM_SYSKEYDOWN);
            let is_up = matches!(msg, WM_KEYUP | WM_SYSKEYUP);

            if is_down || is_up {
                let kb = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
                let event = KeyEventInput {
                    vk: kb.vkCode as u16,
                    is_down,
                    injected: (kb.flags.0 & LLKHF_INJECTED.0) != 0,
                };

                let decision = HOOK_CTX.with(|cell| {
                    let mut borrow = cell.borrow_mut();
                    let Some(ctx_local) = borrow.as_mut() else {
                        return KeyDecision::PASS;
                    };
                    let hook_ctx = KeyHookContext::from_state(&ctx_local.state);
                    let decision = ctx_local.engine.evaluate(event, &hook_ctx);
                    dispatch_key_action(decision.action, &ctx_local.state, &ctx_local.audio_tx);
                    decision
                });

                if decision.swallow {
                    return LRESULT(1);
                }
            }
        }

        unsafe { CallNextHookEx(None, code, wparam, lparam) }
    }

    pub struct HotkeyThreadHandle {
        thread_id: Arc<AtomicU32>,
        join_handle: Option<JoinHandle<()>>,
    }

    impl HotkeyThreadHandle {
        pub fn shutdown(mut self) {
            let tid = self.thread_id.load(Ordering::Acquire);
            if tid != 0 {
                unsafe {
                    let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
                }
            }
            if let Some(handle) = self.join_handle.take() {
                let _ = handle.join();
            }
        }
    }

    pub fn spawn_hotkey_thread(
        state: Arc<AppState>,
        audio_tx: SyncSender<AudioEvent>,
    ) -> HotkeyThreadHandle {
        let thread_id = Arc::new(AtomicU32::new(0));
        let tid_clone = Arc::clone(&thread_id);

        let join_handle = thread::Builder::new()
            .name("ffx-hotkeys".into())
            .spawn(move || unsafe {
                let tid = GetCurrentThreadId();
                tid_clone.store(tid, Ordering::Release);

                HOOK_CTX.with(|cell| {
                    *cell.borrow_mut() = Some(HookThreadLocal {
                        state: Arc::clone(&state),
                        audio_tx,
                        engine: KeyRuleEngine::new(),
                    });
                });

                let hook = SetWindowsHookExW(WH_KEYBOARD_LL, Some(ll_keyboard_proc), None, 0);
                if let Ok(hhook) = hook {
                    let mut msg = MSG::default();
                    while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                    let _ = UnhookWindowsHookEx(hhook);
                }

                HOOK_CTX.with(|cell| {
                    *cell.borrow_mut() = None;
                });
            })
            .expect("failed to spawn hotkey thread");

        HotkeyThreadHandle {
            thread_id,
            join_handle: Some(join_handle),
        }
    }
}

#[cfg(not(windows))]
mod platform {
    use super::*;

    pub struct HotkeyThreadHandle;

    impl HotkeyThreadHandle {
        pub fn shutdown(self) {}
    }

    pub fn spawn_hotkey_thread(
        _state: Arc<AppState>,
        _audio_tx: SyncSender<AudioEvent>,
    ) -> HotkeyThreadHandle {
        HotkeyThreadHandle
    }
}

pub use platform::{HotkeyThreadHandle, spawn_hotkey_thread};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{VK_C, VK_OEM_4, VK_OEM_6};

    fn base_ctx() -> KeyHookContext {
        KeyHookContext {
            start_pause_vk: VK_OEM_4,
            reset_vk: VK_OEM_6,
            dodge_vk: VK_C,
            armed: false,
            require_ffx_focus: true,
            ffx_focused: false,
            self_focused: false,
            clash_reset_enabled: true,
            rebind_active: false,
        }
    }

    #[test]
    fn context_aware_hotkey_swallow_and_passthrough_rules() {
        let mut eng = KeyRuleEngine::new();

        // 1. Paused on Notepad with Focus Guard ON -> PassThrough (does not hijack '[' / ']'!)
        let ctx_idle_other = base_ctx();
        let d = eng.evaluate(
            KeyEventInput {
                vk: VK_OEM_4,
                is_down: true,
                injected: false,
            },
            &ctx_idle_other,
        );
        assert_eq!(d, KeyDecision::PASS);
        eng.evaluate(
            KeyEventInput {
                vk: VK_OEM_4,
                is_down: false,
                injected: false,
            },
            &ctx_idle_other,
        );

        // 2. FFX focused -> Swallowed & ToggleArmed
        let ctx_ffx = KeyHookContext {
            ffx_focused: true,
            ..base_ctx()
        };
        let d = eng.evaluate(
            KeyEventInput {
                vk: VK_OEM_4,
                is_down: true,
                injected: false,
            },
            &ctx_ffx,
        );
        assert_eq!(
            d,
            KeyDecision {
                swallow: true,
                action: KeyAction::ToggleArmed
            }
        );

        // Key-repeat while held: swallowed, no duplicate toggle
        let repeat = eng.evaluate(
            KeyEventInput {
                vk: VK_OEM_4,
                is_down: true,
                injected: false,
            },
            &ctx_ffx,
        );
        assert_eq!(
            repeat,
            KeyDecision {
                swallow: true,
                action: KeyAction::None
            }
        );
        // Key-up of swallowed key is also swallowed cleanly
        let up = eng.evaluate(
            KeyEventInput {
                vk: VK_OEM_4,
                is_down: false,
                injected: false,
            },
            &ctx_ffx,
        );
        assert_eq!(
            up,
            KeyDecision {
                swallow: true,
                action: KeyAction::None
            }
        );

        // 3. Utility self_focused -> Swallowed & ResetCounter
        let ctx_self = KeyHookContext {
            self_focused: true,
            ..base_ctx()
        };
        assert_eq!(
            eng.evaluate(
                KeyEventInput {
                    vk: VK_OEM_6,
                    is_down: true,
                    injected: false,
                },
                &ctx_self
            ),
            KeyDecision {
                swallow: true,
                action: KeyAction::ResetCounter
            }
        );
        eng.evaluate(
            KeyEventInput {
                vk: VK_OEM_6,
                is_down: false,
                injected: false,
            },
            &ctx_self,
        );

        // 4. Armed on another window (emergency pause) -> Swallowed & ToggleArmed
        let ctx_armed_other = KeyHookContext {
            armed: true,
            ..base_ctx()
        };
        assert_eq!(
            eng.evaluate(
                KeyEventInput {
                    vk: VK_OEM_4,
                    is_down: true,
                    injected: false,
                },
                &ctx_armed_other
            ),
            KeyDecision {
                swallow: true,
                action: KeyAction::ToggleArmed
            }
        );
        eng.evaluate(
            KeyEventInput {
                vk: VK_OEM_4,
                is_down: false,
                injected: false,
            },
            &ctx_armed_other,
        );

        // 5. Focus Guard OFF (dry-run) -> Swallowed even when paused on Notepad
        let ctx_guard_off = KeyHookContext {
            require_ffx_focus: false,
            ..base_ctx()
        };
        assert_eq!(
            eng.evaluate(
                KeyEventInput {
                    vk: VK_OEM_4,
                    is_down: true,
                    injected: false,
                },
                &ctx_guard_off
            ),
            KeyDecision {
                swallow: true,
                action: KeyAction::ToggleArmed
            }
        );
    }

    #[test]
    fn injected_dodge_ignored_and_physical_confirm_clashes_only_when_actively_watching() {
        let mut eng = KeyRuleEngine::new();
        let ctx_watching = KeyHookContext {
            armed: true,
            ffx_focused: true,
            ..base_ctx()
        };

        // Synthetic LLMHF_INJECTED 'C' press from SendInput -> ignored!
        assert_eq!(
            eng.evaluate(
                KeyEventInput {
                    vk: VK_C,
                    is_down: true,
                    injected: true,
                },
                &ctx_watching
            ),
            KeyDecision::PASS
        );

        // Physical 'C' press while Armed & watching -> ClashReset (not swallowed)
        assert_eq!(
            eng.evaluate(
                KeyEventInput {
                    vk: VK_C,
                    is_down: true,
                    injected: false,
                },
                &ctx_watching
            ),
            KeyDecision {
                swallow: false,
                action: KeyAction::ClashReset
            }
        );
        // Key repeat of physical 'C' -> ignored
        assert_eq!(
            eng.evaluate(
                KeyEventInput {
                    vk: VK_C,
                    is_down: true,
                    injected: false,
                },
                &ctx_watching
            ),
            KeyDecision::PASS
        );
        eng.evaluate(
            KeyEventInput {
                vk: VK_C,
                is_down: false,
                injected: false,
            },
            &ctx_watching,
        );

        // StandbyUnfocused (armed, Focus Guard ON, FFX NOT focused) -> NO clash reset
        let ctx_standby = KeyHookContext {
            armed: true,
            ffx_focused: false,
            require_ffx_focus: true,
            ..base_ctx()
        };
        assert_eq!(
            eng.evaluate(
                KeyEventInput {
                    vk: VK_C,
                    is_down: true,
                    injected: false,
                },
                &ctx_standby
            ),
            KeyDecision::PASS
        );
    }

    #[test]
    fn rebind_mode_captures_keys_and_cancels_on_escape() {
        let mut eng = KeyRuleEngine::new();
        let ctx_rebind = KeyHookContext {
            rebind_active: true,
            ..base_ctx()
        };

        assert_eq!(
            eng.evaluate(
                KeyEventInput {
                    vk: VK_ESCAPE,
                    is_down: true,
                    injected: false,
                },
                &ctx_rebind
            ),
            KeyDecision {
                swallow: true,
                action: KeyAction::CancelRebind
            }
        );
        eng.evaluate(
            KeyEventInput {
                vk: VK_ESCAPE,
                is_down: false,
                injected: false,
            },
            &ctx_rebind,
        );

        assert_eq!(
            eng.evaluate(
                KeyEventInput {
                    vk: 0x75, // F6
                    is_down: true,
                    injected: false,
                },
                &ctx_rebind
            ),
            KeyDecision {
                swallow: true,
                action: KeyAction::CapturedRebind(0x75)
            }
        );
    }
}
