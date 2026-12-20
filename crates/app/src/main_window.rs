//! The main window: recording controls, live status, source picker and
//! preview on the Record tab; the settings on the other tabs. Plain Win32
//! controls on the tray's UI thread, created when opened from the tray and
//! destroyed when closed (nothing is left running).
//!
//! Idle rules: the status refreshes once a second, only while the window is
//! visible and something is running; the preview runs only while shown
//! (not minimised) and, by default, turns off when recording starts (and
//! back on when it stops). The global hotkeys are released only while the
//! Hotkeys tab is in front, so its key boxes can receive those keys.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use capture::window::WindowInfo;
use config::{Codec, Config, Hotkey, SourceKind, MOD_ALT, MOD_CONTROL, MOD_SHIFT, MOD_WIN};
use tracing::{info, warn};
use windows::core::{w, HSTRING, PCWSTR, PWSTR};
use windows::Win32::Foundation::{BOOL, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateFontIndirectW, DeleteObject, GetSysColorBrush, COLOR_BTNFACE, HFONT,
};
use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_INPROC_SERVER};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::{
    InitCommonControlsEx, ICC_HOTKEY_CLASS, ICC_TAB_CLASSES, INITCOMMONCONTROLSEX, NMHDR,
    TCIF_TEXT, TCITEMW,
};
use windows::Win32::UI::HiDpi::{
    AdjustWindowRectExForDpi, GetDpiForWindow, SystemParametersInfoForDpi,
};
use windows::Win32::UI::Input::KeyboardAndMouse::EnableWindow;
use windows::Win32::UI::Shell::{
    FileOpenDialog, IFileOpenDialog, IShellItem, SHCreateItemFromParsingName, FOS_FORCEFILESYSTEM,
    FOS_PICKFOLDERS, SIGDN_FILESYSPATH,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetClientRect, GetDlgItem, GetSystemMetrics,
    GetWindowTextLengthW, GetWindowTextW, IsDialogMessageW, IsIconic, IsWindowVisible, KillTimer,
    PeekMessageW, PostMessageW, RegisterClassExW, SendMessageW, SetForegroundWindow, SetTimer,
    SetWindowPos, SetWindowTextW, ShowWindow, HMENU, MSG, NONCLIENTMETRICSW, PM_NOREMOVE,
    SM_CXICON, SM_CXSCREEN, SM_CXSMICON, SM_CYSCREEN, SPI_GETNONCLIENTMETRICS, SWP_NOZORDER,
    SW_HIDE, SW_RESTORE, SW_SHOW, WINDOW_EX_STYLE, WINDOW_STYLE, WM_ACTIVATE, WM_APP, WM_CLOSE,
    WM_COMMAND, WM_DESTROY, WM_NOTIFY, WM_SIZE, WM_TIMER, WNDCLASSEXW, WS_CAPTION, WS_MINIMIZEBOX,
    WS_OVERLAPPED, WS_SYSMENU,
};

use crate::preview::{Preview, PreviewSource};
use crate::tray::{self, UiStatus};

// Control IDs. IDOK / IDCANCEL let IsDialogMessage map Enter / Esc.
const IDOK: i32 = 1;
const IDCANCEL: i32 = 2;
const ID_FOLDER: i32 = 101;
const ID_BROWSE: i32 = 102;
const ID_FPS: i32 = 103;
const ID_QUALITY: i32 = 104;
const ID_CODEC: i32 = 105;
const ID_CURSOR: i32 = 106;
const ID_SYSAUDIO: i32 = 107;
const ID_MIC: i32 = 108;
const ID_HK_START: i32 = 109;
const ID_HK_PAUSE: i32 = 110;
const ID_HK_REPLAY: i32 = 111;
const ID_STATUS: i32 = 112;
const ID_REPLAY_SECONDS: i32 = 113;
const ID_REPLAY_AUTOSTART: i32 = 114;
const ID_LOW_LATENCY: i32 = 115;
const ID_GPU_PRIORITY: i32 = 116;
const ID_ADAPTIVE_FPS: i32 = 117;
const ID_TAB: i32 = 200;
const ID_SOURCE: i32 = 201;
const ID_PREVIEW: i32 = 203;
const ID_PREVIEW_ON: i32 = 204;
const ID_RECORD: i32 = 205;
const ID_PAUSE: i32 = 206;
const ID_REPLAY: i32 = 207;
const ID_SAVE_REPLAY: i32 = 208;
const ID_REC_STATUS: i32 = 209;
const ID_OPEN_FOLDER: i32 = 210;
const ID_REC_KEYS: i32 = 211;
const ID_PREVIEW_NOTE: i32 = 212;

const TIMER_STATUS: usize = 1;
/// Posted by the tray when its state changed (tray::refresh_icon).
const WM_UI_REFRESH: u32 = WM_APP + 40;

// Control styles and messages (plain values; stable since Windows 95).
const WS_CHILD: u32 = 0x4000_0000;
const WS_TABSTOP: u32 = 0x0001_0000;
const WS_VSCROLL: u32 = 0x0020_0000;
const WS_CLIPSIBLINGS: u32 = 0x0400_0000;
const WS_EX_CLIENTEDGE: u32 = 0x0000_0200;
const BS_DEFPUSHBUTTON: u32 = 0x1;
const BS_AUTOCHECKBOX: u32 = 0x3;
const BS_PUSHLIKE: u32 = 0x1000;
const ES_AUTOHSCROLL: u32 = 0x80;
const ES_NUMBER: u32 = 0x2000;
const SS_BLACKRECT: u32 = 0x4;
const SS_ENDELLIPSIS: u32 = 0x4000;
const CBS_DROPDOWNLIST: u32 = 0x3;
const BM_GETCHECK: u32 = 0xF0;
const BM_SETCHECK: u32 = 0xF1;
const BN_CLICKED: u32 = 0;
const CB_ADDSTRING: u32 = 0x143;
const CB_GETCURSEL: u32 = 0x147;
const CB_RESETCONTENT: u32 = 0x14B;
const CB_SETCURSEL: u32 = 0x14E;
const CBN_SELCHANGE: u32 = 1;
const CBN_DROPDOWN: u32 = 7;
const CB_SETDROPPEDWIDTH: u32 = 0x160;
const WM_SETFONT: u32 = 0x30;
const HKM_SETHOTKEY: u32 = 0x401;
const HKM_GETHOTKEY: u32 = 0x402;
const HKM_SETRULES: u32 = 0x403;
const TCM_GETCURSEL: u32 = 0x130B;
const TCM_SETCURSEL: u32 = 0x130C;
const TCM_INSERTITEMW: u32 = 0x133E;
const TCN_SELCHANGE: u32 = (-551i32) as u32;
const WA_INACTIVE: usize = 0;
// Hotkey control modifier flags (differ from RegisterHotKey's MOD_*).
const HOTKEYF_SHIFT: u16 = 0x1;
const HOTKEYF_CONTROL: u16 = 0x2;
const HOTKEYF_ALT: u16 = 0x4;
const HOTKEYF_EXT: u16 = 0x8;
const HKCOMB_NONE: usize = 0x1;
const HKCOMB_S: usize = 0x2;

const CLASS: PCWSTR = w!("khraycorder-main");

/// Adds a child control: tabs it shows on, class, text, style, ex-style, id,
/// (x, y, width, height) in 96-DPI units.
type AddControl<'a> =
    dyn FnMut(u8, PCWSTR, &str, u32, u32, i32, (i32, i32, i32, i32)) -> Option<HWND> + 'a;

/// Client size and preview box, 96-DPI units.
const CLIENT_W: i32 = 520;
const CLIENT_H: i32 = 540;
const PREVIEW_BOX: (i32, i32, i32, i32) = (16, 80, 488, 274);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Record,
    Video,
    Audio,
    Replay,
    Hotkeys,
}

impl Tab {
    const ALL: [Tab; 5] = [
        Tab::Record,
        Tab::Video,
        Tab::Audio,
        Tab::Replay,
        Tab::Hotkeys,
    ];

    fn index(self) -> usize {
        Self::ALL.iter().position(|&t| t == self).unwrap_or(0)
    }

