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

use anyhow::{bail, Context, Result};
use capture::topology::OutputSelector;
use capture::CaptureConfig;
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
    PostMessageW, PostQuitMessage, RegisterClassExW, RegisterWindowMessageW, SetForegroundWindow,
    TrackPopupMenu, TranslateMessage, HICON, HMENU, ICONINFO, MF_GRAYED, MF_SEPARATOR, MF_STRING,
    MSG, SM_CXSMICON, SW_SHOWNORMAL, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON, WINDOW_EX_STYLE,
    WM_APP, WM_COMMAND, WM_CONTEXTMENU, WM_DESTROY, WM_ENDSESSION, WM_HOTKEY, WM_NULL,
    WM_QUERYENDSESSION, WNDCLASSEXW, WS_OVERLAPPED,
};

use crate::icons::{self, IconKind};
use crate::recorder::{self, Output, Recording, Request, Source};
use crate::settings;

const WM_TRAY: u32 = WM_APP + 1;
/// Posted by the capture thread when a recording ends by itself.
const WM_RECORDING_ENDED: u32 = WM_APP + 2;

const HK_START_STOP: i32 = 1;
const HK_PAUSE: i32 = 2;

const CMD_START_STOP: u32 = 1;
const CMD_PAUSE: u32 = 2;
const CMD_SETTINGS: u32 = 3;
const CMD_OPEN_FOLDER: u32 = 4;
const CMD_EXIT: u32 = 5;

const ICON_ID: u32 = 1;

struct Icons {
    idle: HICON,
    recording: HICON,
    paused: HICON,
}

