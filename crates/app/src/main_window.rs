//! The main window: recording controls, live status, source picker and
//! preview on the Record page; the settings on the other pages. Win32
//! controls, drawn by us on the CPU (`paint.rs`), on the tray's UI thread, created when opened from the tray and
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
use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{BOOL, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, EndPaint, InvalidateRect, SetBkColor, SetTextColor, DRAW_TEXT_FORMAT, DT_CENTER,
    DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, HDC, PAINTSTRUCT,
};
use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_INPROC_SERVER};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::{
    GetComboBoxInfo, InitCommonControlsEx, CDDS_PREPAINT, CDIS_DISABLED, CDIS_FOCUS, CDIS_HOT,
    CDIS_SELECTED, CDIS_SHOWKEYBOARDCUES, CDRF_SKIPDEFAULT, COMBOBOXINFO, DRAWITEMSTRUCT,
    ICC_HOTKEY_CLASS, ICC_STANDARD_CLASSES, INITCOMMONCONTROLSEX, NMCUSTOMDRAW,
    NMCUSTOMDRAW_DRAW_STATE_FLAGS, NMHDR, NM_CUSTOMDRAW, ODS_COMBOBOXEDIT, ODS_SELECTED,
};
use windows::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForWindow};
use windows::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, GetFocus};
use windows::Win32::UI::Shell::{
    DefSubclassProc, FileOpenDialog, IFileOpenDialog, IShellItem, SHCreateItemFromParsingName,
    SetWindowSubclass, FOS_FORCEFILESYSTEM, FOS_PICKFOLDERS, SIGDN_FILESYSPATH,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DrawIconEx, GetClientRect, GetDlgCtrlID,
    GetDlgItem, GetSystemMetrics, GetWindowTextLengthW, GetWindowTextW, HideCaret,
    IsDialogMessageW, IsIconic, IsWindowVisible, KillTimer, PeekMessageW, PostMessageW,
    RegisterClassExW, SendMessageW, SetForegroundWindow, SetTimer, SetWindowPos, SetWindowTextW,
    ShowWindow, DI_NORMAL, HMENU, MSG, PM_NOREMOVE, SM_CXICON, SM_CXSCREEN, SM_CXSMICON,
    SM_CYSCREEN, SWP_FRAMECHANGED, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SW_HIDE, SW_RESTORE,
    SW_SHOW, WINDOW_EX_STYLE, WINDOW_STYLE, WM_ACTIVATE, WM_APP, WM_CLOSE, WM_COMMAND,
    WM_CTLCOLOREDIT, WM_CTLCOLORLISTBOX, WM_CTLCOLORSTATIC, WM_DESTROY, WM_DRAWITEM, WM_ERASEBKGND,
    WM_KEYDOWN, WM_KEYUP, WM_KILLFOCUS, WM_NCCALCSIZE, WM_NCPAINT, WM_NOTIFY, WM_PAINT,
    WM_SETFOCUS, WM_SIZE, WM_SYSKEYDOWN, WM_SYSKEYUP, WM_TIMER, WNDCLASSEXW, WS_CAPTION,
    WS_CLIPCHILDREN, WS_MINIMIZEBOX, WS_OVERLAPPED, WS_SYSMENU,
};

use crate::hardware;
use crate::paint::{self, Fill, Theme};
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
/// Labels with their own font or colour; several controls share each.
const ID_HEADING: i32 = 118;
const ID_HINT: i32 = 119;
/// One button per page, in [`Tab::ALL`] order.
const ID_NAV: i32 = 220;
const ID_NAV_LAST: i32 = 224;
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
const ID_REC_TIME: i32 = 213;
const ID_REC_FACTS: i32 = 214;

const TIMER_STATUS: usize = 1;
/// Posted by the tray when its state changed (tray::refresh_icon).
const WM_UI_REFRESH: u32 = WM_APP + 40;

// Control styles and messages (plain values; stable since Windows 95).
const WS_CHILD: u32 = 0x4000_0000;
const WS_TABSTOP: u32 = 0x0001_0000;
const WS_VSCROLL: u32 = 0x0020_0000;
const WS_GROUP: u32 = 0x0002_0000;
const BS_DEFPUSHBUTTON: u32 = 0x1;
const BS_AUTOCHECKBOX: u32 = 0x3;
const BS_AUTORADIOBUTTON: u32 = 0x9;
const BS_PUSHLIKE: u32 = 0x1000;
const ES_AUTOHSCROLL: u32 = 0x80;
const ES_NUMBER: u32 = 0x2000;
const EN_SETFOCUS: u32 = 0x100;
const EN_KILLFOCUS: u32 = 0x200;
const SS_RIGHT: u32 = 0x2;
const SS_BLACKRECT: u32 = 0x4;
const SS_ENDELLIPSIS: u32 = 0x4000;
const CBS_DROPDOWNLIST: u32 = 0x3;
const CBS_OWNERDRAWFIXED: u32 = 0x10;
const CBS_HASSTRINGS: u32 = 0x200;
const BM_GETCHECK: u32 = 0xF0;
const BM_SETCHECK: u32 = 0xF1;
const BN_CLICKED: u32 = 0;
const CB_ADDSTRING: u32 = 0x143;
const CB_GETCURSEL: u32 = 0x147;
const CB_GETLBTEXT: u32 = 0x148;
const CB_GETLBTEXTLEN: u32 = 0x149;
const CB_RESETCONTENT: u32 = 0x14B;
const CB_SETCURSEL: u32 = 0x14E;
const CBN_SELCHANGE: u32 = 1;
const CBN_DROPDOWN: u32 = 7;
const CB_SETITEMHEIGHT: u32 = 0x153;
const WM_SETFONT: u32 = 0x30;
const HKM_SETHOTKEY: u32 = 0x401;
const HKM_GETHOTKEY: u32 = 0x402;
const HKM_SETRULES: u32 = 0x403;
const WA_INACTIVE: usize = 0;
// Hotkey control modifier flags (differ from RegisterHotKey's MOD_*).
const HOTKEYF_SHIFT: u16 = 0x1;
const HOTKEYF_CONTROL: u16 = 0x2;
const HOTKEYF_ALT: u16 = 0x4;
const HOTKEYF_EXT: u16 = 0x8;
const HKCOMB_NONE: usize = 0x1;
const HKCOMB_S: usize = 0x2;

