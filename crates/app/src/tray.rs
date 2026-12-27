//! Tray mode: a notify icon, its menu, and the global hotkeys. The UI thread
//! only waits in `GetMessageW`, so the app uses no CPU while idle. No window
//! is ever shown (a hidden top-level window receives the messages; unlike a
//! message-only window it also gets the "taskbar re-created" broadcast).
//!
//! State lives in a thread-local `RefCell`. Calls that run a nested message
//! loop (the popup menu, `ShellExecuteW`) are made with no borrow held, and
//! borrows use `try_borrow_mut`, so a re-entrant message is skipped rather
//! than panicking (release builds abort on panic).

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use capture::topology::OutputSelector;
use capture::window::WindowInfo;
use capture::{CaptureConfig, WindowCaptureConfig};
use tracing::{info, warn};
use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{
    GetLastError, BOOL, ERROR_ALREADY_EXISTS, HANDLE, HWND, LPARAM, LRESULT, POINT, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    CreateBitmap, CreateDIBSection, DeleteObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
    DIB_RGB_COLORS, HDC,
};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
use windows::Win32::System::Console::{FreeConsole, GetConsoleProcessList};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS, MOD_NOREPEAT,
};
use windows::Win32::UI::Shell::{
    ShellExecuteW, Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP,
    NIIF_INFO, NIIF_WARNING, NIM_ADD, NIM_DELETE, NIM_MODIFY, NIM_SETVERSION, NIN_BALLOONUSERCLICK,
    NIN_SELECT, NOTIFYICONDATAW, NOTIFYICONDATAW_0, NOTIFYICON_VERSION_4,
    NOTIFY_ICON_INFOTIP_FLAGS,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconIndirect, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyIcon,
    DestroyMenu, DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW, GetSystemMetrics,
    LoadImageW, PostMessageW, PostQuitMessage, RegisterClassExW, RegisterWindowMessageW,
    SetForegroundWindow, SetMenuDefaultItem, TrackPopupMenu, TranslateMessage, HICON, HMENU,
    ICONINFO, IMAGE_ICON, LR_SHARED, MENU_ITEM_FLAGS, MF_CHECKED, MF_GRAYED, MF_POPUP,
    MF_SEPARATOR, MF_STRING, MSG, SM_CXSMICON, SW_SHOWNORMAL, TPM_NONOTIFY, TPM_RETURNCMD,
    TPM_RIGHTBUTTON, WINDOW_EX_STYLE, WM_APP, WM_COMMAND, WM_CONTEXTMENU, WM_DESTROY,
    WM_ENDSESSION, WM_HOTKEY, WM_NULL, WM_QUERYENDSESSION, WNDCLASSEXW, WS_OVERLAPPED,
};

use crate::icons::{self, IconKind};
use crate::main_window;
use crate::recorder::{self, Output, Recording, Request, Source};
use encode::ReplayConfig;

const WM_TRAY: u32 = WM_APP + 1;
/// Posted by the capture thread when a recording ends by itself.
const WM_RECORDING_ENDED: u32 = WM_APP + 2;
/// A file (recording or replay) is complete. lParam: `Box<FileEvent>`.
const WM_FILE_DONE: u32 = WM_APP + 3;

const HK_START_STOP: i32 = 1;
const HK_PAUSE: i32 = 2;
const HK_SAVE_REPLAY: i32 = 3;

pub(crate) const CMD_START_STOP: u32 = 1;
pub(crate) const CMD_PAUSE: u32 = 2;
pub(crate) const CMD_SETTINGS: u32 = 3;
pub(crate) const CMD_OPEN_FOLDER: u32 = 4;
const CMD_EXIT: u32 = 5;
pub(crate) const CMD_REPLAY: u32 = 6;
pub(crate) const CMD_SAVE_REPLAY: u32 = 7;
pub(crate) const CMD_CURSOR: u32 = 8;
const CMD_OPEN_WINDOW: u32 = 9;
const CMD_SOURCE_DISPLAY: u32 = 20;
/// `CMD_SOURCE_WINDOW + i`: the i-th window in the "Record" submenu.
const CMD_SOURCE_WINDOW: u32 = 100;
const MAX_MENU_WINDOWS: usize = 30;

const ICON_ID: u32 = 1;

struct Icons {
    idle: HICON,
    replay: HICON,
    recording: HICON,
    paused: HICON,
}

impl Drop for Icons {
    fn drop(&mut self) {
        for h in [self.idle, self.replay, self.recording, self.paused] {
            // SAFETY: icons we created and no longer use.
            let _ = unsafe { DestroyIcon(h) };
        }
    }
}

struct Tray {
    hwnd: HWND,
    cfg: config::Config,
    cfg_path: Option<PathBuf>,
    keys: config::ParsedHotkeys,
    /// Capture + encoder, running while recording or the replay buffer is on.
    session: Option<Recording>,
    replay_on: bool,
    icons: Icons,
    /// Last saved file, for the "saved" notification's click.
    last_saved: Option<PathBuf>,
    taskbar_created: u32,
    /// Windows listed in the "Record" submenu the last time it opened.
    menu_windows: Vec<WindowInfo>,
}

thread_local! {
    static TRAY: RefCell<Option<Tray>> = const { RefCell::new(None) };
}

/// Runs `f` on the tray state, or returns `None` if it is busy (re-entrant
/// message) or gone.
fn with_tray<R>(f: impl FnOnce(&mut Tray) -> R) -> Option<R> {
    TRAY.with(|t| {
        let mut guard = t.try_borrow_mut().ok()?;
        guard.as_mut().map(f)
    })
}

/// If this process alone owns its console (started from Explorer, not a
/// terminal), close that console window.
pub fn detach_console_if_owned() {
    let mut ids = [0u32; 4];
    // SAFETY: valid buffer; returns how many processes share the console.
    let n = unsafe { GetConsoleProcessList(&mut ids) };
    if n == 1 {
        // SAFETY: no preconditions.
        let _ = unsafe { FreeConsole() };
    }
}

