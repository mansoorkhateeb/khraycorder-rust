//! The settings window: plain Win32 controls, created when opened from the
//! tray and destroyed when closed (nothing is left running). Runs on the
//! tray's UI thread. The tray unregisters its global hotkeys while this is
//! open, so the key boxes can receive those keys.

use std::cell::RefCell;
use std::path::PathBuf;

use config::{Codec, Config, Hotkey, MOD_ALT, MOD_CONTROL, MOD_SHIFT, MOD_WIN};
use tracing::{info, warn};
use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{BOOL, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateFontIndirectW, DeleteObject, GetSysColorBrush, COLOR_BTNFACE, HFONT,
};
use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_INPROC_SERVER};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::{InitCommonControlsEx, ICC_HOTKEY_CLASS, INITCOMMONCONTROLSEX};
use windows::Win32::UI::HiDpi::{
    AdjustWindowRectExForDpi, GetDpiForWindow, SystemParametersInfoForDpi,
};
use windows::Win32::UI::Input::KeyboardAndMouse::SetFocus;
use windows::Win32::UI::Shell::{
    FileOpenDialog, IFileOpenDialog, IShellItem, SHCreateItemFromParsingName, FOS_FORCEFILESYSTEM,
    FOS_PICKFOLDERS, SIGDN_FILESYSPATH,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetDlgItem, GetSystemMetrics,
    GetWindowTextLengthW, GetWindowTextW, IsDialogMessageW, RegisterClassExW, SendMessageW,
    SetForegroundWindow, SetWindowPos, SetWindowTextW, ShowWindow, HMENU, MSG, NONCLIENTMETRICSW,
    SM_CXSCREEN, SM_CYSCREEN, SPI_GETNONCLIENTMETRICS, SWP_NOZORDER, SW_SHOW, WINDOW_EX_STYLE,
    WINDOW_STYLE, WM_CLOSE, WM_COMMAND, WM_DESTROY, WNDCLASSEXW, WS_CAPTION, WS_MINIMIZEBOX,
    WS_OVERLAPPED, WS_SYSMENU,
};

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

// Control styles and messages (plain values; stable since Windows 95).
const WS_CHILD: u32 = 0x4000_0000;
const WS_VISIBLE: u32 = 0x1000_0000;
const WS_TABSTOP: u32 = 0x0001_0000;
const WS_VSCROLL: u32 = 0x0020_0000;
const WS_EX_CLIENTEDGE: u32 = 0x0000_0200;
const BS_DEFPUSHBUTTON: u32 = 0x1;
const BS_AUTOCHECKBOX: u32 = 0x3;
const ES_AUTOHSCROLL: u32 = 0x80;
const ES_NUMBER: u32 = 0x2000;
const CBS_DROPDOWNLIST: u32 = 0x3;
const BM_GETCHECK: u32 = 0xF0;
const BM_SETCHECK: u32 = 0xF1;
const CB_ADDSTRING: u32 = 0x143;
const CB_GETCURSEL: u32 = 0x147;
const CB_SETCURSEL: u32 = 0x14E;
const WM_SETFONT: u32 = 0x30;
const HKM_SETHOTKEY: u32 = 0x401;
const HKM_GETHOTKEY: u32 = 0x402;
const HKM_SETRULES: u32 = 0x403;
// Hotkey control modifier flags (differ from RegisterHotKey's MOD_*).
const HOTKEYF_SHIFT: u16 = 0x1;
const HOTKEYF_CONTROL: u16 = 0x2;
const HOTKEYF_ALT: u16 = 0x4;
const HOTKEYF_EXT: u16 = 0x8;
const HKCOMB_NONE: usize = 0x1;
const HKCOMB_S: usize = 0x2;

const CLASS: PCWSTR = w!("khraycorder-settings");

/// Adds a child control: class, text, style, ex-style, id, x, y, width,
/// height (96-DPI units).
type AddControl<'a> = dyn FnMut(PCWSTR, &str, u32, u32, i32, i32, i32, i32, i32) + 'a;

// ---------------------------------------------------------------------------
// Pure part: hotkey control encoding and form validation (unit-tested)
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

// ---------------------------------------------------------------------------
// Window
// ---------------------------------------------------------------------------

struct Settings {
    hwnd: HWND,
    font: HFONT,
    base: Config,
    path: Option<PathBuf>,
}

thread_local! {
    static SETTINGS: RefCell<Option<Settings>> = const { RefCell::new(None) };
}