const CLASS: PCWSTR = w!("khraycorder-main");

/// The Win32 control classes the window uses. An enum, because comparing
/// two `PCWSTR`s compares addresses, not names.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Class {
    Static,
    Button,
    Edit,
    Combo,
    Hotkey,
}

impl Class {
    fn name(self) -> PCWSTR {
        match self {
            Class::Static => w!("STATIC"),
            Class::Button => w!("BUTTON"),
            Class::Edit => w!("EDIT"),
            Class::Combo => w!("COMBOBOX"),
            Class::Hotkey => w!("msctls_hotkey32"),
        }
    }
}

/// Client size and preview box, 96-DPI units.
const CLIENT_W: i32 = 744;
const CLIENT_H: i32 = 544;
/// The page list on the left, and the page beside it.
const RAIL_W: i32 = 168;
const CONTENT_X: i32 = 192;
const CONTENT_W: i32 = 528;
/// 16:9.
const PREVIEW_BOX: (i32, i32, i32, i32) = (CONTENT_X, 64, CONTENT_W, 297);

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

/// What the Record page says about the session.
struct Status {
    /// Recorded time, `00:00` when nothing is being recorded.
    time: String,
    state: String,
    facts: String,
    keys: String,
}

/// `size`: the file's size so far; `fps`: frames encoded per second lately.
fn status(st: &UiStatus, size: Option<u64>, fps: Option<f64>) -> Status {
    let state = match (st.recording, st.paused, st.replay_on) {
        (true, true, _) => "Paused".to_string(),
        (true, false, _) => "Recording".to_string(),
        (false, _, true) => format!("Replay buffer keeps the last {} s", st.replay_seconds),
        _ => "Ready".to_string(),
    };
    let facts = if st.recording || st.replay_on {
        let mut facts = Vec::new();
        facts.extend(size.filter(|_| st.recording).map(format_size));
        facts.extend(fps.map(|f| format!("{f:.0} fps")));
        facts.push(match st.dropped {
            0 => "no dropped frames".to_string(),
            1 => "1 dropped frame".to_string(),
            n => format!("{n} dropped frames"),
        });
        facts.join(", ")
    } else {
        st.encoder.clone()
    };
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
    Status {
        time: format_duration(st.elapsed.filter(|_| st.recording).unwrap_or_default()),
        state,
        facts,
        keys: keys.join(", "),
    }
}

// ---------------------------------------------------------------------------
// Window
// ---------------------------------------------------------------------------