/// Runs the tray until Exit. Returns early if another instance is running.
pub fn run(cfg: config::Config, cfg_path: Option<PathBuf>) -> Result<()> {
    // SAFETY: first COM call on this thread; STA suits shell UI.
    let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };

    // SAFETY: plain named-mutex creation; the handle lives until exit.
    let _instance: HANDLE = unsafe { CreateMutexW(None, false, w!("Local\\khraycorder-tray")) }
        .context("CreateMutexW")?;
    // SAFETY: reads this thread's last error, set by CreateMutexW.
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        bail!("khraycorder is already running in the tray");
    }

    let mut warnings = Vec::new();
    let keys = cfg.hotkeys.parsed(&mut warnings);
    let hwnd = create_window()?;
    // SAFETY: static string.
    let taskbar_created = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) };
    let icons = make_icons()?;
    // Looked up ahead, so opening the window doesn't wait for it.
    let _ = std::thread::Builder::new()
        .name("hardware".into())
        .spawn(|| info!(encoder = %crate::hardware::detect().summary(), "hardware"));

    TRAY.with(|t| {
        *t.borrow_mut() = Some(Tray {
            hwnd,
            cfg,
            cfg_path,
            keys,
            session: None,
            replay_on: false,
            icons,
            last_saved: None,
            taskbar_created,
            menu_windows: Vec::new(),
        })
    });
    with_tray(|t| {
        t.add_icon();
        t.register_hotkeys();
        if t.cfg.replay.enabled {
            t.set_replay_on(true);
        }
    });
    info!("tray ready");

    let mut msg = MSG::default();
    loop {
        // SAFETY: out-pointer valid; blocks until a message arrives.
        let r = unsafe { GetMessageW(&mut msg, HWND::default(), 0, 0) };
        if r.0 <= 0 {
            break;
        }
        // Tab / Enter / Esc in the settings window.
        if main_window::pre_translate(&msg) {
            continue;
        }
        // SAFETY: msg came from GetMessageW.
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    // Normally already done in WM_DESTROY; covers early loop exits.
    TRAY.with(|t| {
        if let Ok(mut g) = t.try_borrow_mut() {
            if let Some(mut tray) = g.take() {
                tray.shutdown();
            }
        }
    });
    info!("tray exited");
    Ok(())
}

fn create_window() -> Result<HWND> {
    // SAFETY: null name = this executable's module.
    let instance = unsafe { GetModuleHandleW(None) }.context("GetModuleHandleW")?;
    let class = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(wndproc),
        hInstance: instance.into(),
        lpszClassName: w!("khraycorder-tray"),
        ..Default::default()
    };
    // SAFETY: class struct is valid for the call; strings are static.
    if unsafe { RegisterClassExW(&class) } == 0 {
        bail!("RegisterClassExW failed");
    }
    // SAFETY: registered class; the window is never shown.
    unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("khraycorder-tray"),
            w!("khraycorder"),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            HWND::default(),
            HMENU::default(),
            instance,
            None,
        )
    }
    .context("CreateWindowExW")
}

fn make_icons() -> Result<Icons> {
    // SAFETY: no preconditions.
    let size = unsafe { GetSystemMetrics(SM_CXSMICON) }.clamp(16, 64) as u32;
    Ok(Icons {
        idle: make_icon(IconKind::Idle, size)?,
        replay: make_icon(IconKind::Replay, size)?,
        recording: make_icon(IconKind::Recording, size)?,
        paused: make_icon(IconKind::Paused, size)?,
    })
}

fn make_icon(kind: IconKind, size: u32) -> Result<HICON> {
    let px = icons::pixels(kind, size);
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: size as i32,
            biHeight: -(size as i32), // top-down
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
    // SAFETY: valid header; DIB memory is owned by the bitmap. We copy exactly
    // size*size*4 bytes into it, which is its size for a 32 bpp top-down DIB.
    // The mask is all zeros (alpha decides transparency). Both bitmaps are
    // deleted after CreateIconIndirect, which copies them.
    unsafe {
        let color = CreateDIBSection(
            HDC::default(),
            &info,
            DIB_RGB_COLORS,
            &mut bits,
            HANDLE::default(),
            0,
        )
        .context("CreateDIBSection")?;
        if bits.is_null() {
            let _ = DeleteObject(color);
            bail!("CreateDIBSection returned no pixels");
        }
        std::ptr::copy_nonoverlapping(px.as_ptr(), bits.cast::<u8>(), px.len());
        let zeros = vec![0u8; (size.div_ceil(16) * 2 * size) as usize];
        let mask = CreateBitmap(size as i32, size as i32, 1, 1, Some(zeros.as_ptr().cast()));
        let icon = CreateIconIndirect(&ICONINFO {
            fIcon: BOOL::from(true),
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: mask,
            hbmColor: color,
        });
        let _ = DeleteObject(color);
        let _ = DeleteObject(mask);
        icon.context("CreateIconIndirect")
    }
}

fn wide<const N: usize>(s: &str) -> [u16; N] {
    let mut out = [0u16; N];
    for (o, c) in out.iter_mut().take(N - 1).zip(s.encode_utf16()) {
        *o = c;
    }
    out
}

