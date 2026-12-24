//! Skydive-style dark-glass HUD with a Windows notification-area (tray) icon.
//!
//! Architecture:
//! - [`state`] holds pure data models, status -> tone mapping, and validation.
//! - [`layout`] computes DPI-aware geometry and hit-testing.
//! - [`render`] owns cached GDI objects and paints the double-buffered HUD.
//! - [`tray`] wraps `Shell_NotifyIconW`, ICO parsing, balloons, and menus.
//! - [`window`] owns the window, message pump, child edit controls, and the
//!   single GUI thread.
//!
//! Agent threads never touch GDI or window handles directly; they mutate the
//! shared [`HudState`] and post `WM_APP_UPDATE` to the HUD thread.

pub mod layout;
pub mod render;
pub mod state;
pub mod tray;
mod window;

pub use state::{EndpointConfig, HudState};

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};

use tokio::sync::{mpsc, watch};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_CLOSE};

/// Tracks the currently active HUD exit channel so the global F12 kill-switch
/// hook (which runs on its own thread) can request a graceful shutdown.
static ACTIVE_EXIT_TX: Mutex<Option<(u64, watch::Sender<bool>)>> = Mutex::new(None);
static NEXT_INSTANCE_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Requests graceful shutdown of the active HUD/agent session.
///
/// Safe to call from any thread (including the low-level keyboard hook): it
/// only flips a watch flag. Main/agent loops observe it and unwind normally.
pub fn request_shutdown() {
    let guard = ACTIVE_EXIT_TX
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some((_, tx)) = guard.as_ref() {
        let _ = tx.send(true);
    }
}

/// Returns true once the active HUD session has requested shutdown (tray Exit,
/// F12 kill-switch, or a HUD failure). Long pointer strokes poll this so an
/// in-progress drag/drawing action stops promptly instead of blocking exit.
pub fn shutdown_requested() -> bool {
    let guard = ACTIVE_EXIT_TX
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.as_ref().map(|(_, tx)| *tx.borrow()).unwrap_or(false)
}

/// Locks shared HUD state, recovering from a poisoned mutex instead of
/// panicking the caller (the HUD thread already reports panics to diagnostics).
pub(crate) fn lock_state(state: &Mutex<HudState>) -> MutexGuard<'_, HudState> {
    state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub(crate) fn lock_hwnd(slot: &Mutex<Option<isize>>) -> MutexGuard<'_, Option<isize>> {
    slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub struct HudHandle {
    state: Arc<Mutex<HudState>>,
    hwnd: Arc<Mutex<Option<isize>>>,
    exit_tx: watch::Sender<bool>,
    exit_rx: watch::Receiver<bool>,
    instance_id: u64,
    closed: AtomicBool,
    thread: Arc<Mutex<Option<JoinHandle<()>>>>,
}

impl HudHandle {
    /// Spawns the HUD window thread and returns a handle plus the endpoint
    /// configuration channel populated when the user clicks "Apply & Connect".
    pub fn spawn(
        goal: &str,
        initial_cfg: EndpointConfig,
    ) -> (Self, mpsc::UnboundedReceiver<EndpointConfig>) {
        let (config_tx, config_rx) = mpsc::unbounded_channel();
        let (exit_tx, exit_rx) = watch::channel(false);
        let instance_id = NEXT_INSTANCE_ID.fetch_add(1, std::sync::atomic::Ordering::SeqCst);

        let previous = {
            let mut guard = ACTIVE_EXIT_TX
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.replace((instance_id, exit_tx.clone()))
        };
        if let Some((_, previous_tx)) = previous {
            // A leftover HUD from a previous handle (tests/re-spawn) is asked to
            // close so its tray icon does not linger.
            let _ = previous_tx.send(true);
        }

        let preset_idx = state::preset_index(initial_cfg.is_ws, &initial_cfg.url);
        let state = Arc::new(Mutex::new(HudState {
            status: "LISTENING".to_string(),
            message: goal.to_string(),
            step_info: "F12 to abort".to_string(),
            tick: 0,
            revision: 1,
            expanded: false,
            preset_idx,
            is_ws: initial_cfg.is_ws,
            continuous_stream: initial_cfg.continuous_stream,
            url: initial_cfg.url,
            model: initial_cfg.model,
            api_key: initial_cfg.api_key,
        }));
        let hwnd_store: Arc<Mutex<Option<isize>>> = Arc::new(Mutex::new(None));

        let join = window::spawn_thread(
            Arc::clone(&state),
            config_tx,
            exit_tx.clone(),
            exit_rx.clone(),
            Arc::clone(&hwnd_store),
        );
        let thread = match join {
            Some(handle) => Some(handle),
            None => {
                tracing::error!("Failed to spawn HUD thread");
                crate::diagnostics::append_event("hud_error", "failed to spawn HUD thread");
                let _ = exit_tx.send(true);
                None
            }
        };

        (
            Self {
                state,
                hwnd: hwnd_store,
                exit_tx,
                exit_rx,
                instance_id,
                closed: AtomicBool::new(false),
                thread: Arc::new(Mutex::new(thread)),
            },
            config_rx,
        )
    }