struct Ui {
    hwnd: HWND,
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

// ---------------------------------------------------------------------------
// Drawing
// ---------------------------------------------------------------------------

/// What painting needs. Kept apart from [`Ui`]: Windows asks for repaints
/// while a handler still holds that.
struct Paint {
    theme: Theme,
    /// Frames around the text boxes: pages, control, pixels.
    fields: Vec<(u8, i32, RECT)>,
    tab: Tab,
}

thread_local! {
    static PAINT: RefCell<Option<Paint>> = const { RefCell::new(None) };
}

fn with_paint<R>(f: impl FnOnce(&Paint) -> R) -> Option<R> {
    PAINT.with(|p| p.try_borrow().ok()?.as_ref().map(f))
}

const CENTER: DRAW_TEXT_FORMAT =
    DRAW_TEXT_FORMAT(DT_CENTER.0 | DT_VCENTER.0 | DT_SINGLELINE.0 | DT_NOPREFIX.0);
const LEFT: DRAW_TEXT_FORMAT = DRAW_TEXT_FORMAT(
    DT_LEFT.0 | DT_VCENTER.0 | DT_SINGLELINE.0 | DT_NOPREFIX.0 | DT_END_ELLIPSIS.0,
);

fn repaint(hwnd: HWND) {
    // SAFETY: our window or child; only marks it for repainting.
    let _ = unsafe { InvalidateRect(hwnd, None, BOOL::from(false)) };
}

fn client_rect(hwnd: HWND) -> RECT {
    let mut rc = RECT::default();
    // SAFETY: valid out-pointer.
    let _ = unsafe { GetClientRect(hwnd, &mut rc) };
    rc
}

fn focused(hwnd: HWND) -> bool {
    // SAFETY: no preconditions.
    unsafe { GetFocus() == hwnd }
}

fn window_text(hwnd: HWND) -> String {
    let mut buf = [0u16; 160];
    // SAFETY: valid buffer.
    let n = unsafe { GetWindowTextW(hwnd, &mut buf) }.max(0) as usize;
    String::from_utf16_lossy(&buf[..n])
}

/// The window itself: rail, name, the frames of text boxes, and what shows
/// in place of a preview that is off.
fn paint_window(hwnd: HWND) {
    let mut ps = PAINTSTRUCT::default();
    // SAFETY: paired with EndPaint below.
    let dc = unsafe { BeginPaint(hwnd, &mut ps) };
    with_paint(|p| {
        let t = &p.theme;
        let rc = client_rect(hwnd);
        paint::buffered(dc, rc, |dc| {
            paint::fill(dc, rc, paint::INK);
            let rail = RECT {
                right: t.px(RAIL_W),
                ..rc
            };
            paint::fill(dc, rail, paint::RAIL);
            let icon = t.px(32);
            // SAFETY: valid DC; the icon is shared and stays loaded.
            unsafe {
                let _ = DrawIconEx(
                    dc,
                    t.px(18),
                    t.px(22),
                    tray::window_icon(icon),
                    icon,
                    icon,
                    0,
                    None,
                    DI_NORMAL,
                );
            }
            let name = RECT {
                left: t.px(56),
                top: t.px(24),
                right: t.px(RAIL_W),
                bottom: t.px(52),
            };
            paint::text(dc, "khraycorder", name, t.bold, paint::TEXT, LEFT);
            for (tabs, id, frame) in &p.fields {
                if tabs & p.tab.bit() != 0 {
                    let on = child(hwnd, *id).is_some_and(focused);
                    field(dc, t, *frame, on);
                }
            }
            if p.tab == Tab::Record {
                let (x, y, w, h) = PREVIEW_BOX;
                let place = RECT {
                    left: t.px(x),
                    top: t.px(y),
                    right: t.px(x + w),
                    bottom: t.px(y + h),
                };
                paint::fill(dc, place, paint::RAIL);
                paint::text(dc, "Preview is off", place, t.normal, paint::MUTED, CENTER);
            }
        });
    });
    // SAFETY: paired with BeginPaint above.
    let _ = unsafe { EndPaint(hwnd, &ps) };
}

fn field(dc: HDC, t: &Theme, rc: RECT, focus: bool) {
    let line = if focus { paint::FOCUS } else { paint::LINE };
    paint::round_rect(dc, rc, t.px(5), Some(Fill::Solid(paint::FIELD)), Some(line));
}

/// One line under a switch that needs explaining.
fn explain(id: i32) -> &'static str {
    match id {
        ID_CURSOR => "Shows the pointer in the video",
        ID_ADAPTIVE_FPS => "Keeps motion even instead of dropping frames at random",
        ID_LOW_LATENCY => "Not needed for recording, and slows Intel GPUs down",
        ID_GPU_PRIORITY => "Experimental: fewer dropped frames in heavy games, may cost game fps",
        ID_SYSAUDIO => "Everything you hear, on its own track",
        ID_MIC => "Your default microphone, on a separate track",
        ID_REPLAY_AUTOSTART => {
            "Always ready to save the last moments, using about 100 MB of memory"
        }
        _ => "",
    }
}