impl Tray {
    fn base_data(&self) -> NOTIFYICONDATAW {
        NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: ICON_ID,
            ..Default::default()
        }
    }

    /// A file is being written.
    fn recording(&self) -> bool {
        self.session.as_ref().is_some_and(Recording::has_file)
    }

    fn state_icon_and_tip(&self) -> (HICON, String) {
        let ss = self.keys.start_stop;
        let replay = if self.replay_on {
            format!(", replay buffer on ({} to save)", self.keys.save_replay)
        } else {
            String::new()
        };
        match &self.session {
            Some(r) if r.has_file() && r.is_paused() => (
                self.icons.paused,
                format!("khraycorder: paused ({} to resume)", self.keys.pause),
            ),
            Some(r) if r.has_file() => (
                self.icons.recording,
                format!("khraycorder: recording ({ss} to stop){replay}"),
            ),
            _ if self.replay_on => (
                self.icons.replay,
                format!(
                    "khraycorder: replay buffer on ({} to save)",
                    self.keys.save_replay
                ),
            ),
            _ => (
                self.icons.idle,
                format!("khraycorder: ready ({ss} to record)"),
            ),
        }
    }

    fn add_icon(&self) {
        let (icon, tip) = self.state_icon_and_tip();
        let mut d = self.base_data();
        d.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP;
        d.uCallbackMessage = WM_TRAY;
        d.hIcon = icon;
        d.szTip = wide(&tip);
        // SAFETY: fully initialised struct with cbSize set.
        unsafe {
            if !Shell_NotifyIconW(NIM_ADD, &d).as_bool() {
                warn!("could not add the tray icon");
            }
            d.Anonymous = NOTIFYICONDATAW_0 {
                uVersion: NOTIFYICON_VERSION_4,
            };
            let _ = Shell_NotifyIconW(NIM_SETVERSION, &d);
        }
    }

    fn refresh_icon(&self) {
        let (icon, tip) = self.state_icon_and_tip();
        let mut d = self.base_data();
        d.uFlags = NIF_ICON | NIF_TIP | NIF_SHOWTIP;
        d.hIcon = icon;
        d.szTip = wide(&tip);
        // SAFETY: as in add_icon.
        let _ = unsafe { Shell_NotifyIconW(NIM_MODIFY, &d) };
        main_window::post_refresh();
    }

    fn notify(&self, title: &str, text: &str, warning: bool) {
        let mut d = self.base_data();
        d.uFlags = NIF_INFO;
        d.szInfoTitle = wide(title);
        d.szInfo = wide(text);
        d.dwInfoFlags =
            if warning { NIIF_WARNING } else { NIIF_INFO } | NOTIFY_ICON_INFOTIP_FLAGS(0);
        // SAFETY: as in add_icon.
        let _ = unsafe { Shell_NotifyIconW(NIM_MODIFY, &d) };
    }

    fn unregister_hotkeys(&mut self) {
        // SAFETY: our window and ids; fails harmlessly if not registered.
        unsafe {
            for id in [HK_START_STOP, HK_PAUSE, HK_SAVE_REPLAY] {
                let _ = UnregisterHotKey(self.hwnd, id);
            }
        }
    }

    /// Start/stop and pause always; save-replay only while the replay buffer
    /// runs, so the key isn't taken from other apps for nothing.
    fn register_hotkeys(&mut self) {
        let mut keys = vec![
            (HK_START_STOP, self.keys.start_stop),
            (HK_PAUSE, self.keys.pause),
        ];
        if self.replay_on {
            keys.push((HK_SAVE_REPLAY, self.keys.save_replay));
        } else {
            // SAFETY: our window and id.
            let _ = unsafe { UnregisterHotKey(self.hwnd, HK_SAVE_REPLAY) };
        }
        let mut failed = Vec::new();
        for (id, key) in keys {
            // SAFETY: our window; ids are ours. Re-registering first frees the id.
            let ok = unsafe {
                let _ = UnregisterHotKey(self.hwnd, id);
                RegisterHotKey(
                    self.hwnd,
                    id,
                    HOT_KEY_MODIFIERS(key.modifiers) | MOD_NOREPEAT,
                    key.vk,
                )
            };
            match ok {
                Ok(()) => info!(%key, "hotkey registered"),
                Err(e) => {
                    warn!(%key, error = %e, "hotkey unavailable (in use by another app?)");
                    failed.push(key.to_string());
                }
            }
        }
        if !failed.is_empty() {
            self.notify(
                "Hotkey not available",
                &format!(
                    "{} is used by another app. Use the tray menu, or pick another key in Settings.",
                    failed.join(" and ")
                ),
                true,
            );
        }
    }

    /// Re-reads the settings file so hand edits apply to the next session.
    fn reload_recording_settings(&mut self) {
        if let Some(p) = &self.cfg_path {
            let (c, warnings) = config::Config::load(p);
            for w in warnings {
                warn!("settings: {w}");
            }
            self.cfg.recording = c.recording;
            self.cfg.replay = c.replay;
        }
    }

    fn replay_config(&self) -> ReplayConfig {
        ReplayConfig::new(self.cfg.replay.seconds, self.cfg.replay.max_mb)
    }

    /// The capture source for a new session: the chosen window if it is
    /// open, else the whole primary display.
    fn chosen_source(&self) -> Source {
        let r = &self.cfg.recording;
        if r.source == config::SourceKind::Window {
            let list = capture::wgc::list_windows();
            match capture::window::find_saved(&list, &r.window_exe, &r.window_title) {
                Some(w) => {
                    info!(title = %w.title, exe = %w.exe, handle = %format_args!("{:#x}", w.handle), "recording window");
                    return Source::Window(WindowCaptureConfig {
                        window: w.handle,
                        fps: r.fps,
                        // WGC draws the pointer itself; set when capture starts.
                        cursor: r.cursor,
                        allow_nvidia: crate::hardware::nvenc_available(),
                    });
                }
                None => {
                    let name = window_label(&r.window_title, &r.window_exe).replace("&&", "&");
                    warn!(window = %name, "chosen window is not open; recording the whole display");
                    self.notify(
                        "Window not open",
                        &format!("{name} isn't open, so the whole display is recorded."),
                        true,
                    );
                }
            }
        }
        Source::Display(CaptureConfig {
            output: OutputSelector::Primary,
            fps: r.fps,
            // Always tracked, so the tray can switch drawing on live.
            cursor: true,
            allow_nvidia: crate::hardware::nvenc_available(),
        })
    }

    /// Starts capture + encoding with the given outputs.
    fn start_session(&mut self, file: Option<PathBuf>) -> bool {
        let hwnd = self.hwnd.0 as isize;
        let on_file_done: recorder::FileCallback = Arc::new(move |result| {
            post_file_event(hwnd, FileEvent::from_result(false, result));
        });
        let source = self.chosen_source();
        let r = &self.cfg.recording;
        let request = Request {
            source,
            output: Output::Encode {
                path: file,
                codec: recorder::codec(r.codec),
                quality: r.quality,
                fps: r.fps,
                low_latency: r.low_latency,
                gpu_priority: r.gpu_priority,
                adaptive_fps: r.adaptive_fps,
            },
            region: None,
            system_audio: r.system_audio,
            mic: r.mic,
            replay: self.replay_on.then(|| self.replay_config()),
            on_file_done: Some(on_file_done),
            show_cursor: r.cursor,
        };
        let on_end = move || {
            // SAFETY: posting to a window handle is safe from any thread;
            // it fails harmlessly if the window is gone.
            let _ = unsafe {
                PostMessageW(
                    HWND(hwnd as *mut core::ffi::c_void),
                    WM_RECORDING_ENDED,
                    WPARAM(0),
                    LPARAM(0),
                )
            };
        };
        // The window's own preview capture must let go of the display first.
        main_window::release_preview();
        match Recording::start(request, on_end) {
            Ok(rec) => {
                self.session = Some(rec);
                true
            }
            Err(e) => {
                warn!(error = %format!("{e:#}"), "capture failed to start");
                self.notify("Could not start", &format!("{e:#}"), true);
                false
            }
        }
    }

    /// Stops capture and encoding. A file being written is finalised; its
    /// "saved" notification comes through the file callback.
    fn end_session(&mut self) {
        let Some(rec) = self.session.take() else {
            return;
        };
        self.refresh_icon();
        if let Err(e) = rec.stop() {
            // File errors (too short, disk full...) already reached the user
            // through the file's own "not saved" notification.
            let file_error = e.chain().any(|c| {
                matches!(
                    c.downcast_ref::<encode::EncodeError>(),
                    Some(encode::EncodeError::Io { .. })
                )
            });
            if file_error {
                info!(error = %format!("{e:#}"), "session ended; file error already reported");
            } else {
                warn!(error = %format!("{e:#}"), "capture ended with an error");
                self.notify("Recording stopped", &format!("{e:#}"), true);
            }
        }
    }

    fn start_recording(&mut self) {
        if self.recording() {
            return;
        }
        if self.session.is_none() {
            self.reload_recording_settings();
        }
        let path = match recorder::default_output_path(self.cfg.recording.output_dir.as_deref()) {
            Ok(p) => p,
            Err(e) => {
                warn!(error = %format!("{e:#}"), "cannot create the recordings folder");
                self.notify("Recording not started", &format!("{e:#}"), true);
                return;
            }
        };
        let started = match &self.session {
            // The replay buffer's encoder is running: the file joins it.
            Some(s) => s
                .start_file(&path)
                .map_err(|e| {
                    warn!(error = %format!("{e:#}"), "recording failed to start");
                    self.notify("Recording not started", &format!("{e:#}"), true);
                })
                .is_ok(),
            None => self.start_session(Some(path.clone())),
        };
        if started {
            info!("recording started from the tray");
        } else {
            recorder::remove_if_empty(&path);
        }
        self.refresh_icon();
    }

    fn stop_recording(&mut self) {
        if !self.recording() {
            return;
        }
        if self.replay_on {
            if let Some(s) = &self.session {
                s.stop_file();
            }
            self.refresh_icon();
        } else {
            self.end_session();
        }
    }

    fn toggle_recording(&mut self) {
        if self.recording() {
            self.stop_recording();
        } else {
            self.start_recording();
        }
    }

    fn toggle_pause(&mut self) {
        if let Some(paused) = self.session.as_ref().and_then(Recording::toggle_pause) {
            info!(paused, "pause toggled from the tray");
            self.refresh_icon();
        }
    }

    /// Flips "Show mouse pointer": applies to the running recording at once
    /// and is saved, like the settings window's checkbox.
    fn toggle_cursor(&mut self) {
        self.reload_recording_settings(); // don't overwrite newer edits
        let on = !self.cfg.recording.cursor;
        self.cfg.recording.cursor = on;
        if let Some(s) = &self.session {
            s.set_show_cursor(on);
        }
        if let Some(p) = &self.cfg_path {
            let (mut c, _) = config::Config::load(p);
            c.recording.cursor = on;
            if let Err(e) = c.save(p) {
                warn!(error = %e, "could not save the pointer setting");
            }
        }
        info!(show_cursor = on, "mouse pointer toggled from the tray");
    }

    fn set_replay_on(&mut self, on: bool) {
        if on == self.replay_on {
            return;
        }
        self.replay_on = on;
        if on {
            if self.session.is_none() {
                self.reload_recording_settings();
            }
            let cfg = self.replay_config();
            let ok = match &self.session {
                Some(s) => s.set_replay(Some(cfg)).is_ok(),
                None => self.start_session(None),
            };
            if !ok {
                self.replay_on = false;
            } else {
                info!(seconds = self.cfg.replay.seconds, "replay buffer on");
            }
        } else {
            match &self.session {
                Some(s) if s.has_file() => {
                    let _ = s.set_replay(None);
                }
                Some(_) => self.end_session(),
                None => {}
            }
            info!("replay buffer off");
        }
        self.register_hotkeys();
        self.refresh_icon();
    }

    fn save_replay(&mut self) {
        let Some(s) = self.session.as_ref().filter(|_| self.replay_on) else {
            return;
        };
        let path = match recorder::replay_output_path(self.cfg.recording.output_dir.as_deref()) {
            Ok(p) => p,
            Err(e) => {
                self.notify("Replay not saved", &format!("{e:#}"), true);
                return;
            }
        };
        let hwnd = self.hwnd.0 as isize;
        let requested = path.clone();
        s.save_replay(
            self.cfg.replay.seconds,
            &path,
            Box::new(move |result| {
                let mut ev = FileEvent::from_result(true, result);
                ev.requested = Some(requested);
                post_file_event(hwnd, ev);
            }),
        );
    }

    /// Settings saved: a changed replay length or memory cap applies now.
    fn apply_replay_settings(&mut self) {
        let cfg = self.replay_config();
        if let Some(s) = &self.session {
            if self.replay_on && s.replay() != Some(cfg) {
                let _ = s.set_replay(Some(cfg));
            }
        }
    }

    fn on_file_event(&mut self, ev: FileEvent) {
        let what = if ev.replay { "Replay" } else { "Recording" };
        match ev.result {
            Ok((path, seconds)) => {
                let name = path
                    .file_name()
                    .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
                info!(path = %path.display(), seconds, "{} saved", what.to_lowercase());
                self.notify(
                    &format!("{what} saved ({seconds:.0} s)"),
                    &format!("{name}\nClick to show it in its folder."),
                    false,
                );
                self.last_saved = Some(path);
            }
            Err(e) => {
                if let Some(p) = &ev.requested {
                    recorder::remove_if_empty(p);
                }
                warn!(error = %e, "{} not saved", what.to_lowercase());
                self.notify(&format!("{what} not saved"), &e, true);
                // A recording that failed while running (disk full...): leave
                // recording mode instead of showing "recording" for nothing.
                if !ev.replay && self.recording() {
                    self.stop_recording();
                }
            }
        }
    }

    /// The "Record" submenu, like OBS's source picker: the whole display or
    /// one of the windows open right now. Lists them only when the menu
    /// opens (no background work).
    fn build_source_menu(&mut self) -> Option<(HMENU, String)> {
        let r = &self.cfg.recording;
        let own = std::process::id();
        self.menu_windows = capture::wgc::list_windows()
            .into_iter()
            // Minimised windows too: a fullscreen game minimises itself when
            // you alt-tab to this menu. Capture starts when it is restored.
            .filter(|w| w.process_id != own)
            .take(MAX_MENU_WINDOWS)
            .collect();
        let chosen = (r.source == config::SourceKind::Window)
            .then(|| {
                capture::window::find_saved(&self.menu_windows, &r.window_exe, &r.window_title)
            })
            .flatten()
            .map(|w| w.handle);
        let current = match r.source {
            config::SourceKind::Display => "whole display".to_string(),
            config::SourceKind::Window => window_label(&r.window_title, &r.window_exe),
        };
        let mut items: Vec<(u32, MENU_ITEM_FLAGS, Option<String>)> = vec![(
            CMD_SOURCE_DISPLAY,
            if r.source == config::SourceKind::Display {
                MF_STRING | MF_CHECKED
            } else {
                MF_STRING
            },
            Some("Whole display".into()),
        )];
        items.push((0, MF_SEPARATOR, None));
        if r.source == config::SourceKind::Window && chosen.is_none() {
            // The chosen window isn't open: show it, greyed, so it's clear
            // what will happen (display until it is open).
            items.push((
                0,
                MF_STRING | MF_CHECKED | MF_GRAYED,
                Some(format!("{current} (not open: whole display)")),
            ));
        }
        for (i, w) in self.menu_windows.iter().enumerate() {
            let flags = if Some(w.handle) == chosen {
                MF_STRING | MF_CHECKED
            } else {
                MF_STRING
            };
            items.push((CMD_SOURCE_WINDOW + i as u32, flags, Some(list_label(w))));
        }
        // SAFETY: menu handle we own; strings live for each call.
        unsafe {
            let m = CreatePopupMenu().ok()?;
            for (id, flags, text) in items {
                let h = text.map(|t| HSTRING::from(t.as_str()));
                let p = h.as_ref().map_or(PCWSTR::null(), |h| PCWSTR(h.as_ptr()));
                let _ = AppendMenuW(m, flags, id as usize, p);
            }
            Some((m, format!("Record: {current}")))
        }
    }

    /// Builds the popup menu (caller destroys it, submenus included).
    fn build_menu(&mut self) -> Option<HMENU> {
        let source_menu = self.build_source_menu();
        let recording = self.recording();
        let start_stop = if recording {
            format!("Stop recording\t{}", self.keys.start_stop)
        } else {
            format!("Start recording\t{}", self.keys.start_stop)
        };
        let paused = self.session.as_ref().is_some_and(Recording::is_paused);
        let pause = if recording && paused {
            format!("Resume\t{}", self.keys.pause)
        } else {
            format!("Pause\t{}", self.keys.pause)
        };
        let grey_unless = |on: bool| if on { MF_STRING } else { MF_STRING | MF_GRAYED };
        let replay_flags = if self.replay_on {
            MF_STRING | MF_CHECKED
        } else {
            MF_STRING
        };
        let cursor_flags = if self.cfg.recording.cursor {
            MF_STRING | MF_CHECKED
        } else {
            MF_STRING
        };
        // SAFETY: menu handle we own; strings live for each call.
        unsafe {
            let m = CreatePopupMenu().ok()?;
            let items: [(u32, _, Option<String>); 13] = [
                (CMD_OPEN_WINDOW, MF_STRING, Some("Open khraycorder".into())),
                (0, MF_SEPARATOR, None),
                (CMD_START_STOP, MF_STRING, Some(start_stop)),
                (CMD_PAUSE, grey_unless(recording), Some(pause)),
                (0, MF_SEPARATOR, None),
                (CMD_REPLAY, replay_flags, Some("Replay buffer".into())),
                (
                    CMD_SAVE_REPLAY,
                    grey_unless(self.replay_on),
                    Some(format!(
                        "Save last {} s\t{}",
                        self.cfg.replay.seconds, self.keys.save_replay
                    )),
                ),
                (0, MF_SEPARATOR, None),
                (CMD_CURSOR, cursor_flags, Some("Show mouse pointer".into())),
                (CMD_SETTINGS, MF_STRING, Some("Settings…".into())),
                (
                    CMD_OPEN_FOLDER,
                    MF_STRING,
                    Some("Open recordings folder".into()),
                ),
                (0, MF_SEPARATOR, None),
                (CMD_EXIT, MF_STRING, Some("Exit".into())),
            ];
            for (id, flags, text) in items {
                // The source submenu sits just above "Show mouse pointer".
                if id == CMD_CURSOR {
                    if let Some((sub, label)) = &source_menu {
                        let h = HSTRING::from(label.as_str());
                        let _ = AppendMenuW(m, MF_POPUP, sub.0 as usize, PCWSTR(h.as_ptr()));
                    }
                }
                let h = text.map(|t| HSTRING::from(t.as_str()));
                let p = h.as_ref().map_or(PCWSTR::null(), |h| PCWSTR(h.as_ptr()));
                let _ = AppendMenuW(m, flags, id as usize, p);
            }
            let _ = SetMenuDefaultItem(m, CMD_OPEN_WINDOW, 0);
            Some(m)
        }
    }

    /// Records the whole display (`None`) or `window`. Saved; applies at once when only the replay
    /// buffer runs, else from the next recording.
    fn set_source(&mut self, window: Option<WindowInfo>) {
        self.reload_recording_settings(); // don't overwrite newer edits
        let r = &mut self.cfg.recording;
        match &window {
            Some(w) => {
                r.source = config::SourceKind::Window;
                r.window_exe = w.exe.clone();
                r.window_title = w.title.clone();
            }
            None => r.source = config::SourceKind::Display,
        }
        if let Some(p) = &self.cfg_path {
            let (mut c, _) = config::Config::load(p);
            c.recording.source = self.cfg.recording.source;
            c.recording.window_exe = self.cfg.recording.window_exe.clone();
            c.recording.window_title = self.cfg.recording.window_title.clone();
            if let Err(e) = c.save(p) {
                warn!(error = %e, "could not save the source setting");
            }
        }
        info!(
            source = ?self.cfg.recording.source,
            window = window.as_ref().map_or("", |w| w.title.as_str()),
            exe = window.as_ref().map_or("", |w| w.exe.as_str()),
            "recording source chosen from the tray"
        );
        match &self.session {
            None => {}
            Some(s) if s.has_file() => self.notify(
                "Source changed",
                "The new source is used from the next recording.",
                false,
            ),
            // Only the replay buffer runs: restart it on the new source.
            Some(_) => {
                self.end_session();
                if !self.start_session(None) {
                    self.replay_on = false;
                    self.register_hotkeys();
                }
                self.refresh_icon();
            }
        }
    }

    fn shutdown(&mut self) {
        self.end_session();
        self.unregister_hotkeys();
        let d = self.base_data();
        // SAFETY: our icon.
        let _ = unsafe { Shell_NotifyIconW(NIM_DELETE, &d) };
    }
}