    fn bit(self) -> u8 {
        1 << self.index()
    }

    fn label(self) -> &'static str {
        match self {
            Tab::Record => "Record",
            Tab::Video => "Video",
            Tab::Audio => "Audio",
            Tab::Replay => "Replay buffer",
            Tab::Hotkeys => "Hotkeys",
        }
    }
}

/// Controls shown on every settings tab (status line, Save).
const SETTINGS_TABS: u8 = 0b11110;

// ---------------------------------------------------------------------------
// Pure part: hotkey control encoding, form validation, status text
// (unit-tested)
// ---------------------------------------------------------------------------

/// Keys the hotkey control shows as "extended" (navigation block, Num /).
fn is_extended(vk: u32) -> bool {
    matches!(vk, 0x21..=0x28 | 0x2D | 0x2E | 0x6F)
}

/// Our hotkey → the control's value (`MAKEWORD(vk, HOTKEYF_*)`). The control
/// can't show the Win key: the second value says it was dropped.
fn to_control(h: Hotkey) -> (u16, bool) {
    let mut f = 0u16;
    if h.modifiers & MOD_SHIFT != 0 {
        f |= HOTKEYF_SHIFT;
    }
    if h.modifiers & MOD_CONTROL != 0 {
        f |= HOTKEYF_CONTROL;
    }
    if h.modifiers & MOD_ALT != 0 {
        f |= HOTKEYF_ALT;
    }
    if is_extended(h.vk) {
        f |= HOTKEYF_EXT;
    }
    ((f << 8) | (h.vk as u16 & 0xFF), h.modifiers & MOD_WIN != 0)
}

/// The control's value → our hotkey (`None`: box empty).
fn from_control(word: u16) -> Option<Hotkey> {
    let vk = u32::from(word & 0xFF);
    if vk == 0 {
        return None;
    }
    let f = word >> 8;
    let mut modifiers = 0;
    if f & HOTKEYF_SHIFT != 0 {
        modifiers |= MOD_SHIFT;
    }
    if f & HOTKEYF_CONTROL != 0 {
        modifiers |= MOD_CONTROL;
    }
    if f & HOTKEYF_ALT != 0 {
        modifiers |= MOD_ALT;
    }
    Some(Hotkey { modifiers, vk })
}

/// What the window's controls hold.
#[derive(Debug, Clone, Default)]
struct Form {
    folder: String,
    fps: String,
    quality: String,
    /// 0 = H.264, 1 = HEVC.
    codec: i32,
    cursor: bool,
    low_latency: bool,
    gpu_priority: bool,
    adaptive_fps: bool,
    system_audio: bool,
    mic: bool,
    replay_seconds: String,
    replay_autostart: bool,
    /// Start/stop, pause, save replay: hotkey control values.
    keys: [u16; 3],
}

/// Applies the form to `base`. `Err` is a message for the user; nothing is
/// saved then.
fn apply_form(base: &Config, form: &Form) -> Result<Config, String> {
    let mut c = base.clone();
    let r = &mut c.recording;
    let folder = form.folder.trim();
    r.output_dir = (!folder.is_empty()).then(|| PathBuf::from(folder));
    r.fps = match form.fps.trim().parse::<u32>() {
        Ok(v) if (1..=config::MAX_FPS).contains(&v) => v,
        _ => return Err(format!("Frame rate must be 1-{}.", config::MAX_FPS)),
    };
    r.quality = match form.quality.trim().parse::<u32>() {
        Ok(v) if (1..=100).contains(&v) => v,
        _ => return Err("Quality must be 1-100.".into()),
    };
    r.codec = if form.codec == 1 {
        Codec::Hevc
    } else {
        Codec::H264
    };
    r.cursor = form.cursor;
    r.low_latency = form.low_latency;
    r.gpu_priority = form.gpu_priority;
    r.adaptive_fps = form.adaptive_fps;
    r.system_audio = form.system_audio;
    r.mic = form.mic;
    c.replay.seconds = match form.replay_seconds.trim().parse::<u32>() {
        Ok(v) if (5..=config::MAX_REPLAY_SECONDS).contains(&v) => v,
        _ => {
            return Err(format!(
                "Replay length must be 5-{} seconds.",
                config::MAX_REPLAY_SECONDS
            ))
        }
    };
    c.replay.enabled = form.replay_autostart;

    let names = ["Start / stop", "Pause / resume", "Save replay"];
    let mut keys = Vec::with_capacity(3);
    for (name, word) in names.iter().zip(form.keys) {
        let Some(h) = from_control(word) else {
            return Err(format!("{name}: press a key combination."));
        };
        // Round-trip through the text form: applies the same rules as the
        // settings file (needs Ctrl/Alt/Win, known key).
        let text = h.to_string();
        if let Err(e) = text.parse::<Hotkey>() {
            return Err(format!("{name}: {e}."));
        }
        keys.push(text);
    }
    if keys[0] == keys[1] || keys[0] == keys[2] || keys[1] == keys[2] {
        return Err("Each hotkey must be different.".into());
    }
    c.hotkeys.start_stop = keys[0].clone();
    c.hotkeys.pause = keys[1].clone();
    c.hotkeys.save_replay = keys[2].clone();
    Ok(c)
}

