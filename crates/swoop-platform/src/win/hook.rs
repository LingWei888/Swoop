//! Low-level Windows input hook thread: hardware double-Esc kill switch, user takeover,
//! and non-intrusive pointer lease movement tracking.

#![allow(unsafe_code)]

use crate::pointer_lease::PointerLease;
use crate::win::input::{move_cursor_physical, release_all_modifiers};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use swoop_vision::PhysicalPoint;
use tracing::{info, warn};
use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{VK_ESCAPE, VK_PAUSE};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetMessageW, KBDLLHOOKSTRUCT, LLKHF_INJECTED, LLMHF_INJECTED,
    MSG, MSLLHOOKSTRUCT, PM_NOREMOVE, PeekMessageW, PostThreadMessageW, SetWindowsHookExW,
    TranslateMessage, UnhookWindowsHookEx, WH_KEYBOARD_LL, WH_MOUSE_LL, WM_KEYDOWN, WM_LBUTTONDOWN,
    WM_MBUTTONDOWN, WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_QUIT, WM_RBUTTONDOWN,
    WM_SYSKEYDOWN, WM_XBUTTONDOWN,
};

const DOUBLE_ESC_WINDOW_MS: u64 = 450;

/// Shared state updated directly by the low-level Win32 hook callbacks.
pub struct HookState {
    pub cancelled: AtomicBool,
    pub cancel_notify: Arc<tokio::sync::Notify>,
    pub last_user_input_ms: AtomicU64,
    last_esc_ms: AtomicU64,
    cancel_vk: AtomicU32,
    pub lease: Arc<PointerLease>,
}

impl Default for HookState {
    fn default() -> Self {
        Self {
            cancelled: AtomicBool::new(false),
            cancel_notify: Arc::new(tokio::sync::Notify::new()),
            last_user_input_ms: AtomicU64::new(0),
            last_esc_ms: AtomicU64::new(0),
            cancel_vk: AtomicU32::new(VK_ESCAPE.0 as u32),
            lease: Arc::new(PointerLease::new()),
        }
    }
}

static GLOBAL_HOOK_STATE: OnceLock<Arc<HookState>> = OnceLock::new();

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

unsafe extern "system" fn keyboard_hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0
        && let Some(state) = GLOBAL_HOOK_STATE.get()
    {
        let msg = wparam.0 as u32;
        if msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN {
            // SAFETY: `lparam` points to a valid `KBDLLHOOKSTRUCT` when `code >= 0`.
            let kb = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
            let injected = (kb.flags.0 & LLKHF_INJECTED.0) != 0;
            if !injected {
                let now = now_epoch_ms();
                state.last_user_input_ms.store(now, Ordering::Relaxed);
                state.lease.on_physical_key();
                if kb.vkCode == state.cancel_vk.load(Ordering::Relaxed) {
                    let prev = state.last_esc_ms.swap(now, Ordering::Relaxed);
                    if prev != 0 && now.saturating_sub(prev) <= DOUBLE_ESC_WINDOW_MS {
                        state.cancelled.store(true, Ordering::SeqCst);
                        state.last_esc_ms.store(0, Ordering::Relaxed);
                        state.cancel_notify.notify_waiters();
                        release_all_modifiers();
                        info!("hardware double-Esc kill switch triggered");
                    }
                }
            }
        }
    }
    // SAFETY: Pass event along to the next hook in the chain.
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

/// Change the configured emergency stop key while the global hook is running.
pub fn set_cancel_hotkey(name: &str) {
    let vk = if name.eq_ignore_ascii_case("pause") {
        VK_PAUSE.0 as u32
    } else {
        VK_ESCAPE.0 as u32
    };
    if let Some(state) = GLOBAL_HOOK_STATE.get() {
        state.cancel_vk.store(vk, Ordering::Relaxed);
        state.last_esc_ms.store(0, Ordering::Relaxed);
    }
}