/// A finished file, sent from a writer thread to the UI thread.
struct FileEvent {
    replay: bool,
    /// The file asked for (removed if a failed save left it empty).
    requested: Option<PathBuf>,
    /// Path and duration in seconds, or the error.
    result: Result<(PathBuf, f64), String>,
}

impl FileEvent {
    fn from_result(replay: bool, r: Result<encode::FileSummary, encode::EncodeError>) -> Self {
        Self {
            replay,
            requested: None,
            result: r
                .map(|s| (s.path, s.duration_hns as f64 / 1e7))
                .map_err(|e| e.to_string()),
        }
    }
}

/// Finished-file events from writer threads, for the tray window. The
/// message carries no data: other programs can post messages to our
/// window too, so it must not carry a pointer.
static FILE_EVENTS: std::sync::Mutex<Vec<FileEvent>> = std::sync::Mutex::new(Vec::new());

/// Queues `ev` and wakes the tray window (WM_FILE_DONE).
fn post_file_event(hwnd: isize, ev: FileEvent) {
    FILE_EVENTS
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .push(ev);
    // SAFETY: posting is safe from any thread; fails harmlessly if the
    // window is gone.
    let _ = unsafe {
        PostMessageW(
            HWND(hwnd as *mut core::ffi::c_void),
            WM_FILE_DONE,
            WPARAM(0),
            LPARAM(0),
        )
    };
}

