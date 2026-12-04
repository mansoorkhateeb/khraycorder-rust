//! Global pause/resume hotkey (Ctrl+Alt+P). A thread registers it and sleeps
//! in `GetMessageW`: no CPU while waiting. Milestone 6 makes it configurable.

use std::sync::mpsc;
use std::sync::Arc;
use std::thread::{self, JoinHandle};

use tracing::{info, warn};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, UnregisterHotKey, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetMessageW, PeekMessageW, PostThreadMessageW, MSG, PM_NOREMOVE, WM_HOTKEY, WM_QUIT,
};

use crate::pause::PauseClock;

pub const PAUSE_KEY_NAME: &str = "Ctrl+Alt+P";
const PAUSE_ID: i32 = 1;
const VK_P: u32 = b'P' as u32;

pub struct HotkeyThread {
    thread: Option<JoinHandle<()>>,
    thread_id: u32,
}

impl HotkeyThread {
    /// Starts the thread. Failing to register the key (another app owns it)
    /// is logged, not fatal: recording works without pause.
    pub fn spawn(pause: Arc<PauseClock>) -> std::io::Result<Self> {
        let (tx, rx) = mpsc::channel();
        let thread = thread::Builder::new()
            .name("hotkey".into())
            .spawn(move || run(&pause, &tx))?;
        let thread_id = rx.recv().unwrap_or(0);
        Ok(Self {
            thread: Some(thread),
            thread_id,
        })
    }
}

impl Drop for HotkeyThread {
    fn drop(&mut self) {
        if self.thread_id != 0 {
            // SAFETY: plain message post to a thread id; fails harmlessly if
            // the thread has already exited.
            let _ = unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) };
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn run(pause: &PauseClock, ready: &mpsc::Sender<u32>) {
    let mut msg = MSG::default();
    // SAFETY: out-pointer valid for the call. Forces this thread's message
    // queue to exist before its id is published, so WM_QUIT can't be lost.
    let _ = unsafe { PeekMessageW(&mut msg, HWND::default(), 0, 0, PM_NOREMOVE) };
    // SAFETY: no preconditions.
    let thread_id = unsafe { GetCurrentThreadId() };

    // SAFETY: a null window binds the hotkey to this thread's queue.
    let registered = unsafe {
        RegisterHotKey(
            HWND::default(),
            PAUSE_ID,
            MOD_CONTROL | MOD_ALT | MOD_NOREPEAT,
            VK_P,
        )
    };
    let _ = ready.send(thread_id);
    match &registered {
        Ok(()) => info!(key = PAUSE_KEY_NAME, "pause/resume hotkey ready"),
        Err(e) => {
            warn!(key = PAUSE_KEY_NAME, error = %e, "pause hotkey unavailable (in use by another app?)")
        }
    }

    loop {
        // SAFETY: out-pointer valid; blocks until a message arrives.
        let r = unsafe { GetMessageW(&mut msg, HWND::default(), 0, 0) };
        // 0 = WM_QUIT, -1 = error: either way stop.
        if r.0 <= 0 {
            break;
        }
        if msg.message == WM_HOTKEY && msg.wParam.0 == PAUSE_ID as usize {
            let now = capture::sys::qpc_now();
            if pause.toggle(now) {
                info!("recording paused");
            } else {
                info!("recording resumed");
            }
        }
    }

    if registered.is_ok() {
        // SAFETY: unregisters the id this thread registered.
        let _ = unsafe { UnregisterHotKey(HWND::default(), PAUSE_ID) };
    }
}