unsafe extern "system" fn mouse_hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0
        && let Some(state) = GLOBAL_HOOK_STATE.get()
    {
        let msg = wparam.0 as u32;
        // SAFETY: `lparam` points to a valid `MSLLHOOKSTRUCT` when `code >= 0`.
        let ms = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
        let injected = (ms.flags & LLMHF_INJECTED) != 0;
        if !injected {
            match msg {
                WM_MOUSEMOVE => {
                    let verdict = state.lease.on_physical_move(PhysicalPoint {
                        x: ms.pt.x,
                        y: ms.pt.y,
                    });
                    if let Some(home) = verdict.warp_to {
                        let _ = move_cursor_physical(home);
                    }
                    if verdict.suppress {
                        return LRESULT(1);
                    }
                }
                WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_MOUSEWHEEL
                | WM_MOUSEHWHEEL | WM_XBUTTONDOWN => {
                    state
                        .last_user_input_ms
                        .store(now_epoch_ms(), Ordering::Relaxed);
                    state.lease.on_physical_click();
                }
                _ => {}
            }
        }
    }
    // SAFETY: Pass event along to the next hook in the chain.
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

/// Owns the dedicated Win32 low-level hook thread and shuts it down cleanly on drop.
pub struct SafetyHookGuard {
    state: Arc<HookState>,
    thread_id: Arc<AtomicU32>,
    handle: Option<JoinHandle<()>>,
}

impl SafetyHookGuard {
    /// Start the dedicated Windows low-level keyboard & mouse hook thread.
    pub fn start() -> Self {
        let state = GLOBAL_HOOK_STATE
            .get_or_init(|| Arc::new(HookState::default()))
            .clone();
        let thread_id = Arc::new(AtomicU32::new(0));
        let tid_clone = thread_id.clone();

        let handle = thread::Builder::new()
            .name("swoop-safety-hook".into())
            .spawn(move || {
                // SAFETY: Forces thread message queue creation via PeekMessageW before publishing
                // thread id, installs low-level hooks, and pumps messages until WM_QUIT.
                unsafe {
                    let mut msg = MSG::default();
                    let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
                    tid_clone.store(GetCurrentThreadId(), Ordering::SeqCst);
                    let kb = SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook_proc), None, 0);
                    let ms = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook_proc), None, 0);

                    if kb.is_err() || ms.is_err() {
                        warn!("failed to install one or more low-level safety hooks");
                    }

                    while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }

                    if let Ok(h) = kb {
                        let _ = UnhookWindowsHookEx(h);
                    }
                    if let Ok(h) = ms {
                        let _ = UnhookWindowsHookEx(h);
                    }
                }
            })
            .ok();

        Self {
            state,
            thread_id,
            handle,
        }
    }

    pub fn lease(&self) -> Arc<PointerLease> {
        self.state.lease.clone()
    }

    pub fn cancelled_flag(&self) -> Arc<HookState> {
        self.state.clone()
    }

    pub fn is_cancelled(&self) -> bool {
        self.state.cancelled.load(Ordering::SeqCst)
    }

    pub fn cancel_notify(&self) -> Arc<tokio::sync::Notify> {
        self.state.cancel_notify.clone()
    }

    pub fn reset_cancel(&self) {
        self.state.cancelled.store(false, Ordering::SeqCst);
    }

    pub fn trigger_cancel(&self) {
        self.state.cancelled.store(true, Ordering::SeqCst);
        self.state.cancel_notify.notify_waiters();
        release_all_modifiers();
    }

    pub fn last_user_input_ms(&self) -> u64 {
        self.state.last_user_input_ms.load(Ordering::Relaxed)
    }

    pub fn is_user_idle(&self, idle_gap: Duration) -> bool {
        self.state.lease.is_user_idle(idle_gap)
    }
}

impl Drop for SafetyHookGuard {
    fn drop(&mut self) {
        for _ in 0..50 {
            let tid = self.thread_id.load(Ordering::SeqCst);
            if tid != 0 {
                // SAFETY: Sends WM_QUIT to our own hook thread to exit its message loop cleanly.
                let ok = unsafe { PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0)) }.is_ok();
                if ok {
                    break;
                }
            }
            thread::sleep(Duration::from_millis(2));
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}