/// Draws every button, switch and rail item (`NM_CUSTOMDRAW`). They stay
/// real buttons, so the keyboard and screen readers work as usual.
fn draw_button(cd: &NMCUSTOMDRAW) {
    let hwnd = cd.hdr.hwndFrom;
    let id = cd.hdr.idFrom as i32;
    let has = |f: NMCUSTOMDRAW_DRAW_STATE_FLAGS| cd.uItemState.0 & f.0 != 0;
    let (hot, down, off) = (has(CDIS_HOT), has(CDIS_SELECTED), has(CDIS_DISABLED));
    let ring = has(CDIS_FOCUS) && has(CDIS_SHOWKEYBOARDCUES);
    // SAFETY: our button; a plain query.
    let checked = unsafe { SendMessageW(hwnd, BM_GETCHECK, WPARAM(0), LPARAM(0)) }.0 == 1;
    let rc = client_rect(hwnd);
    let label = window_text(hwnd);
    with_paint(|p| {
        let t = &p.theme;
        paint::buffered(cd.hdc, rc, |dc| match id {
            ID_NAV..=ID_NAV_LAST => {
                paint::fill(dc, rc, paint::RAIL);
                let back = match (checked, hot) {
                    (true, _) => Some(paint::FIELD),
                    (false, true) => Some(paint::INK),
                    _ => None,
                };
                if let Some(c) = back {
                    paint::round_rect(dc, rc, t.px(5), Some(Fill::Solid(c)), None);
                }
                if checked {
                    let mark = RECT {
                        left: t.px(8),
                        top: t.px(10),
                        right: t.px(17),
                        bottom: rc.bottom - t.px(10),
                    };
                    paint::slash_mark(dc, mark, Fill::Solid(paint::FOCUS));
                }
                let color = if checked || hot {
                    paint::TEXT
                } else {
                    paint::MUTED
                };
                let place = RECT {
                    left: t.px(26),
                    ..rc
                };
                paint::text(dc, &label, place, t.normal, color, LEFT);
                focus_ring(dc, t, rc, ring);
            }
            ID_RECORD => {
                paint::fill(dc, rc, paint::INK);
                let recording = label.starts_with("Stop");
                let shade = if down {
                    0
                } else if hot {
                    14
                } else {
                    0
                };
                let light = |c| paint::mix(c, 0xFF_FF_FF, shade);
                // Recording: the sweep gives way to plain stop.
                let sweep = if recording {
                    Fill::Solid(if hot { paint::LINE } else { paint::FIELD_HOT })
                } else {
                    Fill::Sweep(light(paint::MAGENTA), light(paint::VIOLET))
                };
                let edge = ring.then_some(paint::TEXT);
                paint::slashed_bar(dc, rc, t.px(5), t.px(8), sweep, edge);
                let size = t.px(12);
                let y = (rc.top + rc.bottom - size) / 2;
                let dot = RECT {
                    left: t.px(20),
                    top: y,
                    right: t.px(20) + size,
                    bottom: y + size,
                };
                let radius = if recording { t.px(2) } else { size / 2 };
                paint::round_rect(dc, dot, radius, Some(Fill::Solid(0xFF_FF_FF)), None);
                let place = RECT {
                    left: t.px(44),
                    ..rc
                };
                paint::text(dc, &label, place, t.bold, 0xFF_FF_FF, LEFT);
            }
            ID_PREVIEW_ON => {
                paint::fill(dc, rc, paint::INK);
                let pill = RECT {
                    left: t.px(1),
                    top: t.px(4),
                    right: t.px(35),
                    bottom: t.px(22),
                };
                paint::switch(dc, pill, checked, hot);
                let place = RECT {
                    left: t.px(44),
                    ..rc
                };
                paint::text(dc, &label, place, t.normal, paint::TEXT, LEFT);
                focus_ring(dc, t, rc, ring);
            }
            ID_CURSOR | ID_ADAPTIVE_FPS | ID_LOW_LATENCY | ID_GPU_PRIORITY | ID_SYSAUDIO
            | ID_MIC | ID_REPLAY_AUTOSTART => {
                paint::fill(dc, rc, paint::INK);
                let pill = RECT {
                    left: rc.right - t.px(44),
                    top: t.px(14),
                    right: rc.right - t.px(4),
                    bottom: t.px(35),
                };
                paint::switch(dc, pill, checked, hot);
                let place = RECT {
                    left: t.px(1),
                    top: t.px(5),
                    right: rc.right - t.px(56),
                    bottom: t.px(26),
                };
                paint::text(dc, &label, place, t.normal, paint::TEXT, LEFT);
                let below = RECT {
                    top: t.px(26),
                    bottom: t.px(44),
                    ..place
                };
                paint::text(dc, explain(id), below, t.small, paint::MUTED, LEFT);
                focus_ring(dc, t, rc, ring);
            }
            _ => {
                paint::fill(dc, rc, paint::INK);
                // The replay buffer button stays lit while the buffer runs.
                let lit = id == IDOK || checked;
                let back = match (off, lit, hot || down) {
                    (true, ..) => paint::INK,
                    (_, true, false) => paint::VIOLET,
                    (_, true, true) => paint::mix(paint::VIOLET, 0xFF_FF_FF, 12),
                    (_, false, false) => paint::FIELD,
                    (_, false, true) => paint::FIELD_HOT,
                };
                let line = match (ring, off || !lit) {
                    (true, _) => Some(paint::TEXT),
                    (false, true) => Some(if off { paint::FIELD_HOT } else { paint::LINE }),
                    _ => None,
                };
                paint::round_rect(dc, rc, t.px(5), Some(Fill::Solid(back)), line);
                let color = if off { paint::DISABLED } else { paint::TEXT };
                paint::text(dc, &label, rc, t.normal, color, CENTER);
            }
        });
    });
}

fn focus_ring(dc: HDC, t: &Theme, rc: RECT, on: bool) {
    if on {
        paint::round_rect(dc, rc, t.px(5), None, Some(paint::FOCUS));
    }
}

/// One entry of an open drop-down list.
fn draw_list_item(d: &DRAWITEMSTRUCT) {
    if d.itemState.0 & ODS_COMBOBOXEDIT.0 != 0 {
        repaint(d.hwndItem); // the closed box is ours to draw
        return;
    }
    let selected = d.itemState.0 & ODS_SELECTED.0 != 0;
    let label = list_text(d.hwndItem, d.itemID as usize);
    with_paint(|p| {
        let t = &p.theme;
        let back = if selected {
            paint::VIOLET
        } else {
            paint::FIELD
        };
        paint::fill(d.hDC, d.rcItem, back);
        let place = RECT {
            left: d.rcItem.left + t.px(10),
            right: d.rcItem.right - t.px(6),
            ..d.rcItem
        };
        paint::text(d.hDC, &label, place, t.normal, paint::TEXT, LEFT);
    });
}

fn list_text(combo: HWND, index: usize) -> String {
    // SAFETY: our combo box; the buffer has the length it reports, plus NUL.
    unsafe {
        let len = SendMessageW(combo, CB_GETLBTEXTLEN, WPARAM(index), LPARAM(0)).0;
        let Ok(len) = usize::try_from(len) else {
            return String::new(); // nothing selected
        };
        let mut buf = vec![0u16; len + 1];
        SendMessageW(
            combo,
            CB_GETLBTEXT,
            WPARAM(index),
            LPARAM(buf.as_mut_ptr() as isize),
        );
        String::from_utf16_lossy(&buf[..len])
    }
}