/// `1:02:03` or `02:03`.
fn format_duration(d: Duration) -> String {
    let s = d.as_secs();
    let (h, m, s) = (s / 3600, s / 60 % 60, s % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

/// `850 KB`, `12.3 MB`, `1.24 GB`.
fn format_size(bytes: u64) -> String {
    let b = bytes as f64;
    if b >= 1e9 {
        format!("{:.2} GB", b / 1e9)
    } else if b >= 1e6 {
        format!("{:.1} MB", b / 1e6)
    } else {
        format!("{:.0} KB", b / 1e3)
    }
}

/// The Record tab's two status lines: what is happening, and the keys.
/// `size`: the file's size so far; `fps`: frames encoded per second lately.
fn status_lines(st: &UiStatus, size: Option<u64>, fps: Option<f64>) -> (String, String) {
    let mut parts: Vec<String> = Vec::new();
    let head = if st.recording {
        let t = st.elapsed.map(format_duration).unwrap_or_default();
        if st.paused {
            format!("Paused  {t}")
        } else {
            format!("Recording  {t}")
        }
    } else if st.replay_on {
        format!("Replay buffer on: keeps the last {} s", st.replay_seconds)
    } else {
        "Ready".to_string()
    };
    parts.push(head);
    if st.recording {
        if let Some(b) = size {
            parts.push(format_size(b));
        }
    }
    if st.recording || st.replay_on {
        if let Some(f) = fps {
            parts.push(format!("{f:.0} fps"));
        }
        parts.push(format!("{} dropped", st.dropped));
    }
    let line1 = parts.join("   ·   ");

    let mut keys = Vec::new();
    if st.recording {
        keys.push(format!("{} stops", st.key_start_stop));
        keys.push(format!(
            "{} {}",
            st.key_pause,
            if st.paused { "resumes" } else { "pauses" }
        ));
    } else {
        keys.push(format!("{} starts recording", st.key_start_stop));
    }
    if st.replay_on {
        keys.push(format!("{} saves the replay", st.key_save_replay));
    }
    (line1, keys.join("   ·   "))
}

// ---------------------------------------------------------------------------
// Window
// ---------------------------------------------------------------------------

struct Ui {
    hwnd: HWND,
    font: HFONT,
    bold: HFONT,
    path: Option<PathBuf>,
    tab: Tab,
    /// Every control with the tabs it shows on (bit per tab).
    controls: Vec<(u8, HWND)>,
    /// The source list's entries: `None` = whole display (or the chosen
    /// window, not open right now).
    sources: Vec<Option<WindowInfo>>,
    /// The source settings the list was built for.
    sources_for: Option<(SourceKind, String, String)>,
    /// What the chosen source resolves to for the preview.
    preview_source: PreviewSource,
    preview: Option<Preview>,
    /// A stopped preview whose thread may still be finishing.
    stopped: Option<Preview>,
    /// The "Show preview" checkbox.
    preview_on: bool,
    /// Turned off by a recording start: turn back on when it stops.
    restore_preview: bool,
    /// The preview failed for this source: don't retry until it changes.
    preview_failed: Option<PreviewSource>,
    /// A recording or the replay buffer runs (it draws the preview then).
    session: bool,
    /// The preview target last given to the session.
    tap_sent: Option<(isize, (u32, u32))>,
    was_recording: bool,
    last_frames: Option<(u64, Instant)>,
    fps: Option<f64>,
    timer_on: bool,
    active: bool,
    hotkeys_suspended: bool,
    /// Pointer setting last seen from the tray (synced to the checkbox when
    /// the tray menu changes it).
    last_cursor: Option<bool>,
}

/// What a handler asks the tray to do, run after the window state is
/// released (the tray may post back to this window).
enum Effect {
    Command(u32),
    SetSource(Option<WindowInfo>),
    SuspendHotkeys(bool),
    SetPreviewTap(Option<(isize, (u32, u32))>),
    Apply(Box<Config>),
}

thread_local! {
    static UI: RefCell<Option<Ui>> = const { RefCell::new(None) };
    /// The window handle, readable while `UI` is borrowed.
    static MAIN_HWND: Cell<isize> = const { Cell::new(0) };
}

fn with_ui<R>(f: impl FnOnce(&mut Ui) -> R) -> Option<R> {
    UI.with(|u| {
        let mut g = u.try_borrow_mut().ok()?;
        g.as_mut().map(f)
    })
}

fn main_hwnd() -> Option<HWND> {
    let h = MAIN_HWND.with(Cell::get);
    (h != 0).then_some(HWND(h as *mut core::ffi::c_void))
}

fn run_effects(effects: Vec<Effect>) {
    for e in effects {
        match e {
            Effect::Command(c) => tray::ui_command(c),
            Effect::SetSource(w) => tray::ui_set_source(w),
            Effect::SuspendHotkeys(s) => tray::suspend_hotkeys(s),
            Effect::SetPreviewTap(t) => tray::ui_set_preview(t),
            Effect::Apply(c) => tray::apply_settings(*c),
        }
    }
}

/// For the tray's message loop: Tab / Enter / Esc handling. `true` means the
/// message was consumed.
pub fn pre_translate(msg: &MSG) -> bool {
    match main_hwnd() {
        // SAFETY: our window; msg came from GetMessageW.
        Some(h) => unsafe { IsDialogMessageW(h, msg) }.as_bool(),
        None => false,
    }
}

/// Closes the window if open (tray exit).
pub fn close() {
    if let Some(h) = main_hwnd() {
        // SAFETY: our window.
        let _ = unsafe { DestroyWindow(h) };
    }
}

/// The tray's state changed: refresh the window soon (posted, so it is safe
/// while the tray is busy).
pub fn post_refresh() {
    if let Some(h) = main_hwnd() {
        // SAFETY: our window; fails harmlessly if it is gone.
        let _ = unsafe { PostMessageW(h, WM_UI_REFRESH, WPARAM(0), LPARAM(0)) };
    }
}

/// Called before a recording or the replay buffer starts: stops the
/// window's own preview capture and waits (up to 1.5 s) for it to let go
/// of Desktop Duplication, which one process can only hold once. Handles
/// sent messages meanwhile, in case its thread is waiting on this window.
pub fn release_preview() {
    let waiting = with_ui(|u| {
        if let Some(p) = u.preview.take() {
            u.stopped = Some(p.stop());
        }
        u.stopped.as_ref().is_some_and(|p| !p.finished())
    });
    if waiting != Some(true) {
        return;
    }
    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_millis(1500) {
        if with_ui(|u| u.stopped.as_ref().is_none_or(Preview::finished)) != Some(false) {
            break;
        }
        let mut m = MSG::default();
        // SAFETY: valid out-pointer; PM_NOREMOVE only delivers sent messages.
        let _ = unsafe { PeekMessageW(&mut m, HWND::default(), 0, 0, PM_NOREMOVE) };
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Opens the window on `tab` (or brings it forward there). `false` if it
/// could not be created.
pub fn open(cfg: &Config, path: Option<PathBuf>, tab: Tab) -> bool {
    if let Some(h) = main_hwnd() {
        select_tab(h, tab);
        // SAFETY: our window.
        unsafe {
            let _ = ShowWindow(h, SW_RESTORE);
            let _ = SetForegroundWindow(h);
        }
        return true;
    }
    match create(cfg, path, tab) {
        Ok(h) => {
            post_refresh();
            // SAFETY: our window. The first ShowWindow of a process takes the
            // launcher's show flag (hidden when started hidden): show twice.
            unsafe {
                let _ = ShowWindow(h, SW_SHOW);
                let _ = ShowWindow(h, SW_SHOW);
                let _ = SetForegroundWindow(h);
            }
            info!("main window opened");
            true
        }
        Err(e) => {
            warn!(error = %e, "could not open the main window");
            false
        }
    }
}

fn create(cfg: &Config, path: Option<PathBuf>, tab: Tab) -> windows::core::Result<HWND> {
    // SAFETY: module handle of this exe; class/window creation with static
    // strings; the window is ours until WM_DESTROY.
    unsafe {
        let icc = INITCOMMONCONTROLSEX {
            dwSize: std::mem::size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_HOTKEY_CLASS | ICC_TAB_CLASSES,
        };
        let _ = InitCommonControlsEx(&icc);
        let instance = GetModuleHandleW(None)?;
        let class = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wndproc),
            hInstance: instance.into(),
            lpszClassName: CLASS,
            hbrBackground: GetSysColorBrush(COLOR_BTNFACE),
            hIcon: crate::tray::window_icon(GetSystemMetrics(SM_CXICON)),
            hIconSm: crate::tray::window_icon(GetSystemMetrics(SM_CXSMICON)),
            ..Default::default()
        };
        // Fails harmlessly if already registered (second open).
        RegisterClassExW(&class);

        let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX;
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            CLASS,
            w!("khraycorder"),
            style,
            0,
            0,
            100,
            100,
            HWND::default(),
            HMENU::default(),
            instance,
            None,
        )?;

        // Size and controls in DPI-scaled units.
        let dpi = GetDpiForWindow(hwnd).max(96);
        let s = |v: i32| v * dpi as i32 / 96;
        let mut r = RECT {
            left: 0,
            top: 0,
            right: s(CLIENT_W),
            bottom: s(CLIENT_H),
        };
        let _ = AdjustWindowRectExForDpi(&mut r, style, BOOL::from(false), WINDOW_EX_STYLE(0), dpi);
        let (ww, wh) = (r.right - r.left, r.bottom - r.top);
        let (sw, sh) = (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN));
        let _ = SetWindowPos(
            hwnd,
            HWND::default(),
            (sw - ww) / 2,
            (sh - wh) / 2,
            ww,
            wh,
            SWP_NOZORDER,
        );

        let font = message_font(dpi, false);
        let bold = message_font(dpi, true);
        let mut controls: Vec<(u8, HWND)> = Vec::new();
        let mut add = |tabs: u8,
                       class: PCWSTR,
                       text: &str,
                       style: u32,
                       ex: u32,
                       id: i32,
                       (x, y, w_, h): (i32, i32, i32, i32)|
         -> Option<HWND> {
            let text = HSTRING::from(text);
            let c = CreateWindowExW(
                WINDOW_EX_STYLE(ex),
                class,
                &text,
                WINDOW_STYLE(WS_CHILD | style),
                s(x),
                s(y),
                s(w_),
                s(h),
                hwnd,
                HMENU(id as isize as *mut core::ffi::c_void),
                instance,
                None,
            )
            .ok()?;
            SendMessageW(c, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(1));
            controls.push((tabs, c));
            Some(c)
        };
        let all = 0b11111;
        let rec = Tab::Record.bit();
        let video = Tab::Video.bit();
        let audio = Tab::Audio.bit();
        let replay = Tab::Replay.bit();
        let hk = Tab::Hotkeys.bit();
        let label = |add: &mut AddControl, tabs: u8, text: &str, y: i32| {
            add(tabs, w!("STATIC"), text, 0, 0, 0, (16, y + 4, 150, 20));
        };

        // Tabs: a strip at the top; the pages are drawn on the window itself.
        if let Some(t) = add(
            all,
            w!("SysTabControl32"),
            "",
            WS_TABSTOP | WS_CLIPSIBLINGS,
            0,
            ID_TAB,
            (8, 8, CLIENT_W - 16, 28),
        ) {
            for (i, tb) in Tab::ALL.iter().enumerate() {
                let mut text: Vec<u16> = tb.label().encode_utf16().chain([0]).collect();
                let item = TCITEMW {
                    mask: TCIF_TEXT,
                    pszText: PWSTR(text.as_mut_ptr()),
                    ..Default::default()
                };
                SendMessageW(
                    t,
                    TCM_INSERTITEMW,
                    WPARAM(i),
                    LPARAM(&item as *const TCITEMW as isize),
                );
            }
        }

        // --- Record tab ---
        label(&mut add, rec, "Record", 44);
        if let Some(c) = add(
            rec,
            w!("COMBOBOX"),
            "",
            WS_TABSTOP | WS_VSCROLL | CBS_DROPDOWNLIST,
            0,
            ID_SOURCE,
            (80, 44, 424, 300),
        ) {
            SendMessageW(c, CB_SETDROPPEDWIDTH, WPARAM(s(424) as usize), LPARAM(0));
        }
        add(
            rec,
            w!("STATIC"),
            "",
            SS_BLACKRECT,
            0,
            ID_PREVIEW,
            PREVIEW_BOX,
        );
        add(
            rec,
            w!("BUTTON"),
            "Show preview",
            WS_TABSTOP | BS_AUTOCHECKBOX,
            0,
            ID_PREVIEW_ON,
            (16, 360, 130, 22),
        );
        add(
            rec,
            w!("STATIC"),
            "Turns off while recording (turn it back on if you like).",
            SS_ENDELLIPSIS,
            0,
            ID_PREVIEW_NOTE,
            (150, 363, 354, 20),
        );
        add(
            rec,
            w!("BUTTON"),
            "Start recording",
            WS_TABSTOP,
            0,
            ID_RECORD,
            (16, 394, 160, 34),
        );
        add(
            rec,
            w!("BUTTON"),
            "Pause",
            WS_TABSTOP,
            0,
            ID_PAUSE,
            (184, 394, 100, 34),
        );
        add(
            rec,
            w!("BUTTON"),
            "Replay buffer",
            WS_TABSTOP | BS_AUTOCHECKBOX | BS_PUSHLIKE,
            0,
            ID_REPLAY,
            (292, 394, 110, 34),
        );
        add(
            rec,
            w!("BUTTON"),
            "Save replay",
            WS_TABSTOP,
            0,
            ID_SAVE_REPLAY,
            (410, 394, 94, 34),
        );
        if let Some(c) = add(
            rec,
            w!("STATIC"),
            "Ready",
            SS_ENDELLIPSIS,
            0,
            ID_REC_STATUS,
            (16, 442, 488, 22),
        ) {
            SendMessageW(c, WM_SETFONT, WPARAM(bold.0 as usize), LPARAM(1));
        }
        add(
            rec,
            w!("STATIC"),
            "",
            SS_ENDELLIPSIS,
            0,
            ID_REC_KEYS,
            (16, 466, 488, 20),
        );
        add(
            rec,
            w!("BUTTON"),
            "Open recordings folder",
            WS_TABSTOP,
            0,
            ID_OPEN_FOLDER,
            (16, 500, 180, 28),
        );

        // --- Video tab ---
        let r = &cfg.recording;
        let mut y = 52;
        label(&mut add, video, "Recordings folder", y);
        let folder = r
            .output_dir
            .as_ref()
            .map_or_else(String::new, |p| p.display().to_string());
        add(
            video,
            w!("EDIT"),
            &folder,
            WS_TABSTOP | ES_AUTOHSCROLL,
            WS_EX_CLIENTEDGE,
            ID_FOLDER,
            (170, y, 250, 24),
        );
        add(
            video,
            w!("BUTTON"),
            "Browse…",
            WS_TABSTOP,
            0,
            ID_BROWSE,
            (426, y, 78, 24),
        );
        y += 24;
        add(
            video,
            w!("STATIC"),
            "Empty = your Videos folder",
            0,
            0,
            0,
            (170, y + 4, 300, 20),
        );
        y += 32;
        label(&mut add, video, "Frame rate cap", y);
        add(
            video,
            w!("EDIT"),
            &r.fps.to_string(),
            WS_TABSTOP | ES_NUMBER,
            WS_EX_CLIENTEDGE,
            ID_FPS,
            (170, y, 60, 24),
        );
        add(
            video,
            w!("STATIC"),
            "fps (1-240)",
            0,
            0,
            0,
            (238, y + 4, 200, 20),
        );
        y += 32;
        label(&mut add, video, "Quality", y);
        add(
            video,
            w!("EDIT"),
            &r.quality.to_string(),
            WS_TABSTOP | ES_NUMBER,
            WS_EX_CLIENTEDGE,
            ID_QUALITY,
            (170, y, 60, 24),
        );
        add(
            video,
            w!("STATIC"),
            "1-100 (higher: sharper, bigger files)",
            0,
            0,
            0,
            (238, y + 4, 266, 20),
        );
        y += 32;
        label(&mut add, video, "Codec", y);
        add(
            video,
            w!("COMBOBOX"),
            "",
            WS_TABSTOP | WS_VSCROLL | CBS_DROPDOWNLIST,
            0,
            ID_CODEC,
            (170, y, 250, 200),
        );
        y += 36;
        add(
            video,
            w!("BUTTON"),
            "Draw the mouse pointer",
            WS_TABSTOP | BS_AUTOCHECKBOX,
            0,
            ID_CURSOR,
            (170, y, 330, 22),
        );
        y += 26;
        add(
            video,
            w!("BUTTON"),
            "Low-latency encoder (can limit to ~33 fps)",
            WS_TABSTOP | BS_AUTOCHECKBOX,
            0,
            ID_LOW_LATENCY,
            (170, y, 330, 22),
        );
        y += 26;
        add(
            video,
            w!("BUTTON"),
            "Raise GPU priority while recording (experimental)",
            WS_TABSTOP | BS_AUTOCHECKBOX,
            0,
            ID_GPU_PRIORITY,
            (170, y, 334, 22),
        );
        y += 26;
        add(
            video,
            w!("BUTTON"),
            "Lower the frame rate when the encoder falls behind",
            WS_TABSTOP | BS_AUTOCHECKBOX,
            0,
            ID_ADAPTIVE_FPS,
            (170, y, 334, 22),
        );

        // --- Audio tab ---
        add(
            audio,
            w!("BUTTON"),
            "Record system audio (what you hear)",
            WS_TABSTOP | BS_AUTOCHECKBOX,
            0,
            ID_SYSAUDIO,
            (16, 52, 400, 22),
        );
        add(
            audio,
            w!("BUTTON"),
            "Record the microphone",
            WS_TABSTOP | BS_AUTOCHECKBOX,
            0,
            ID_MIC,
            (16, 78, 400, 22),
        );

        // --- Replay tab ---
        label(&mut add, replay, "Replay length", 52);
        add(
            replay,
            w!("EDIT"),
            &cfg.replay.seconds.to_string(),
            WS_TABSTOP | ES_NUMBER,
            WS_EX_CLIENTEDGE,
            ID_REPLAY_SECONDS,
            (170, 52, 60, 24),
        );
        add(
            replay,
            w!("STATIC"),
            "seconds saved by the replay hotkey",
            0,
            0,
            0,
            (238, 56, 266, 20),
        );
        add(
            replay,
            w!("BUTTON"),
            "Start the replay buffer with the tray",
            WS_TABSTOP | BS_AUTOCHECKBOX,
            0,
            ID_REPLAY_AUTOSTART,
            (170, 84, 330, 22),
        );

        // --- Hotkeys tab ---
        add(
            hk,
            w!("STATIC"),
            "Click a box, then press the keys. Hotkeys are paused while this tab is open.",
            0,
            0,
            0,
            (16, 52, 488, 36),
        );
        for (i, (text, id)) in [
            ("Start / stop", ID_HK_START),
            ("Pause / resume", ID_HK_PAUSE),
            ("Save replay", ID_HK_REPLAY),
        ]
        .into_iter()
        .enumerate()
        {
            let y = 96 + i as i32 * 32;
            label(&mut add, hk, text, y);
            add(
                hk,
                w!("msctls_hotkey32"),
                "",
                WS_TABSTOP,
                WS_EX_CLIENTEDGE,
                id,
                (170, y, 200, 24),
            );
        }

        // --- Settings footer ---
        add(
            SETTINGS_TABS,
            w!("STATIC"),
            "Recording settings apply to the next recording.",
            0,
            0,
            ID_STATUS,
            (16, 488, 388, 40),
        );
        add(
            SETTINGS_TABS,
            w!("BUTTON"),
            "Save",
            WS_TABSTOP | BS_DEFPUSHBUTTON,
            0,
            IDOK,
            (414, 496, 90, 28),
        );

        fill_settings(hwnd, cfg);

        UI.with(|u| {
            *u.borrow_mut() = Some(Ui {
                hwnd,
                font,
                bold,
                path,
                tab: Tab::Record,
                controls,
                sources: Vec::new(),
                sources_for: None,
                preview_source: PreviewSource::Display,
                preview: None,
                stopped: None,
                preview_on: true, // shown before recording by default
                restore_preview: false,
                preview_failed: None,
                session: false,
                tap_sent: None,
                was_recording: false,
                last_frames: None,
                fps: None,
                timer_on: false,
                active: true,
                hotkeys_suspended: false,
                last_cursor: Some(r.cursor),
            })
        });
        MAIN_HWND.with(|h| h.set(hwnd.0 as isize));
        set_check(hwnd, ID_PREVIEW_ON, true);
        select_tab(hwnd, tab);
        Ok(hwnd)
    }
}