impl Drop for Icons {
    fn drop(&mut self) {
        for h in [self.idle, self.recording, self.paused] {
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
    recording: Option<Recording>,
    icons: Icons,
    /// Last saved file, for the "saved" notification's click.
    last_saved: Option<PathBuf>,
    taskbar_created: u32,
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

    TRAY.with(|t| {
        *t.borrow_mut() = Some(Tray {
            hwnd,
            cfg,
            cfg_path,
            keys,
            recording: None,
            icons,
            last_saved: None,
            taskbar_created,
        })
    });
    with_tray(|t| {
        t.add_icon();
        t.register_hotkeys();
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
        if settings::pre_translate(&msg) {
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

    fn state_icon_and_tip(&self) -> (HICON, String) {
        let ss = self.keys.start_stop;
        match &self.recording {
            None => (
                self.icons.idle,
                format!("khraycorder: ready ({ss} to record)"),
            ),
            Some(r) if r.is_paused() => (
                self.icons.paused,
                format!("khraycorder: paused ({} to resume)", self.keys.pause),
            ),
            Some(_) => (
                self.icons.recording,
                format!("khraycorder: recording ({ss} to stop)"),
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
            let _ = UnregisterHotKey(self.hwnd, HK_START_STOP);
            let _ = UnregisterHotKey(self.hwnd, HK_PAUSE);
        }
    }

    fn register_hotkeys(&mut self) {
        let mut failed = Vec::new();
        for (id, key) in [
            (HK_START_STOP, self.keys.start_stop),
            (HK_PAUSE, self.keys.pause),
        ] {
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

    fn start_recording(&mut self) {
        // Re-read the file so hand edits apply to the next recording.
        if let Some(p) = &self.cfg_path {
            let (c, warnings) = config::Config::load(p);
            for w in warnings {
                warn!("settings: {w}");
            }
            self.cfg.recording = c.recording;
        }
        let r = &self.cfg.recording;
        let path = match recorder::default_output_path(r.output_dir.as_deref()) {
            Ok(p) => p,
            Err(e) => {
                warn!(error = %format!("{e:#}"), "cannot create the recordings folder");
                self.notify("Recording not started", &format!("{e:#}"), true);
                return;
            }
        };
        let request = Request {
            source: Source::Display(CaptureConfig {
                output: OutputSelector::Primary,
                fps: r.fps,
                cursor: r.cursor,
            }),
            output: Output::File {
                path,
                codec: recorder::codec(r.codec),
                quality: r.quality,
                fps: r.fps,
            },
            region: None,
            system_audio: r.system_audio,
            mic: r.mic,
        };
        let hwnd = self.hwnd.0 as isize;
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
        match Recording::start(request, on_end) {
            Ok(rec) => {
                info!("recording started from the tray");
                self.recording = Some(rec);
            }
            Err(e) => {
                warn!(error = %format!("{e:#}"), "recording failed to start");
                self.notify("Recording not started", &format!("{e:#}"), true);
            }
        }
        self.refresh_icon();
    }

    /// Stops (if recording) and reports the result.
    fn stop_recording(&mut self) {
        let Some(rec) = self.recording.take() else {
            return;
        };
        let path = rec.path().cloned();
        self.refresh_icon();
        match rec.stop() {
            Ok(_) => {
                if let Some(p) = path {
                    let name = p
                        .file_name()
                        .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
                    info!(path = %p.display(), "recording saved");
                    self.notify(
                        "Recording saved",
                        &format!("{name}\nClick to show it in its folder."),
                        false,
                    );
                    self.last_saved = Some(p);
                }
            }
            Err(e) => {
                warn!(error = %format!("{e:#}"), "recording ended with an error");
                if path.as_ref().is_some_and(|p| p.exists()) {
                    self.last_saved = path;
                }
                self.notify("Recording stopped", &format!("{e:#}"), true);
            }
        }
    }

    fn toggle_recording(&mut self) {
        if self.recording.is_some() {
            self.stop_recording();
        } else {
            self.start_recording();
        }
    }

    fn toggle_pause(&mut self) {
        if let Some(r) = &self.recording {
            let paused = r.toggle_pause();
            info!(paused, "pause toggled from the tray");
            self.refresh_icon();
        }
    }

    /// Builds the popup menu (caller destroys it).
    fn build_menu(&self) -> Option<HMENU> {
        let recording = self.recording.as_ref();
        let start_stop = match recording {
            Some(_) => format!("Stop recording\t{}", self.keys.start_stop),
            None => format!("Start recording\t{}", self.keys.start_stop),
        };
        let pause = match recording {
            Some(r) if r.is_paused() => format!("Resume\t{}", self.keys.pause),
            _ => format!("Pause\t{}", self.keys.pause),
        };
        let pause_flags = if recording.is_some() {
            MF_STRING
        } else {
            MF_STRING | MF_GRAYED
        };
        // SAFETY: menu handle we own; strings live for each call.
        unsafe {
            let m = CreatePopupMenu().ok()?;
            let items: [(u32, _, Option<String>); 7] = [
                (CMD_START_STOP, MF_STRING, Some(start_stop)),
                (CMD_PAUSE, pause_flags, Some(pause)),
                (0, MF_SEPARATOR, None),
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
                let h = text.map(|t| HSTRING::from(t.as_str()));
                let p = h.as_ref().map_or(PCWSTR::null(), |h| PCWSTR(h.as_ptr()));
                let _ = AppendMenuW(m, flags, id as usize, p);
            }
            Some(m)
        }
    }

    fn shutdown(&mut self) {
        self.stop_recording();
        let d = self.base_data();
        // SAFETY: our window and icon.
        unsafe {
            let _ = UnregisterHotKey(self.hwnd, HK_START_STOP);
            let _ = UnregisterHotKey(self.hwnd, HK_PAUSE);
            let _ = Shell_NotifyIconW(NIM_DELETE, &d);
        }
    }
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

/// Opens the settings window. Hotkeys are unregistered while it is open so
/// the key boxes can receive them; `settings_closed` re-registers them.
fn open_settings() {
    if settings::is_open() {
        let _ = settings::open(&config::Config::default(), None); // brings it forward
        return;
    }
    let Some((path, cfg)) = with_tray(|t| (t.cfg_path.clone(), t.cfg.clone())) else {
        return;
    };
    with_tray(Tray::unregister_hotkeys);
    // Creating the window sends it messages: no tray borrow is held here.
    if settings::open(&cfg, path.clone()) {
        return;
    }
    with_tray(Tray::register_hotkeys);
    // Fallback: edit the file directly.
    open_settings_file(&cfg, path);
}

/// Called by the settings window after saving.
pub fn apply_settings(cfg: config::Config) {
    with_tray(|t| {
        let mut warnings = Vec::new();
        t.keys = cfg.hotkeys.parsed(&mut warnings);
        t.cfg = cfg;
    });
}

/// Called when the settings window is destroyed (saved or cancelled).
pub fn settings_closed() {
    with_tray(|t| {
        t.register_hotkeys();
        t.refresh_icon(); // the tooltip names the hotkeys
    });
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
        CMD_SETTINGS => open_settings(),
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
                x if x == WM_CONTEXTMENU || x == NIN_SELECT || x == NIN_SELECT + 1 => {
                    let cmd = show_menu(hwnd);
                    run_command(hwnd, cmd);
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
                _ => {}
            }
            LRESULT(0)
        }
        WM_RECORDING_ENDED => {
            // Ended by itself (error, display gone...). A stop we asked for
            // has already been handled; then this finds nothing to do.
            with_tray(|t| {
                if t.recording.as_ref().is_some_and(Recording::is_finished) {
                    t.stop_recording();
                }
            });
            LRESULT(0)
        }
        WM_QUERYENDSESSION => LRESULT(1),
        WM_ENDSESSION => {
            if wparam.0 != 0 {
                // Logging off / shutting down: finalise the file now.
                with_tray(Tray::stop_recording);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            // Close settings first, while the tray state is still available.
            settings::close();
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