/// Paints a whole control: `draw` gets a buffered DC and its rectangle.
fn paint_control(hwnd: HWND, draw: impl FnOnce(HDC, &Theme, RECT)) {
    let mut ps = PAINTSTRUCT::default();
    // SAFETY: paired with EndPaint below.
    let dc = unsafe { BeginPaint(hwnd, &mut ps) };
    let rc = client_rect(hwnd);
    with_paint(|p| {
        paint::buffered(dc, rc, |dc| {
            paint::fill(dc, rc, paint::INK);
            draw(dc, &p.theme, rc);
        });
    });
    // SAFETY: paired with BeginPaint above.
    let _ = unsafe { EndPaint(hwnd, &ps) };
}

/// A drop-down list's closed box.
unsafe extern "system" fn combo_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    match msg {
        WM_PAINT => {
            let sel = SendMessageW(hwnd, CB_GETCURSEL, WPARAM(0), LPARAM(0)).0;
            let label = usize::try_from(sel).map_or(String::new(), |i| list_text(hwnd, i));
            paint_control(hwnd, |dc, t, rc| {
                field(dc, t, rc, focused(hwnd));
                let arrow = RECT {
                    left: rc.right - t.px(30),
                    ..rc
                };
                paint::chevron(dc, arrow, t.px(4), paint::MUTED);
                let place = RECT {
                    left: t.px(11),
                    right: arrow.left,
                    ..rc
                };
                paint::text(dc, &label, place, t.normal, paint::TEXT, LEFT);
            });
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        _ => DefSubclassProc(hwnd, msg, wparam, lparam),
    }
}

/// A hotkey box: Windows' control handles the keys, this draws it.
unsafe extern "system" fn hotkey_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    match msg {
        WM_PAINT => {
            let value = SendMessageW(hwnd, HKM_GETHOTKEY, WPARAM(0), LPARAM(0)).0 as u16;
            let focus = focused(hwnd);
            let (label, color) = match from_control(value) {
                Some(h) => (h.to_string(), paint::TEXT),
                None if focus => ("Press the keys".into(), paint::MUTED),
                None => ("Not set".into(), paint::MUTED),
            };
            paint_control(hwnd, |dc, t, rc| {
                field(dc, t, rc, focus);
                let place = RECT {
                    left: t.px(11),
                    ..rc
                };
                paint::text(dc, &label, place, t.normal, color, LEFT);
            });
            LRESULT(0)
        }
        // Without the control's own border: the frame above replaces it.
        WM_NCCALCSIZE | WM_NCPAINT => LRESULT(0),
        WM_ERASEBKGND => LRESULT(1),
        _ => {
            let r = DefSubclassProc(hwnd, msg, wparam, lparam);
            if msg == WM_SETFOCUS {
                let _ = HideCaret(hwnd); // it would blink over our text
            }
            if matches!(
                msg,
                WM_SETFOCUS | WM_KILLFOCUS | WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP
            ) {
                repaint(hwnd);
            }
            r
        }
    }
}