/// Puts the settings into the settings tabs' controls.
fn fill_settings(hwnd: HWND, cfg: &Config) {
    let r = &cfg.recording;
    // SAFETY: our window and children; strings outlive each call.
    unsafe {
        if let Ok(combo) = GetDlgItem(hwnd, ID_CODEC) {
            SendMessageW(combo, CB_RESETCONTENT, WPARAM(0), LPARAM(0));
            for name in [
                w!("H.264 (recommended: light on the GPU)"),
                w!("HEVC (smaller files, much more GPU)"),
            ] {
                SendMessageW(
                    combo,
                    CB_ADDSTRING,
                    WPARAM(0),
                    LPARAM(name.as_ptr() as isize),
                );
            }
            let sel = usize::from(r.codec == Codec::Hevc);
            SendMessageW(combo, CB_SETCURSEL, WPARAM(sel), LPARAM(0));
        }
    }
    for (id, on) in [
        (ID_CURSOR, r.cursor),
        (ID_LOW_LATENCY, r.low_latency),
        (ID_GPU_PRIORITY, r.gpu_priority),
        (ID_ADAPTIVE_FPS, r.adaptive_fps),
        (ID_SYSAUDIO, r.system_audio),
        (ID_MIC, r.mic),
        (ID_REPLAY_AUTOSTART, cfg.replay.enabled),
    ] {
        set_check(hwnd, id, on);
    }
    let mut warnings = Vec::new();
    let keys = cfg.hotkeys.parsed(&mut warnings);
    let mut dropped_win = false;
    for (id, key) in [
        (ID_HK_START, keys.start_stop),
        (ID_HK_PAUSE, keys.pause),
        (ID_HK_REPLAY, keys.save_replay),
    ] {
        // SAFETY: our window and child.
        unsafe {
            if let Ok(c) = GetDlgItem(hwnd, id) {
                // A plain letter or Shift+letter becomes Ctrl+Alt+letter as
                // it is typed (the settings rules would refuse it anyway).
                SendMessageW(
                    c,
                    HKM_SETRULES,
                    WPARAM(HKCOMB_NONE | HKCOMB_S),
                    LPARAM((HOTKEYF_CONTROL | HOTKEYF_ALT) as isize),
                );
                let (word, win) = to_control(key);
                dropped_win |= win;
                SendMessageW(c, HKM_SETHOTKEY, WPARAM(word as usize), LPARAM(0));
            }
        }
    }
    if dropped_win {
        set_text(hwnd, ID_STATUS, "A hotkey uses the Win key, which these boxes can't show: saving replaces it. To keep it, edit config.toml instead.");
    }
}