fn settings_hwnd() -> Option<HWND> {
    SETTINGS.with(|s| s.try_borrow().ok().and_then(|s| s.as_ref().map(|s| s.hwnd)))
}

/// For the tray's message loop: Tab / Enter / Esc handling. `true` means the
/// message was consumed.
pub fn pre_translate(msg: &MSG) -> bool {
    match settings_hwnd() {
        // SAFETY: our window; msg came from GetMessageW.
        Some(h) => unsafe { IsDialogMessageW(h, msg) }.as_bool(),
        None => false,
    }
}

pub fn is_open() -> bool {
    settings_hwnd().is_some()
}

/// Closes the window if open (tray exit).
pub fn close() {
    if let Some(h) = settings_hwnd() {
        // SAFETY: our window.
        let _ = unsafe { DestroyWindow(h) };
    }
}

/// Opens the window (or brings it forward). `false` if it could not be created.
pub fn open(cfg: &Config, path: Option<PathBuf>) -> bool {
    if let Some(h) = settings_hwnd() {
        // SAFETY: our window.
        let _ = unsafe { SetForegroundWindow(h) };
        return true;
    }
    match create(cfg, path) {
        Ok(()) => true,
        Err(e) => {
            warn!(error = %e, "could not open the settings window");
            false
        }
    }
}