    /// Updates the HUD text and wakes the GUI thread to repaint.
    ///
    /// Safe to call from any thread; never touches GDI directly.
    pub fn update(&self, status: &str, message: &str, step_info: &str) {
        {
            let mut st = lock_state(&self.state);
            st.status = status.to_string();
            st.message = message.to_string();
            st.step_info = step_info.to_string();
            st.revision = st.revision.wrapping_add(1);
        }
        let hwnd = *lock_hwnd(&self.hwnd);
        if let Some(raw) = hwnd {
            unsafe {
                let _ = PostMessageW(
                    HWND(raw as *mut _),
                    window::WM_APP_UPDATE,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
    }

    /// Returns true once graceful shutdown has been requested (tray Exit, F12
    /// kill-switch, or HUD failure/panic).
    pub fn exit_requested(&self) -> bool {
        *self.exit_rx.borrow()
    }

    /// Resolves once graceful shutdown is requested.
    pub async fn wait_for_exit(&self) {
        let mut rx = self.exit_rx.clone();
        if *rx.borrow() {
            return;
        }
        while rx.changed().await.is_ok() {
            if *rx.borrow() {
                return;
            }
        }
    }

    /// Requests shutdown, posts `WM_CLOSE` to the HUD window, and joins the
    /// GUI thread so the tray icon and GDI resources are released before the
    /// process exits.
    pub fn close(&self) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        let _ = self.exit_tx.send(true);
        let raw = *lock_hwnd(&self.hwnd);
        if let Some(raw) = raw {
            unsafe {
                let _ = PostMessageW(HWND(raw as *mut _), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
        }
        if thread::current().name() != Some("commet-hud") {
            let handle = self
                .thread
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take();
            if let Some(handle) = handle {
                if handle.join().is_err() {
                    tracing::error!("HUD thread panicked during shutdown");
                    crate::diagnostics::append_event(
                        "hud_panic",
                        "HUD thread panicked during shutdown",
                    );
                }
            }
        }
        *lock_hwnd(&self.hwnd) = None;
        self.release_global();
        crate::diagnostics::append_event("hud", "closed");
    }
}

impl Drop for HudHandle {
    fn drop(&mut self) {
        // Ensure closing even on early returns. `close` is idempotent because
        // the thread handle is taken once.
        self.close();
    }
}

/// Releases the global exit registration if it belongs to this handle.
/// Called from `close`/`Drop` via `clear_active_exit`.
pub(crate) fn clear_active_exit(instance_id: u64) {
    let mut guard = ACTIVE_EXIT_TX
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if guard.as_ref().map(|(id, _)| *id) == Some(instance_id) {
        *guard = None;
    }
}

/// Frees the global exit registration when the HUD handle is dropped.
impl HudHandle {
    fn release_global(&self) {
        clear_active_exit(self.instance_id);
    }
}