/// The system message font at `dpi` (what dialogs use), optionally bold.
fn message_font(dpi: u32, bold: bool) -> HFONT {
    let mut ncm = NONCLIENTMETRICSW {
        cbSize: std::mem::size_of::<NONCLIENTMETRICSW>() as u32,
        ..Default::default()
    };
    // SAFETY: ncm has cbSize set; the font is deleted in WM_DESTROY.
    unsafe {
        let _ = SystemParametersInfoForDpi(
            SPI_GETNONCLIENTMETRICS.0,
            ncm.cbSize,
            Some((&mut ncm as *mut NONCLIENTMETRICSW).cast()),
            0,
            dpi,
        );
        if bold {
            ncm.lfMessageFont.lfWeight = 700;
        }
        CreateFontIndirectW(&ncm.lfMessageFont)
    }
}

fn child(hwnd: HWND, id: i32) -> Option<HWND> {
    // SAFETY: our window.
    unsafe { GetDlgItem(hwnd, id) }.ok()
}

fn set_text(hwnd: HWND, id: i32, text: &str) {
    if let Some(c) = child(hwnd, id) {
        // Only when it changed: avoids flicker on the 1 s refresh.
        if text_of(hwnd, id) != text {
            // SAFETY: our child.
            let _ = unsafe { SetWindowTextW(c, &HSTRING::from(text)) };
        }
    }
}

fn set_check(hwnd: HWND, id: i32, on: bool) {
    if let Some(c) = child(hwnd, id) {
        // SAFETY: our child.
        unsafe { SendMessageW(c, BM_SETCHECK, WPARAM(usize::from(on)), LPARAM(0)) };
    }
}

fn enable(hwnd: HWND, id: i32, on: bool) {
    if let Some(c) = child(hwnd, id) {
        // SAFETY: our child.
        let _ = unsafe { EnableWindow(c, BOOL::from(on)) };
    }
}

fn text_of(hwnd: HWND, id: i32) -> String {
    let Some(c) = child(hwnd, id) else {
        return String::new();
    };
    // SAFETY: our child; buffer sized from the text length.
    unsafe {
        let len = GetWindowTextLengthW(c).max(0) as usize;
        let mut buf = vec![0u16; len + 1];
        let n = GetWindowTextW(c, &mut buf).max(0) as usize;
        String::from_utf16_lossy(&buf[..n])
    }
}

fn send(hwnd: HWND, id: i32, msg: u32) -> isize {
    // SAFETY: our child.
    child(hwnd, id).map_or(0, |c| unsafe {
        SendMessageW(c, msg, WPARAM(0), LPARAM(0)).0
    })
}

fn read_form(hwnd: HWND) -> Form {
    Form {
        folder: text_of(hwnd, ID_FOLDER),
        fps: text_of(hwnd, ID_FPS),
        quality: text_of(hwnd, ID_QUALITY),
        codec: send(hwnd, ID_CODEC, CB_GETCURSEL) as i32,
        cursor: send(hwnd, ID_CURSOR, BM_GETCHECK) == 1,
        low_latency: send(hwnd, ID_LOW_LATENCY, BM_GETCHECK) == 1,
        gpu_priority: send(hwnd, ID_GPU_PRIORITY, BM_GETCHECK) == 1,
        adaptive_fps: send(hwnd, ID_ADAPTIVE_FPS, BM_GETCHECK) == 1,
        system_audio: send(hwnd, ID_SYSAUDIO, BM_GETCHECK) == 1,
        mic: send(hwnd, ID_MIC, BM_GETCHECK) == 1,
        replay_seconds: text_of(hwnd, ID_REPLAY_SECONDS),
        replay_autostart: send(hwnd, ID_REPLAY_AUTOSTART, BM_GETCHECK) == 1,
        keys: [
            send(hwnd, ID_HK_START, HKM_GETHOTKEY) as u16,
            send(hwnd, ID_HK_PAUSE, HKM_GETHOTKEY) as u16,
            send(hwnd, ID_HK_REPLAY, HKM_GETHOTKEY) as u16,
        ],
    }
}