/// Shows the menu at the cursor and returns the chosen command (0 = none).
/// Runs a nested message loop: no tray borrow may be held.
fn show_menu(hwnd: HWND) -> u32 {
    let Some(menu) = with_tray(|t| t.build_menu()).flatten() else {
        return 0;
    };
    let mut pt = POINT::default();
    // SAFETY: our window and menu; the SetForegroundWindow / WM_NULL dance
    // makes the menu close when the user clicks elsewhere (documented quirk).
    unsafe {
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_NONOTIFY,
            pt.x,
            pt.y,
            0,
            hwnd,
            None,
        );
        let _ = PostMessageW(hwnd, WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        cmd.0 as u32
    }
}

/// Opens a file or folder with the shell. Pumps messages: no borrow held.
fn shell_open(target: &Path, select: bool) {
    let (file, params) = if select {
        (
            HSTRING::from("explorer.exe"),
            Some(HSTRING::from(format!("/select,\"{}\"", target.display()))),
        )
    } else {
        (HSTRING::from(target.as_os_str()), None)
    };
    let params_p = params
        .as_ref()
        .map_or(PCWSTR::null(), |p| PCWSTR(p.as_ptr()));
    // SAFETY: strings live for the call.
    let r = unsafe {
        ShellExecuteW(
            HWND::default(),
            w!("open"),
            &file,
            params_p,
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    if r.0 as isize <= 32 {
        warn!(target = %target.display(), code = r.0 as isize, "could not open");
    }
}

/// Opens the main window on `tab` (or brings it forward there).
fn open_window(tab: main_window::Tab) {
    let Some((path, cfg)) = with_tray(|t| (t.cfg_path.clone(), t.cfg.clone())) else {
        return;
    };
    // Creating the window sends it messages: no tray borrow is held here.
    if !main_window::open(&cfg, path.clone(), tab) {
        // Fallback: edit the file directly.
        open_settings_file(&cfg, path);
    }
}

/// The app icon (resource 1, `assets/icons/app.ico`) at `size` pixels, for
/// the main window's title bar and taskbar button. Shared (owned by the
/// system, never destroyed); falls back to the tray's idle icon.
pub fn window_icon(size: i32) -> HICON {
    // SAFETY: loads an icon resource of our own module; LR_SHARED icons stay
    // valid for the process lifetime.
    let icon = unsafe {
        GetModuleHandleW(None).ok().and_then(|m| {
            LoadImageW(
                m,
                PCWSTR(std::ptr::dangling::<u16>()), // MAKEINTRESOURCE(1)
                IMAGE_ICON,
                size,
                size,
                LR_SHARED,
            )
            .ok()
        })
    };
    match icon {
        Some(h) => HICON(h.0),
        None => with_tray(|t| t.icons.idle).unwrap_or_default(),
    }
}

/// What the main window shows (read once a second while it is visible).
pub struct UiStatus {
    pub recording: bool,
    pub paused: bool,
    pub replay_on: bool,
    pub replay_seconds: u32,
    /// Recorded time of the file (pauses left out).
    pub elapsed: Option<std::time::Duration>,
    pub file: Option<PathBuf>,
    /// Frames encoded / dropped since the session started.
    pub frames: u64,
    pub dropped: u64,
    pub key_start_stop: String,
    pub key_pause: String,
    pub key_save_replay: String,
    pub source: config::SourceKind,
    pub window_exe: String,
    pub window_title: String,
    pub cursor: bool,
    /// The encoder in use, e.g. `NVENC on NVIDIA GeForce RTX 2060`.
    pub encoder: String,
}

pub fn ui_status() -> Option<UiStatus> {
    with_tray(|t| {
        let (elapsed, file, frames, dropped) = t
            .session
            .as_ref()
            .map_or((None, None, 0, 0), Recording::status);
        let r = &t.cfg.recording;
        UiStatus {
            recording: t.recording(),
            paused: t.session.as_ref().is_some_and(Recording::is_paused),
            replay_on: t.replay_on,
            replay_seconds: t.cfg.replay.seconds,
            elapsed,
            file,
            frames,
            dropped,
            key_start_stop: t.keys.start_stop.to_string(),
            key_pause: t.keys.pause.to_string(),
            key_save_replay: t.keys.save_replay.to_string(),
            source: r.source,
            window_exe: r.window_exe.clone(),
            window_title: r.window_title.clone(),
            cursor: r.cursor,
            encoder: crate::hardware::detect().summary(),
        }
    })
}

/// A tray menu command from the main window's buttons (`CMD_*`).
pub fn ui_command(cmd: u32) {
    if let Some(hwnd) = with_tray(|t| t.hwnd) {
        run_command(hwnd, cmd);
    }
}

/// The main window's preview while a session runs (drawn from its frames).
pub fn ui_set_preview(target: Option<(isize, (u32, u32))>) {
    with_tray(|t| {
        if let Some(s) = &t.session {
            s.set_preview(target);
        }
    });
}

/// The main window's source picker: `None` = whole display.
pub fn ui_set_source(window: Option<WindowInfo>) {
    with_tray(|t| t.set_source(window));
}

/// While the main window's hotkey boxes are shown, the global hotkeys are
/// released so the boxes can receive those keys.
pub fn suspend_hotkeys(suspend: bool) {
    info!(suspend, "hotkeys paused for the Hotkeys tab");
    with_tray(|t| {
        if suspend {
            t.unregister_hotkeys();
        } else {
            t.register_hotkeys();
            t.refresh_icon(); // the tooltip names the hotkeys
        }
    });
}

/// Called by the main window after saving settings.
pub fn apply_settings(cfg: config::Config) {
    with_tray(|t| {
        let mut warnings = Vec::new();
        t.keys = cfg.hotkeys.parsed(&mut warnings);
        t.cfg = cfg;
        if let Some(s) = &t.session {
            s.set_show_cursor(t.cfg.recording.cursor);
        }
        t.apply_replay_settings();
        t.refresh_icon();
    });
}

/// A picker entry for an open window: its label, marked when minimised.
pub(crate) fn list_label(w: &capture::window::WindowInfo) -> String {
    let label = window_label(&w.title, &w.exe);
    if w.minimized {
        format!("{label}  [minimised]")
    } else {
        label
    }
}

/// Menu text for a window: its title, shortened, and its program.
pub(crate) fn window_label(title: &str, exe: &str) -> String {
    const MAX: usize = 48;
    let title = title.trim();
    let mut t: String = title.chars().take(MAX).collect();
    if title.chars().count() > MAX {
        t.push('…');
    }
    if t.is_empty() {
        t = exe.to_string();
    } else if !exe.is_empty() {
        t = format!("{t}  ({exe})");
    }
    // '&' marks a menu accelerator: show it literally.
    t.replace('&', "&&")
}

fn open_settings_file(cfg: &config::Config, path: Option<PathBuf>) {
    let Some(path) = path else {
        return;
    };
    if !path.exists() {
        if let Err(e) = cfg.save(&path) {
            warn!(error = %e, "could not write the settings file");
            return;
        }
    }
    // .toml often has no associated app: Notepad always works.
    let file = HSTRING::from("notepad.exe");
    let arg = HSTRING::from(format!("\"{}\"", path.display()));
    // SAFETY: strings live for the call.
    let _ = unsafe {
        ShellExecuteW(
            HWND::default(),
            w!("open"),
            &file,
            &arg,
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
}

fn open_folder() {
    let Some(dir) = with_tray(|t| t.cfg.recording.output_dir.clone()) else {
        return;
    };
    match recorder::recordings_dir(dir.as_deref()) {
        Ok(d) => shell_open(&d, false),
        Err(e) => warn!(error = %format!("{e:#}"), "no recordings folder"),
    }
}

fn run_command(hwnd: HWND, cmd: u32) {
    match cmd {
        CMD_START_STOP => {
            with_tray(Tray::toggle_recording);
        }
        CMD_PAUSE => {
            with_tray(Tray::toggle_pause);
        }
        CMD_REPLAY => {
            with_tray(|t| t.set_replay_on(!t.replay_on));
        }
        CMD_SAVE_REPLAY => {
            with_tray(Tray::save_replay);
        }
        CMD_CURSOR => {
            with_tray(Tray::toggle_cursor);
        }
        CMD_SOURCE_DISPLAY => {
            with_tray(|t| t.set_source(None));
        }
        c if (CMD_SOURCE_WINDOW..CMD_SOURCE_WINDOW + MAX_MENU_WINDOWS as u32).contains(&c) => {
            with_tray(|t| {
                if let Some(w) = t
                    .menu_windows
                    .get((c - CMD_SOURCE_WINDOW) as usize)
                    .cloned()
                {
                    t.set_source(Some(w));
                }
            });
        }
        CMD_SETTINGS => open_window(main_window::Tab::Video),
        CMD_OPEN_WINDOW => open_window(main_window::Tab::Record),
        CMD_OPEN_FOLDER => open_folder(),
        CMD_EXIT => {
            // SAFETY: our window; WM_DESTROY does the cleanup.
            let _ = unsafe { DestroyWindow(hwnd) };
        }
        _ => {}
    }
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_TRAY => {
            // NOTIFYICON_VERSION_4: the event is the low word of lParam.
            let event = (lparam.0 as u32) & 0xFFFF;
            match event {
                x if x == WM_CONTEXTMENU => {
                    let cmd = show_menu(hwnd);
                    run_command(hwnd, cmd);
                }
                // Left click or keyboard select (NIN_KEYSELECT): the window.
                x if x == NIN_SELECT || x == NIN_SELECT + 1 => {
                    open_window(main_window::Tab::Record)
                }
                NIN_BALLOONUSERCLICK => {
                    if let Some(Some(p)) = with_tray(|t| t.last_saved.clone()) {
                        shell_open(&p, true);
                    }
                }
                _ => {}
            }
            LRESULT(0)
        }
        // Menu commands sent as WM_COMMAND (automation, tests); the popup
        // menu itself returns its choice directly (TPM_RETURNCMD).
        WM_COMMAND => {
            run_command(hwnd, (wparam.0 & 0xFFFF) as u32);
            LRESULT(0)
        }
        WM_HOTKEY => {
            match wparam.0 as i32 {
                HK_START_STOP => {
                    with_tray(Tray::toggle_recording);
                }
                HK_PAUSE => {
                    with_tray(Tray::toggle_pause);
                }
                HK_SAVE_REPLAY => {
                    with_tray(Tray::save_replay);
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_RECORDING_ENDED => {
            // Ended by itself (error, display gone...). A stop we asked for
            // has already been handled; then this finds nothing to do.
            with_tray(|t| {
                if t.session.as_ref().is_some_and(Recording::is_finished) {
                    t.end_session();
                    if t.replay_on {
                        t.replay_on = false;
                        t.register_hotkeys();
                        t.notify(
                            "Replay buffer stopped",
                            "Capture ended. Turn it on again from the tray menu.",
                            true,
                        );
                    }
                    t.refresh_icon();
                }
            });
            LRESULT(0)
        }
        WM_FILE_DONE => {
            // Events stay queued if the tray is busy; the next wake-up
            // delivers them.
            let events =
                std::mem::take(&mut *FILE_EVENTS.lock().unwrap_or_else(|p| p.into_inner()));
            let mut left = Vec::new();
            for ev in events {
                let mut slot = Some(ev);
                let handled = with_tray(|t| {
                    if let Some(e) = slot.take() {
                        t.on_file_event(e);
                    }
                });
                if handled.is_none() {
                    left.extend(slot);
                }
            }
            if !left.is_empty() {
                let mut q = FILE_EVENTS.lock().unwrap_or_else(|p| p.into_inner());
                q.splice(0..0, left);
            }
            LRESULT(0)
        }
        WM_QUERYENDSESSION => LRESULT(1),
        WM_ENDSESSION => {
            if wparam.0 != 0 {
                // Logging off / shutting down: finalise the file now.
                with_tray(Tray::end_session);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            // Close settings first, while the tray state is still available.
            main_window::close();
            TRAY.with(|t| {
                if let Ok(mut g) = t.try_borrow_mut() {
                    if let Some(mut tray) = g.take() {
                        tray.shutdown();
                    }
                }
            });
            // SAFETY: no preconditions.
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        m if with_tray(|t| t.taskbar_created == m && m != 0) == Some(true) => {
            // Explorer restarted: the icon is gone, add it again.
            with_tray(|t| t.add_icon());
            LRESULT(0)
        }
        // SAFETY: default handling for everything else.
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}