/// Text and background of labels, text boxes and open lists.
fn control_colors(msg: u32, dc: HDC, control: HWND) -> LRESULT {
    // SAFETY: valid control handle from Windows.
    let id = unsafe { GetDlgCtrlID(control) };
    let muted = matches!(
        id,
        ID_HINT | ID_PREVIEW_NOTE | ID_REC_FACTS | ID_REC_KEYS | ID_STATUS
    );
    with_paint(|p| {
        let (text, back, brush) = if msg == WM_CTLCOLORSTATIC {
            let c = if muted { paint::MUTED } else { paint::TEXT };
            (c, paint::INK, p.theme.ink)
        } else {
            (paint::TEXT, paint::FIELD, p.theme.field)
        };
        // SAFETY: the DC Windows passed for this control.
        unsafe {
            SetTextColor(dc, paint::colorref(text));
            SetBkColor(dc, paint::colorref(back));
        }
        LRESULT(brush.0 as isize)
    })
    .unwrap_or_default()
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
            dwICC: ICC_HOTKEY_CLASS | ICC_STANDARD_CLASSES,
        };
        let _ = InitCommonControlsEx(&icc);
        let instance = GetModuleHandleW(None)?;
        let class = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wndproc),
            hInstance: instance.into(),
            lpszClassName: CLASS,
            hIcon: crate::tray::window_icon(GetSystemMetrics(SM_CXICON)),
            hIconSm: crate::tray::window_icon(GetSystemMetrics(SM_CXSMICON)),
            ..Default::default()
        };
        // Fails harmlessly if already registered (second open).
        RegisterClassExW(&class);

        let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX | WS_CLIPCHILDREN;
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

        paint::dark_title_bar(hwnd);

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

        let theme = Theme::new(dpi);
        let mut controls: Vec<(u8, HWND)> = Vec::new();
        let mut fields: Vec<(u8, i32, RECT)> = Vec::new();
        let mut add = |tabs: u8,
                       class: Class,
                       text: &str,
                       style: u32,
                       id: i32,
                       (x, y, w_, h): (i32, i32, i32, i32)|
         -> Option<HWND> {
            // A text box sits inside the frame the window paints around it.
            let (x, y, w_, h) = if class == Class::Edit {
                let frame = RECT {
                    left: s(x),
                    top: s(y),
                    right: s(x + w_),
                    bottom: s(y + h),
                };
                fields.push((tabs, id, frame));
                (x + 10, y + 7, w_ - 20, h - 14)
            } else {
                (x, y, w_, h)
            };
            let text = HSTRING::from(text);
            let c = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class.name(),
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
            let font = match id {
                ID_REC_TIME => theme.timer,
                ID_REC_STATUS => theme.bold,
                ID_HEADING => theme.title,
                ID_HINT => theme.small,
                _ => theme.normal,
            };
            SendMessageW(c, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(1));
            if class == Class::Combo {
                // The closed box is 34 units high; Windows adds the borders.
                SendMessageW(
                    c,
                    CB_SETITEMHEIGHT,
                    WPARAM(usize::MAX),
                    LPARAM(s(28) as isize),
                );
                SendMessageW(c, CB_SETITEMHEIGHT, WPARAM(0), LPARAM(s(28) as isize));
                let _ = SetWindowSubclass(c, Some(combo_proc), 1, 0);
                let mut info = COMBOBOXINFO {
                    cbSize: std::mem::size_of::<COMBOBOXINFO>() as u32,
                    ..Default::default()
                };
                if GetComboBoxInfo(c, &mut info).is_ok() {
                    paint::dark_scrollbar(info.hwndList);
                }
            } else if class == Class::Hotkey {
                let _ = SetWindowSubclass(c, Some(hotkey_proc), 1, 0);
                let same = SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_FRAMECHANGED;
                let _ = SetWindowPos(c, HWND::default(), 0, 0, 0, 0, same);
            }
            controls.push((tabs, c));
            Some(c)
        };
        let all = 0b11111;
        let rec = Tab::Record.bit();
        let video = Tab::Video.bit();
        let audio = Tab::Audio.bit();
        let replay = Tab::Replay.bit();
        let hk = Tab::Hotkeys.bit();
        let push = WS_TABSTOP;
        let toggle = WS_TABSTOP | BS_AUTOCHECKBOX;
        let list = WS_TABSTOP | WS_VSCROLL | CBS_DROPDOWNLIST | CBS_OWNERDRAWFIXED | CBS_HASSTRINGS;
        const X: i32 = CONTENT_X;
        const W: i32 = CONTENT_W;

        // --- Rail: one radio button per page (arrow keys move between them) ---
        for (i, tab) in Tab::ALL.iter().enumerate() {
            let group = if i == 0 { WS_GROUP | WS_TABSTOP } else { 0 };
            add(
                all,
                Class::Button,
                tab.label(),
                BS_AUTORADIOBUTTON | BS_PUSHLIKE | group,
                ID_NAV + i as i32,
                (12, 76 + i as i32 * 40, RAIL_W - 24, 36),
            );
        }

        // --- Record page ---
        add(
            rec,
            Class::Combo,
            "",
            list | WS_GROUP,
            ID_SOURCE,
            (X, 20, W, 340),
        );
        add(
            rec,
            Class::Static,
            "",
            SS_BLACKRECT,
            ID_PREVIEW,
            PREVIEW_BOX,
        );
        add(
            rec,
            Class::Button,
            "Show preview",
            toggle,
            ID_PREVIEW_ON,
            (X, 370, 150, 26),
        );
        add(
            rec,
            Class::Static,
            "",
            SS_ENDELLIPSIS | SS_RIGHT,
            ID_PREVIEW_NOTE,
            (X + 160, 374, W - 160, 20),
        );
        add(
            rec,
            Class::Static,
            "00:00",
            0,
            ID_REC_TIME,
            (X - 2, 398, 170, 50),
        );
        add(
            rec,
            Class::Static,
            "Ready",
            SS_ENDELLIPSIS,
            ID_REC_STATUS,
            (X + 178, 405, W - 178, 20),
        );
        add(
            rec,
            Class::Static,
            "",
            SS_ENDELLIPSIS,
            ID_REC_FACTS,
            (X + 178, 425, W - 178, 20),
        );
        add(
            rec,
            Class::Button,
            "Start recording",
            push,
            ID_RECORD,
            (X, 456, 204, 44),
        );
        add(
            rec,
            Class::Button,
            "Pause",
            push,
            ID_PAUSE,
            (X + 212, 456, 84, 44),
        );
        add(
            rec,
            Class::Button,
            "Replay buffer",
            toggle | BS_PUSHLIKE,
            ID_REPLAY,
            (X + 304, 456, 118, 44),
        );
        add(
            rec,
            Class::Button,
            "Save replay",
            push,
            ID_SAVE_REPLAY,
            (X + 430, 456, 98, 44),
        );
        add(
            rec,
            Class::Static,
            "",
            SS_ENDELLIPSIS,
            ID_REC_KEYS,
            (X, 512, 370, 20),
        );
        add(
            rec,
            Class::Button,
            "Open recordings",
            push,
            ID_OPEN_FOLDER,
            (X + W - 130, 507, 130, 28),
        );

        // --- Video page ---
        let r = &cfg.recording;
        let folder = r
            .output_dir
            .as_ref()
            .map_or_else(String::new, |p| p.display().to_string());
        let number = WS_TABSTOP | ES_NUMBER;
        add(video, Class::Static, "Video", 0, ID_HEADING, (X, 16, W, 32));
        add(
            video,
            Class::Static,
            "Recordings folder",
            0,
            0,
            (X, 58, W, 20),
        );
        add(
            video,
            Class::Edit,
            &folder,
            WS_TABSTOP | WS_GROUP | ES_AUTOHSCROLL,
            ID_FOLDER,
            (X, 80, W - 98, 34),
        );
        add(
            video,
            Class::Button,
            "Browse…",
            push,
            ID_BROWSE,
            (X + W - 90, 80, 90, 34),
        );
        add(
            video,
            Class::Static,
            "Leave empty to use your Videos folder",
            0,
            ID_HINT,
            (X, 118, W, 18),
        );
        for (x, w_, text) in [
            (0, 120, "Frame rate"),
            (136, 120, "Quality"),
            (272, 256, "Codec"),
        ] {
            add(video, Class::Static, text, 0, 0, (X + x, 146, w_, 20));
        }
        add(
            video,
            Class::Edit,
            &r.fps.to_string(),
            number,
            ID_FPS,
            (X, 168, 120, 34),
        );
        add(
            video,
            Class::Edit,
            &r.quality.to_string(),
            number,
            ID_QUALITY,
            (X + 136, 168, 120, 34),
        );
        add(
            video,
            Class::Combo,
            "",
            list,
            ID_CODEC,
            (X + 272, 168, 256, 200),
        );
        add(
            video,
            Class::Static,
            "Up to 240 fps",
            0,
            ID_HINT,
            (X, 206, 130, 18),
        );
        add(
            video,
            Class::Static,
            "100 is the sharpest",
            0,
            ID_HINT,
            (X + 136, 206, 130, 18),
        );
        for (i, (id, text)) in [
            (ID_CURSOR, "Draw the mouse pointer"),
            (
                ID_ADAPTIVE_FPS,
                "Lower the frame rate when the encoder falls behind",
            ),
            (ID_LOW_LATENCY, "Low-latency encoding"),
            (ID_GPU_PRIORITY, "Raise GPU priority while recording"),
        ]
        .into_iter()
        .enumerate()
        {
            add(
                video,
                Class::Button,
                text,
                toggle,
                id,
                (X, 236 + i as i32 * 54, W, 50),
            );
        }

        // --- Audio page ---
        add(audio, Class::Static, "Audio", 0, ID_HEADING, (X, 16, W, 32));
        add(
            audio,
            Class::Button,
            "System audio",
            toggle | WS_GROUP,
            ID_SYSAUDIO,
            (X, 60, W, 50),
        );
        add(
            audio,
            Class::Button,
            "Microphone",
            toggle,
            ID_MIC,
            (X, 114, W, 50),
        );

        // --- Replay page ---
        add(
            replay,
            Class::Static,
            "Replay buffer",
            0,
            ID_HEADING,
            (X, 16, W, 32),
        );
        add(
            replay,
            Class::Static,
            "Length in seconds",
            0,
            0,
            (X, 58, W, 20),
        );
        add(
            replay,
            Class::Edit,
            &cfg.replay.seconds.to_string(),
            number | WS_GROUP,
            ID_REPLAY_SECONDS,
            (X, 80, 120, 34),
        );
        add(
            replay,
            Class::Static,
            "How far back a saved replay goes, from 5 to 600",
            0,
            ID_HINT,
            (X, 118, W, 18),
        );
        add(
            replay,
            Class::Button,
            "Start with khraycorder",
            toggle,
            ID_REPLAY_AUTOSTART,
            (X, 146, W, 50),
        );

        // --- Hotkeys page ---
        add(hk, Class::Static, "Hotkeys", 0, ID_HEADING, (X, 16, W, 32));
        add(
            hk,
            Class::Static,
            "Click a box and press the keys. Hotkeys are paused while this page is open.",
            0,
            0,
            (X, 54, W, 20),
        );
        for (i, (text, id)) in [
            ("Start or stop recording", ID_HK_START),
            ("Pause or resume", ID_HK_PAUSE),
            ("Save replay", ID_HK_REPLAY),
        ]
        .into_iter()
        .enumerate()
        {
            let y = 92 + i as i32 * 46;
            add(hk, Class::Static, text, 0, 0, (X, y + 7, 200, 20));
            add(
                hk,
                Class::Hotkey,
                "",
                WS_TABSTOP,
                id,
                (X + 210, y, W - 210, 34),
            );
        }

        // --- Settings footer ---
        add(
            SETTINGS_TABS,
            Class::Static,
            "Changes apply to the next recording.",
            0,
            ID_STATUS,
            (X, 482, W - 130, 40),
        );
        add(
            SETTINGS_TABS,
            Class::Button,
            "Save changes",
            push | BS_DEFPUSHBUTTON,
            IDOK,
            (X + W - 118, 480, 118, 38),
        );

        PAINT.with(|p| *p.borrow_mut() = Some(Paint { theme, fields, tab }));

        fill_settings(hwnd, cfg);

        UI.with(|u| {
            *u.borrow_mut() = Some(Ui {
                hwnd,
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
            // Measured on Kaby Lake: HEVC there runs on the 3D engine.
            let gpu = hardware::detect();
            let names = if !gpu.hevc {
                [w!("H.264"), w!("HEVC, not available on this GPU")]
            } else if gpu.vendor_id == encode::VENDOR_INTEL {
                [
                    w!("H.264, light on the GPU"),
                    w!("HEVC, much heavier on Intel"),
                ]
            } else {
                [w!("H.264, plays everywhere"), w!("HEVC, smaller files")]
            };
            for name in names {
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
    for (i, &t) in Tab::ALL.iter().enumerate() {
        set_check(hwnd, ID_NAV + i as i32, t == tab);
    }
    PAINT.with(|p| {
        if let Some(p) = p.borrow_mut().as_mut() {
            p.tab = tab;
        }
    });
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
    repaint(hwnd);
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
                    "Can't preview this source right now",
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

    /// The preview's child window is there only while something draws in it;
    /// without it the window shows "Preview is off".
    fn show_preview_box(&self) {
        let live = self.preview.is_some() || self.tap_sent.is_some();
        if let Some(c) = child(self.hwnd, ID_PREVIEW) {
            let show = live && self.tab == Tab::Record;
            // SAFETY: our child.
            unsafe {
                let _ = ShowWindow(c, if show { SW_SHOW } else { SW_HIDE });
            }
        }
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
        self.show_preview_box();
        if self.preview_failed.is_none() {
            set_text(hwnd, ID_PREVIEW_NOTE, "Turns off by itself while recording");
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
        let s = status(st, size, self.fps);
        set_text(hwnd, ID_REC_TIME, &s.time);
        set_text(hwnd, ID_REC_STATUS, &s.state);
        set_text(hwnd, ID_REC_FACTS, &s.facts);
        set_text(hwnd, ID_REC_KEYS, &s.keys);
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
                    let effects = u.sync_preview();
                    u.show_preview_box();
                    effects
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
        (ID_NAV..=ID_NAV_LAST, BN_CLICKED) => {
            select_tab(hwnd, Tab::ALL[(id - ID_NAV) as usize]);
            return;
        }
        (_, EN_SETFOCUS | EN_KILLFOCUS) => {
            repaint(hwnd); // the frame shows which box has the focus
            return;
        }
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
            let code = unsafe { (*(lparam.0 as *const NMHDR)).code };
            if code != NM_CUSTOMDRAW {
                return LRESULT(0);
            }
            // SAFETY: only buttons send this here, with an NMCUSTOMDRAW.
            let cd = unsafe { &*(lparam.0 as *const NMCUSTOMDRAW) };
            if cd.dwDrawStage != CDDS_PREPAINT {
                return LRESULT(0);
            }
            draw_button(cd);
            LRESULT(CDRF_SKIPDEFAULT as isize)
        }
        WM_DRAWITEM => {
            // SAFETY: WM_DRAWITEM's lParam points to a DRAWITEMSTRUCT.
            draw_list_item(unsafe { &*(lparam.0 as *const DRAWITEMSTRUCT) });
            LRESULT(1)
        }
        WM_CTLCOLORSTATIC | WM_CTLCOLOREDIT | WM_CTLCOLORLISTBOX => control_colors(
            msg,
            HDC(wparam.0 as *mut core::ffi::c_void),
            HWND(lparam.0 as *mut core::ffi::c_void),
        ),
        WM_ERASEBKGND => LRESULT(1), // WM_PAINT covers everything
        WM_PAINT => {
            paint_window(hwnd);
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
                // SAFETY: our window and timer.
                unsafe {
                    let _ = KillTimer(hwnd, TIMER_STATUS);
                }
                if u.hotkeys_suspended {
                    effects.push(Effect::SuspendHotkeys(false));
                }
            }
            run_effects(effects);
            PAINT.with(|p| p.borrow_mut().take());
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
            encoder: "NVENC on NVIDIA GeForce RTX 2060".into(),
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
        let s = status(&st(), None, None);
        assert_eq!((s.time.as_str(), s.state.as_str()), ("00:00", "Ready"));
        assert_eq!(s.facts, "NVENC on NVIDIA GeForce RTX 2060");
        assert_eq!(s.keys, "Ctrl+Alt+R starts recording");

        let mut u = st();
        u.recording = true;
        u.elapsed = Some(Duration::from_secs(65));
        u.dropped = 2;
        let s = status(&u, Some(4_500_000), Some(59.8));
        assert_eq!((s.time.as_str(), s.state.as_str()), ("01:05", "Recording"));
        assert_eq!(s.facts, "4.5 MB, 60 fps, 2 dropped frames");
        assert_eq!(s.keys, "Ctrl+Alt+R stops, Ctrl+Alt+P pauses");

        u.paused = true;
        u.replay_on = true;
        let s = status(&u, None, None);
        assert_eq!((s.time.as_str(), s.state.as_str()), ("01:05", "Paused"));
        assert!(s.keys.contains("Ctrl+Alt+P resumes"), "{}", s.keys);
        assert!(s.keys.contains("saves the replay"), "{}", s.keys);

        let mut u = st();
        u.replay_on = true;
        let s = status(&u, None, Some(30.0));
        assert_eq!(s.state, "Replay buffer keeps the last 30 s");
        assert_eq!(s.facts, "30 fps, no dropped frames");
    }
}