/// Shows `tab`'s controls and hides the rest.
fn select_tab(hwnd: HWND, tab: Tab) {
    info!(?tab, "tab selected");
    if let Some(t) = child(hwnd, ID_TAB) {
        // SAFETY: our child.
        unsafe { SendMessageW(t, TCM_SETCURSEL, WPARAM(tab.index()), LPARAM(0)) };
    }
    let effects = with_ui(|u| {
        u.tab = tab;
        for &(tabs, c) in &u.controls {
            let show = tabs & tab.bit() != 0;
            // SAFETY: our child.
            unsafe {
                let _ = ShowWindow(c, if show { SW_SHOW } else { SW_HIDE });
            }
        }
        u.hotkey_effects()
    })
    .unwrap_or_default();
    run_effects(effects);
    refresh();
}

impl Ui {
    /// Hotkeys are released only while the Hotkeys tab is in front.
    fn hotkey_effects(&mut self) -> Vec<Effect> {
        let want = self.active && self.tab == Tab::Hotkeys;
        if want == self.hotkeys_suspended {
            return Vec::new();
        }
        self.hotkeys_suspended = want;
        vec![Effect::SuspendHotkeys(want)]
    }

    fn visible(&self) -> bool {
        // SAFETY: our window.
        unsafe { IsWindowVisible(self.hwnd).as_bool() && !IsIconic(self.hwnd).as_bool() }
    }

    /// Rebuilds the source list (only when opened, or when the source
    /// setting changed): the whole display, then the open windows.
    fn fill_sources(&mut self, st: &UiStatus) {
        let own = std::process::id();
        let windows: Vec<WindowInfo> = capture::wgc::list_windows()
            .into_iter()
            // Minimised windows too: a fullscreen game minimises itself when
            // you alt-tab to this window. Capture starts when it is restored.
            .filter(|w| w.process_id != own)
            .collect();
        let chosen = (st.source == SourceKind::Window)
            .then(|| capture::window::find_saved(&windows, &st.window_exe, &st.window_title))
            .flatten()
            .map(|w| w.handle);
        let mut labels = vec!["Whole display".to_string()];
        self.sources = vec![None];
        let mut sel = 0;
        if st.source == SourceKind::Window && chosen.is_none() {
            labels.push(format!(
                "{} (not open: whole display)",
                tray::window_label(&st.window_title, &st.window_exe).replace("&&", "&")
            ));
            self.sources.push(None);
            sel = 1;
        }
        for w in windows {
            if Some(w.handle) == chosen {
                sel = self.sources.len();
            }
            labels.push(tray::list_label(&w).replace("&&", "&"));
            self.sources.push(Some(w));
        }
        self.preview_source = chosen.map_or(PreviewSource::Display, PreviewSource::Window);
        self.sources_for = Some(source_key(st));
        if let Some(c) = child(self.hwnd, ID_SOURCE) {
            // SAFETY: our child; strings outlive each call.
            unsafe {
                SendMessageW(c, CB_RESETCONTENT, WPARAM(0), LPARAM(0));
                for l in &labels {
                    let h = HSTRING::from(l.as_str());
                    SendMessageW(c, CB_ADDSTRING, WPARAM(0), LPARAM(h.as_ptr() as isize));
                }
                SendMessageW(c, CB_SETCURSEL, WPARAM(sel), LPARAM(0));
            }
        }
    }

    /// The preview box: its window handle and client size (even, pixels).
    fn preview_target(&self) -> Option<(HWND, (u32, u32))> {
        let target = child(self.hwnd, ID_PREVIEW)?;
        let mut rc = RECT::default();
        // SAFETY: our child; rc is a valid out-pointer.
        let _ = unsafe { GetClientRect(target, &mut rc) };
        Some((
            target,
            (
                (rc.right.max(2) as u32) & !1,
                (rc.bottom.max(2) as u32) & !1,
            ),
        ))
    }

    /// Starts or stops the preview to match the checkbox, visibility and
    /// source. While a recording or the replay buffer runs, the session
    /// draws it from its own frames (a second Desktop Duplication in the
    /// same process fails); otherwise a preview capture of its own does.
    fn sync_preview(&mut self) -> Vec<Effect> {
        let shown = self.preview_on && self.visible() && self.tab == Tab::Record;
        if self.session {
            if let Some(p) = self.preview.take() {
                self.stopped = Some(p.stop());
            }
            let tap = shown
                .then(|| self.preview_target())
                .flatten()
                .map(|(h, size)| (h.0 as isize, size));
            if tap != self.tap_sent {
                self.tap_sent = tap;
                return vec![Effect::SetPreviewTap(tap)];
            }
            return Vec::new();
        }
        self.tap_sent = None; // the session (and its preview) is gone
        let want = shown && self.preview_failed != Some(self.preview_source);
        if let Some(p) = &self.preview {
            if p.failed() {
                self.preview_failed = Some(self.preview_source);
                let p = self.preview.take().map(Preview::stop);
                self.stopped = p.or(self.stopped.take());
                set_text(
                    self.hwnd,
                    ID_PREVIEW_NOTE,
                    "Preview unavailable for this source right now.",
                );
                return Vec::new();
            }
        }
        if want && self.preview.is_none() {
            let Some((target, size)) = self.preview_target() else {
                return Vec::new();
            };
            let prev = self
                .preview
                .take()
                .map(Preview::stop)
                .or(self.stopped.take());
            self.preview = Some(Preview::start(target, size, self.preview_source, prev));
        } else if !want {
            if let Some(p) = self.preview.take() {
                self.stopped = Some(p.stop());
            }
        }
        Vec::new()
    }

    /// The source changed: restart a running preview on the new one.
    fn restart_preview(&mut self) -> Vec<Effect> {
        if let Some(p) = self.preview.take() {
            self.stopped = Some(p.stop());
        }
        self.preview_failed = None;
        self.sync_preview()
    }

    fn update(&mut self, st: &UiStatus) -> Vec<Effect> {
        let hwnd = self.hwnd;
        self.session = st.recording || st.replay_on;
        let src_now = source_key(st);
        if self.sources_for.as_ref() != Some(&src_now) {
            self.fill_sources(st);
            self.preview_failed = None;
            if let Some(p) = self.preview.take() {
                self.stopped = Some(p.stop());
            }
        }

        // Preview: off when recording starts, back on when it stops.
        if st.recording && !self.was_recording {
            if self.preview_on {
                self.preview_on = false;
                self.restore_preview = true;
                set_check(hwnd, ID_PREVIEW_ON, false);
            }
            self.last_frames = None;
        } else if !st.recording && self.was_recording && self.restore_preview {
            self.preview_on = true;
            self.restore_preview = false;
            set_check(hwnd, ID_PREVIEW_ON, true);
        }
        self.was_recording = st.recording;
        let effects = self.sync_preview();
        if self.preview_failed.is_none() {
            set_text(
                hwnd,
                ID_PREVIEW_NOTE,
                "Turns off while recording (turn it back on if you like).",
            );
        }

        // Frames per second from the encoder counter.
        let now = Instant::now();
        if st.recording || st.replay_on {
            if let Some((f0, t0)) = self.last_frames {
                let dt = now.duration_since(t0).as_secs_f64();
                if dt >= 0.5 {
                    self.fps = Some(st.frames.saturating_sub(f0) as f64 / dt);
                    self.last_frames = Some((st.frames, now));
                }
            } else {
                self.last_frames = Some((st.frames, now));
            }
        } else {
            self.last_frames = None;
            self.fps = None;
        }

        let size = st
            .file
            .as_deref()
            .and_then(|p| std::fs::metadata(p).ok())
            .map(|m| m.len());
        let (line1, line2) = status_lines(st, size, self.fps);
        set_text(hwnd, ID_REC_STATUS, &line1);
        set_text(hwnd, ID_REC_KEYS, &line2);
        set_text(
            hwnd,
            ID_RECORD,
            if st.recording {
                "Stop recording"
            } else {
                "Start recording"
            },
        );
        set_text(
            hwnd,
            ID_PAUSE,
            if st.recording && st.paused {
                "Resume"
            } else {
                "Pause"
            },
        );
        enable(hwnd, ID_PAUSE, st.recording);
        set_check(hwnd, ID_REPLAY, st.replay_on);
        enable(hwnd, ID_SAVE_REPLAY, st.replay_on);

        // The tray menu changed the pointer setting: show it.
        if self.last_cursor != Some(st.cursor) {
            set_check(hwnd, ID_CURSOR, st.cursor);
            self.last_cursor = Some(st.cursor);
        }

        // Tick once a second only while there is something live to show.
        let want_timer = self.visible() && (st.recording || st.replay_on || self.preview.is_some());
        if want_timer != self.timer_on {
            // SAFETY: our window and timer id.
            unsafe {
                if want_timer {
                    SetTimer(hwnd, TIMER_STATUS, 1000, None);
                } else {
                    let _ = KillTimer(hwnd, TIMER_STATUS);
                }
            }
            self.timer_on = want_timer;
        }
        effects
    }
}