fn create(cfg: &Config, path: Option<PathBuf>) -> windows::core::Result<()> {
    // SAFETY: module handle of this exe; class/window creation with static
    // strings; the window is ours until WM_DESTROY.
    unsafe {
        let icc = INITCOMMONCONTROLSEX {
            dwSize: std::mem::size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_HOTKEY_CLASS,
        };
        let _ = InitCommonControlsEx(&icc);
        let instance = GetModuleHandleW(None)?;
        let class = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wndproc),
            hInstance: instance.into(),
            lpszClassName: CLASS,
            hbrBackground: GetSysColorBrush(COLOR_BTNFACE),
            ..Default::default()
        };
        // Fails harmlessly if already registered (second open).
        RegisterClassExW(&class);

        let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX;
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            CLASS,
            w!("khraycorder settings"),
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
        let (cw, ch) = (s(470), s(536));
        let mut r = RECT {
            left: 0,
            top: 0,
            right: cw,
            bottom: ch,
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

        let font = message_font(dpi);
        let mut add = |class: PCWSTR,
                       text: &str,
                       style: u32,
                       ex: u32,
                       id: i32,
                       x: i32,
                       y: i32,
                       w_: i32,
                       h: i32| {
            let text = HSTRING::from(text);
            let c = CreateWindowExW(
                WINDOW_EX_STYLE(ex),
                class,
                &text,
                WINDOW_STYLE(WS_CHILD | WS_VISIBLE | style),
                s(x),
                s(y),
                s(w_),
                s(h),
                hwnd,
                HMENU(id as isize as *mut core::ffi::c_void),
                instance,
                None,
            );
            if let Ok(c) = c {
                SendMessageW(c, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(1));
            }
        };
        let label = |add: &mut AddControl, text: &str, y: i32| {
            add(w!("STATIC"), text, 0, 0, 0, 16, y + 4, 150, 20);
        };

        let r = &cfg.recording;
        let mut y = 16;
        label(&mut add, "Recordings folder", y);
        let folder = r
            .output_dir
            .as_ref()
            .map_or_else(String::new, |p| p.display().to_string());
        add(
            w!("EDIT"),
            &folder,
            WS_TABSTOP | ES_AUTOHSCROLL,
            WS_EX_CLIENTEDGE,
            ID_FOLDER,
            170,
            y,
            200,
            24,
        );
        add(
            w!("BUTTON"),
            "Browse…",
            WS_TABSTOP,
            0,
            ID_BROWSE,
            376,
            y,
            78,
            24,
        );
        y += 22;
        add(
            w!("STATIC"),
            "Empty = your Videos folder",
            0,
            0,
            0,
            170,
            y + 4,
            280,
            20,
        );

        y += 30;
        label(&mut add, "Frame rate cap", y);
        add(
            w!("EDIT"),
            &r.fps.to_string(),
            WS_TABSTOP | ES_NUMBER,
            WS_EX_CLIENTEDGE,
            ID_FPS,
            170,
            y,
            60,
            24,
        );
        add(w!("STATIC"), "fps (1-240)", 0, 0, 0, 238, y + 4, 200, 20);

        y += 32;
        label(&mut add, "Quality", y);
        add(
            w!("EDIT"),
            &r.quality.to_string(),
            WS_TABSTOP | ES_NUMBER,
            WS_EX_CLIENTEDGE,
            ID_QUALITY,
            170,
            y,
            60,
            24,
        );
        add(
            w!("STATIC"),
            "1-100 (higher: sharper, bigger files)",
            0,
            0,
            0,
            238,
            y + 4,
            230,
            20,
        );

        y += 32;
        label(&mut add, "Codec", y);
        add(
            w!("COMBOBOX"),
            "",
            WS_TABSTOP | WS_VSCROLL | CBS_DROPDOWNLIST,
            0,
            ID_CODEC,
            170,
            y,
            160,
            200,
        );

        y += 34;
        add(
            w!("BUTTON"),
            "Draw the mouse pointer",
            WS_TABSTOP | BS_AUTOCHECKBOX,
            0,
            ID_CURSOR,
            170,
            y,
            280,
            22,
        );
        y += 26;
        add(
            w!("BUTTON"),
            "Record system audio",
            WS_TABSTOP | BS_AUTOCHECKBOX,
            0,
            ID_SYSAUDIO,
            170,
            y,
            280,
            22,
        );
        y += 26;
        add(
            w!("BUTTON"),
            "Record the microphone",
            WS_TABSTOP | BS_AUTOCHECKBOX,
            0,
            ID_MIC,
            170,
            y,
            280,
            22,
        );

        y += 36;
        label(&mut add, "Replay length", y);
        add(
            w!("EDIT"),
            &cfg.replay.seconds.to_string(),
            WS_TABSTOP | ES_NUMBER,
            WS_EX_CLIENTEDGE,
            ID_REPLAY_SECONDS,
            170,
            y,
            60,
            24,
        );
        add(
            w!("STATIC"),
            "seconds saved by the replay hotkey",
            0,
            0,
            0,
            238,
            y + 4,
            230,
            20,
        );
        y += 30;
        add(
            w!("BUTTON"),
            "Start the replay buffer with the tray",
            WS_TABSTOP | BS_AUTOCHECKBOX,
            0,
            ID_REPLAY_AUTOSTART,
            170,
            y,
            290,
            22,
        );

        y += 38;
        add(
            w!("STATIC"),
            "Hotkeys (click a box, then press the keys)",
            0,
            0,
            0,
            16,
            y,
            440,
            20,
        );
        let hk_rows = [
            ("Start / stop", ID_HK_START),
            ("Pause / resume", ID_HK_PAUSE),
            ("Save replay", ID_HK_REPLAY),
        ];
        for (text, id) in hk_rows {
            y += 30;
            label(&mut add, text, y);
            add(
                w!("msctls_hotkey32"),
                "",
                WS_TABSTOP,
                WS_EX_CLIENTEDGE,
                id,
                170,
                y,
                200,
                24,
            );
        }

        y += 40;
        add(
            w!("STATIC"),
            "Changes apply to the next recording.",
            0,
            0,
            ID_STATUS,
            16,
            y,
            440,
            40,
        );

        add(
            w!("BUTTON"),
            "Save",
            WS_TABSTOP | BS_DEFPUSHBUTTON,
            0,
            IDOK,
            270,
            496,
            90,
            28,
        );
        add(
            w!("BUTTON"),
            "Cancel",
            WS_TABSTOP,
            0,
            IDCANCEL,
            366,
            496,
            90,
            28,
        );

        // Initial values.
        if let Ok(combo) = GetDlgItem(hwnd, ID_CODEC) {
            for name in [w!("H.264 (widest support)"), w!("HEVC (smaller files)")] {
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
        for (id, on) in [
            (ID_CURSOR, r.cursor),
            (ID_SYSAUDIO, r.system_audio),
            (ID_MIC, r.mic),
            (ID_REPLAY_AUTOSTART, cfg.replay.enabled),
        ] {
            if let Ok(c) = GetDlgItem(hwnd, id) {
                SendMessageW(c, BM_SETCHECK, WPARAM(usize::from(on)), LPARAM(0));
            }
        }
        let mut warnings = Vec::new();
        let keys = cfg.hotkeys.parsed(&mut warnings);
        let mut dropped_win = false;
        for (id, key) in [
            (ID_HK_START, keys.start_stop),
            (ID_HK_PAUSE, keys.pause),
            (ID_HK_REPLAY, keys.save_replay),
        ] {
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
        if dropped_win {
            set_status(hwnd, "A hotkey uses the Win key, which these boxes can't show: saving replaces it. To keep it, edit config.toml instead.");
        }

        SETTINGS.with(|st| {
            *st.borrow_mut() = Some(Settings {
                hwnd,
                font,
                base: cfg.clone(),
                path,
            })
        });
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
        if let Ok(first) = GetDlgItem(hwnd, ID_FOLDER) {
            let _ = SetFocus(first);
        }
        info!("settings window opened");
    }
    Ok(())
}

/// The system message font at `dpi` (what dialogs use).
fn message_font(dpi: u32) -> HFONT {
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
        CreateFontIndirectW(&ncm.lfMessageFont)
    }
}

fn set_status(hwnd: HWND, text: &str) {
    // SAFETY: our window and child.
    unsafe {
        if let Ok(c) = GetDlgItem(hwnd, ID_STATUS) {
            let _ = SetWindowTextW(c, &HSTRING::from(text));
        }
    }
}

fn text_of(hwnd: HWND, id: i32) -> String {
    // SAFETY: our window and child; buffer sized from the text length.
    unsafe {
        let Ok(c) = GetDlgItem(hwnd, id) else {
            return String::new();
        };
        let len = GetWindowTextLengthW(c).max(0) as usize;
        let mut buf = vec![0u16; len + 1];
        let n = GetWindowTextW(c, &mut buf).max(0) as usize;
        String::from_utf16_lossy(&buf[..n])
    }
}

fn send(hwnd: HWND, id: i32, msg: u32) -> isize {
    // SAFETY: our window and child.
    unsafe { GetDlgItem(hwnd, id).map_or(0, |c| SendMessageW(c, msg, WPARAM(0), LPARAM(0)).0) }
}

fn read_form(hwnd: HWND) -> Form {
    Form {
        folder: text_of(hwnd, ID_FOLDER),
        fps: text_of(hwnd, ID_FPS),
        quality: text_of(hwnd, ID_QUALITY),
        codec: send(hwnd, ID_CODEC, CB_GETCURSEL) as i32,
        cursor: send(hwnd, ID_CURSOR, BM_GETCHECK) == 1,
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

fn save(hwnd: HWND) {
    let Some((base, path)) = SETTINGS.with(|s| {
        s.try_borrow()
            .ok()
            .and_then(|s| s.as_ref().map(|s| (s.base.clone(), s.path.clone())))
    }) else {
        return;
    };
    let new = match apply_form(&base, &read_form(hwnd)) {
        Ok(c) => c,
        Err(msg) => {
            set_status(hwnd, &msg);
            return;
        }
    };
    let Some(path) = path else {
        set_status(hwnd, "Can't save: the APPDATA folder is unknown.");
        return;
    };
    if let Some(dir) = &new.recording.output_dir {
        if let Err(e) = std::fs::create_dir_all(dir) {
            set_status(hwnd, &format!("Can't use that folder: {e}"));
            return;
        }
    }
    if let Err(e) = new.save(&path) {
        set_status(hwnd, &format!("Can't save: {e}"));
        return;
    }
    info!(path = %path.display(), "settings saved");
    crate::tray::apply_settings(new);
    // SAFETY: our window; WM_DESTROY tells the tray to re-register hotkeys.
    let _ = unsafe { DestroyWindow(hwnd) };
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
        Ok(Some(dir)) => {
            // SAFETY: our window and child.
            unsafe {
                if let Ok(c) = GetDlgItem(hwnd, ID_FOLDER) {
                    let _ = SetWindowTextW(c, &HSTRING::from(dir.as_str()));
                }
            }
        }
        Ok(None) => {}
        Err(e) => set_status(hwnd, &format!("Folder picker failed: {e}")),
    }
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_COMMAND => {
            let id = (wparam.0 & 0xFFFF) as i32;
            match id {
                IDOK => save(hwnd),
                IDCANCEL => {
                    // SAFETY: our window.
                    let _ = unsafe { DestroyWindow(hwnd) };
                }
                ID_BROWSE => browse(hwnd),
                _ => {}
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            // SAFETY: our window.
            let _ = unsafe { DestroyWindow(hwnd) };
            LRESULT(0)
        }
        WM_DESTROY => {
            let font = SETTINGS.with(|s| {
                s.try_borrow_mut()
                    .ok()
                    .and_then(|mut s| s.take().map(|s| s.font))
            });
            if let Some(f) = font {
                // SAFETY: our font; the controls using it are being destroyed.
                let _ = unsafe { DeleteObject(f) };
            }
            info!("settings window closed");
            crate::tray::settings_closed();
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