/// The source setting as far as it matters: the window names only count
/// in window mode (the config keeps them when switching to the display).
fn source_key(st: &UiStatus) -> (SourceKind, String, String) {
    match st.source {
        SourceKind::Display => (SourceKind::Display, String::new(), String::new()),
        SourceKind::Window => (
            SourceKind::Window,
            st.window_exe.clone(),
            st.window_title.clone(),
        ),
    }
}

/// Reads the tray's state and updates the window.
fn refresh() {
    let Some(st) = tray::ui_status() else {
        return;
    };
    let effects = with_ui(|u| u.update(&st)).unwrap_or_default();
    run_effects(effects);
}

fn save(hwnd: HWND) -> Vec<Effect> {
    let Some(path) = with_ui(|u| u.path.clone()) else {
        return Vec::new();
    };
    // The file, not what the window opened with: the tray saves the source
    // and pointer choices there meanwhile.
    let base = path
        .as_deref()
        .map_or_else(Config::default, |p| Config::load(p).0);
    let new = match apply_form(&base, &read_form(hwnd)) {
        Ok(c) => c,
        Err(msg) => {
            set_text(hwnd, ID_STATUS, &msg);
            return Vec::new();
        }
    };
    let Some(path) = path else {
        set_text(
            hwnd,
            ID_STATUS,
            "Can't save: the APPDATA folder is unknown.",
        );
        return Vec::new();
    };
    if let Some(dir) = &new.recording.output_dir {
        if let Err(e) = std::fs::create_dir_all(dir) {
            set_text(hwnd, ID_STATUS, &format!("Can't use that folder: {e}"));
            return Vec::new();
        }
    }
    if let Err(e) = new.save(&path) {
        set_text(hwnd, ID_STATUS, &format!("Can't save: {e}"));
        return Vec::new();
    }
    info!(path = %path.display(), "settings saved");
    set_text(
        hwnd,
        ID_STATUS,
        "Saved. Recording settings apply to the next recording.",
    );
    with_ui(|u| u.last_cursor = Some(new.recording.cursor));
    vec![Effect::Apply(Box::new(new))]
}

/// Shows the folder picker (modal: runs its own message loop, so no state
/// borrow is held) and puts the choice in the folder box.
fn browse(hwnd: HWND) {
    let current = text_of(hwnd, ID_FOLDER);
    // SAFETY: COM is initialised (STA) on this thread by the tray; returned
    // strings are freed with CoTaskMemFree.
    let chosen = unsafe {
        (|| -> windows::core::Result<Option<String>> {
            let dlg: IFileOpenDialog =
                CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
            dlg.SetOptions(dlg.GetOptions()? | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM)?;
            dlg.SetTitle(w!("Recordings folder"))?;
            if !current.trim().is_empty() {
                if let Ok(item) = SHCreateItemFromParsingName::<_, _, IShellItem>(
                    &HSTRING::from(current.trim()),
                    None,
                ) {
                    let _ = dlg.SetFolder(&item);
                }
            }
            if dlg.Show(hwnd).is_err() {
                return Ok(None); // cancelled
            }
            let p = dlg.GetResult()?.GetDisplayName(SIGDN_FILESYSPATH)?;
            let s = p.to_string().ok();
            CoTaskMemFree(Some(p.0 as *const _));
            Ok(s)
        })()
    };
    match chosen {
        Ok(Some(dir)) => set_text(hwnd, ID_FOLDER, &dir),
        Ok(None) => {}
        Err(e) => set_text(hwnd, ID_STATUS, &format!("Folder picker failed: {e}")),
    }
}

fn on_command(hwnd: HWND, id: i32, code: u32) {
    let mut effects = Vec::new();
    match (id, code) {
        (ID_RECORD, BN_CLICKED) => effects.push(Effect::Command(tray::CMD_START_STOP)),
        (ID_PAUSE, BN_CLICKED) => effects.push(Effect::Command(tray::CMD_PAUSE)),
        (ID_REPLAY, BN_CLICKED) => effects.push(Effect::Command(tray::CMD_REPLAY)),
        (ID_SAVE_REPLAY, BN_CLICKED) => effects.push(Effect::Command(tray::CMD_SAVE_REPLAY)),
        (ID_OPEN_FOLDER, BN_CLICKED) => effects.push(Effect::Command(tray::CMD_OPEN_FOLDER)),
        (ID_PREVIEW_ON, BN_CLICKED) => {
            let on = send(hwnd, ID_PREVIEW_ON, BM_GETCHECK) == 1;
            effects.extend(
                with_ui(|u| {
                    u.preview_on = on;
                    u.restore_preview = false; // the user decided
                    u.preview_failed = None; // ticking it again retries
                    u.sync_preview()
                })
                .unwrap_or_default(),
            );
        }
        (ID_SOURCE, CBN_DROPDOWN) => {
            // Refresh the window list as it opens.
            if let Some(st) = tray::ui_status() {
                with_ui(|u| u.fill_sources(&st));
            }
        }
        (ID_SOURCE, CBN_SELCHANGE) => {
            let sel = send(hwnd, ID_SOURCE, CB_GETCURSEL);
            let choice = with_ui(|u| {
                let i = usize::try_from(sel).ok()?;
                match u.sources.get(i)? {
                    Some(w) => Some(Some(w.clone())),
                    None if i == 0 => Some(None),
                    None => None, // the "not open" placeholder: no change
                }
            })
            .flatten();
            if let Some(choice) = choice {
                effects.extend(
                    with_ui(|u| {
                        u.preview_source = choice
                            .as_ref()
                            .map_or(PreviewSource::Display, |w| PreviewSource::Window(w.handle));
                        u.sources_for = Some(match &choice {
                            Some(w) => (SourceKind::Window, w.exe.clone(), w.title.clone()),
                            None => (SourceKind::Display, String::new(), String::new()),
                        });
                        u.restart_preview()
                    })
                    .unwrap_or_default(),
                );
                effects.push(Effect::SetSource(choice));
            }
        }
        (IDOK, _) => {
            if with_ui(|u| u.tab != Tab::Record) == Some(true) {
                effects.extend(save(hwnd));
            }
        }
        (IDCANCEL, _) => {
            // SAFETY: our window.
            let _ = unsafe { DestroyWindow(hwnd) };
            return;
        }
        (ID_BROWSE, BN_CLICKED) => browse(hwnd),
        _ => return,
    }
    run_effects(effects);
    refresh();
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_COMMAND => {
            let id = (wparam.0 & 0xFFFF) as i32;
            let code = ((wparam.0 >> 16) & 0xFFFF) as u32;
            on_command(hwnd, id, code);
            LRESULT(0)
        }
        WM_NOTIFY => {
            // SAFETY: WM_NOTIFY's lParam points to an NMHDR (at least).
            let hdr = unsafe { &*(lparam.0 as *const NMHDR) };
            if hdr.idFrom == ID_TAB as usize && hdr.code == TCN_SELCHANGE {
                // SAFETY: the tab control sent this.
                let i = unsafe { SendMessageW(hdr.hwndFrom, TCM_GETCURSEL, WPARAM(0), LPARAM(0)) };
                if let Some(&tab) = usize::try_from(i.0).ok().and_then(|i| Tab::ALL.get(i)) {
                    select_tab(hwnd, tab);
                }
            }
            LRESULT(0)
        }
        WM_TIMER | WM_UI_REFRESH => {
            refresh();
            LRESULT(0)
        }
        WM_SIZE => {
            // Minimised: the preview and the timer stop (refresh sees it);
            // restored: they come back.
            refresh();
            LRESULT(0)
        }
        WM_ACTIVATE => {
            let active = (wparam.0 & 0xFFFF) != WA_INACTIVE;
            let effects = with_ui(|u| {
                u.active = active;
                u.hotkey_effects()
            })
            .unwrap_or_default();
            run_effects(effects);
            // SAFETY: default handling (focus restore).
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_CLOSE => {
            // SAFETY: our window.
            let _ = unsafe { DestroyWindow(hwnd) };
            LRESULT(0)
        }
        WM_DESTROY => {
            MAIN_HWND.with(|h| h.set(0));
            let state = UI.with(|u| u.try_borrow_mut().ok().and_then(|mut u| u.take()));
            let mut effects = Vec::new();
            if let Some(mut u) = state {
                if let Some(p) = u.preview.take() {
                    let _ = p.stop(); // its thread ends on its own
                }
                // SAFETY: our window, timer and fonts; the controls using the
                // fonts are being destroyed.
                unsafe {
                    let _ = KillTimer(hwnd, TIMER_STATUS);
                    let _ = DeleteObject(u.font);
                    let _ = DeleteObject(u.bold);
                }
                if u.hotkeys_suspended {
                    effects.push(Effect::SuspendHotkeys(false));
                }
            }
            run_effects(effects);
            info!("main window closed");
            LRESULT(0)
        }
        // SAFETY: default handling.
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hk(s: &str) -> Hotkey {
        s.parse().unwrap()
    }

    #[test]
    fn control_round_trip() {
        for s in [
            "Ctrl+Alt+R",
            "Ctrl+Shift+F9",
            "Alt+Delete",
            "Ctrl+Alt+Numpad5",
        ] {
            let (word, win) = to_control(hk(s));
            assert!(!win);
            assert_eq!(from_control(word), Some(hk(s)), "{s}");
        }
        // Navigation keys carry the extended flag for the control.
        assert_ne!(to_control(hk("Alt+Delete")).0 >> 8 & HOTKEYF_EXT, 0);
        assert_eq!(to_control(hk("Ctrl+Alt+R")).0 >> 8 & HOTKEYF_EXT, 0);
        // Win can't be shown.
        assert!(to_control(hk("Win+Alt+R")).1);
        assert_eq!(from_control(0), None);
    }

    fn form() -> Form {
        let w = |s: &str| to_control(hk(s)).0;
        Form {
            folder: r"  D:\Clips ".into(),
            fps: "30".into(),
            quality: "80".into(),
            codec: 1,
            cursor: false,
            low_latency: true,
            gpu_priority: true,
            adaptive_fps: false,
            system_audio: true,
            mic: true,
            replay_seconds: "45".into(),
            replay_autostart: true,
            keys: [w("Ctrl+Alt+R"), w("Ctrl+Alt+P"), w("Ctrl+Alt+S")],
        }
    }

    #[test]
    fn valid_form_applies() {
        let c = apply_form(&Config::default(), &form()).unwrap();
        assert_eq!(c.recording.output_dir, Some(PathBuf::from(r"D:\Clips")));
        assert_eq!((c.recording.fps, c.recording.quality), (30, 80));
        assert_eq!(c.recording.codec, Codec::Hevc);
        assert!(!c.recording.cursor && c.recording.mic);
        assert!(c.recording.low_latency);
        assert!(c.recording.gpu_priority);
        assert!(!c.recording.adaptive_fps);
        assert_eq!(c.hotkeys.pause, "Ctrl+Alt+P");
        assert_eq!(c.replay.seconds, 45);
        assert!(c.replay.enabled);
        let mut empty = form();
        empty.folder = "   ".into();
        assert_eq!(
            apply_form(&Config::default(), &empty)
                .unwrap()
                .recording
                .output_dir,
            None
        );
    }

    #[test]
    fn invalid_forms_explain_why() {
        let base = Config::default();
        let mut f = form();
        f.fps = "0".into();
        assert!(apply_form(&base, &f).unwrap_err().contains("Frame rate"));
        let mut f = form();
        f.quality = "".into();
        assert!(apply_form(&base, &f).unwrap_err().contains("Quality"));
        let mut f = form();
        f.replay_seconds = "3".into();
        assert!(apply_form(&base, &f).unwrap_err().contains("Replay length"));
        let mut f = form();
        f.keys[1] = 0;
        assert!(apply_form(&base, &f).unwrap_err().starts_with("Pause"));
        let mut f = form();
        f.keys[2] = f.keys[0];
        assert!(apply_form(&base, &f).unwrap_err().contains("different"));
        let mut f = form();
        f.keys[0] = to_control(Hotkey {
            modifiers: MOD_SHIFT,
            vk: 0x52,
        })
        .0;
        assert!(apply_form(&base, &f).unwrap_err().starts_with("Start"));
    }
}

#[cfg(test)]
mod status_tests {
    use super::*;

    fn st() -> UiStatus {
        UiStatus {
            recording: false,
            paused: false,
            replay_on: false,
            replay_seconds: 30,
            elapsed: None,
            file: None,
            frames: 0,
            dropped: 0,
            key_start_stop: "Ctrl+Alt+R".into(),
            key_pause: "Ctrl+Alt+P".into(),
            key_save_replay: "Ctrl+Alt+S".into(),
            source: SourceKind::Display,
            window_exe: String::new(),
            window_title: String::new(),
            cursor: true,
        }
    }

    #[test]
    fn formats() {
        assert_eq!(format_duration(Duration::from_secs(83)), "01:23");
        assert_eq!(format_duration(Duration::from_secs(3723)), "1:02:03");
        assert_eq!(format_size(850_000), "850 KB");
        assert_eq!(format_size(12_340_000), "12.3 MB");
        assert_eq!(format_size(1_240_000_000), "1.24 GB");
    }

    #[test]
    fn status_text_follows_state() {
        let (l1, l2) = status_lines(&st(), None, None);
        assert_eq!(l1, "Ready");
        assert_eq!(l2, "Ctrl+Alt+R starts recording");

        let mut s = st();
        s.recording = true;
        s.elapsed = Some(Duration::from_secs(65));
        s.dropped = 2;
        let (l1, l2) = status_lines(&s, Some(4_500_000), Some(59.8));
        assert_eq!(
            l1,
            "Recording  01:05   ·   4.5 MB   ·   60 fps   ·   2 dropped"
        );
        assert_eq!(l2, "Ctrl+Alt+R stops   ·   Ctrl+Alt+P pauses");

        s.paused = true;
        s.replay_on = true;
        let (l1, l2) = status_lines(&s, None, None);
        assert!(l1.starts_with("Paused  01:05"), "{l1}");
        assert!(
            l2.contains("Ctrl+Alt+P resumes") && l2.contains("saves the replay"),
            "{l2}"
        );

        let mut r = st();
        r.replay_on = true;
        let (l1, _) = status_lines(&r, None, Some(30.0));
        assert_eq!(
            l1,
            "Replay buffer on: keeps the last 30 s   ·   30 fps   ·   0 dropped"
        );
    }
}
