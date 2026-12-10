//! Plain-data window list and the pure "which window did the user mean"
//! logic. The enumeration itself (FFI) is in `wgc`.

use crate::CaptureError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowInfo {
    /// The `HWND` value. Only valid while the window exists.
    pub handle: isize,
    pub title: String,
    pub process_id: u32,
    /// The process's executable file name (`RDR2.exe`); empty if unknown.
    pub exe: String,
    /// Client-area size in physical pixels (0 when minimised).
    pub width: u32,
    pub height: u32,
    pub minimized: bool,
}

/// Picks the window to record. `query` is a handle (`0x1a2b`), `#N` (an
/// index from `--list-windows`; follows Z-order, so it can change between
/// runs) or text matched against titles, case-insensitively: an
/// exact title wins, otherwise exactly one title must contain the text.
pub fn find_window<'a>(
    windows: &'a [WindowInfo],
    query: &str,
) -> Result<&'a WindowInfo, CaptureError> {
    let q = query.trim();
    if let Some(hex) = q.strip_prefix("0x").or_else(|| q.strip_prefix("0X")) {
        let h = isize::from_str_radix(hex, 16)
            .map_err(|_| CaptureError::WindowNotFound(query.to_string()))?;
        return windows
            .iter()
            .find(|w| w.handle == h)
            .ok_or_else(|| CaptureError::WindowNotFound(query.to_string()));
    }
    if let Some(n) = q.strip_prefix('#') {
        let n: usize = n
            .parse()
            .map_err(|_| CaptureError::WindowNotFound(query.to_string()))?;
        return windows
            .get(n)
            .ok_or_else(|| CaptureError::WindowNotFound(query.to_string()));
    }
    let q = q.to_lowercase();
    if q.is_empty() {
        return Err(CaptureError::WindowNotFound(query.to_string()));
    }
    if let Some(w) = windows.iter().find(|w| w.title.trim().to_lowercase() == q) {
        return Ok(w);
    }
    let mut hits = windows
        .iter()
        .filter(|w| w.title.to_lowercase().contains(&q));
    match (hits.next(), hits.next()) {
        (Some(w), None) => Ok(w),
        (None, _) => Err(CaptureError::WindowNotFound(query.to_string())),
        (Some(a), Some(b)) => {
            let mut titles = vec![a.title.clone(), b.title.clone()];
            titles.extend(hits.map(|w| w.title.clone()));
            Err(CaptureError::AmbiguousWindow {
                query: query.to_string(),
                titles: titles.join("\", \""),
            })
        }
    }
}

/// Finds a window saved as (`exe`, `title`) again, e.g. a game restarted
/// since it was chosen (new handle, maybe a changed title). Same program
/// first: its window with the same title, else its only or largest window.
/// Without a program match, an exact title (case-insensitive).
pub fn find_saved<'a>(windows: &'a [WindowInfo], exe: &str, title: &str) -> Option<&'a WindowInfo> {
    // Trim both sides: some games pad their titles ("VALORANT  "), and the
    // saved title may have been trimmed.
    let title = title.trim();
    let same_title = |w: &&WindowInfo| w.title.trim().eq_ignore_ascii_case(title);
    if !exe.trim().is_empty() {
        let mut same_exe: Vec<&WindowInfo> = windows
            .iter()
            .filter(|w| w.exe.eq_ignore_ascii_case(exe.trim()))
            .collect();
        if let Some(w) = same_exe.iter().copied().find(same_title) {
            return Some(w);
        }
        same_exe.sort_by_key(|w| std::cmp::Reverse(u64::from(w.width) * u64::from(w.height)));
        if let Some(w) = same_exe.first() {
            return Some(w);
        }
    }
    if title.is_empty() {
        return None;
    }
    windows.iter().find(same_title)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(handle: isize, title: &str) -> WindowInfo {
        WindowInfo {
            handle,
            title: title.into(),
            process_id: 0,
            exe: String::new(),
            width: 800,
            height: 600,
            minimized: false,
        }
    }

    fn list() -> Vec<WindowInfo> {
        vec![
            w(1, "Untitled - Notepad"),
            w(2, "notes.txt - Notepad"),
            w(3, "Calculator"),
            w(4, "Calculator Help"),
        ]
    }

    #[test]
    fn unique_substring_case_insensitive() {
        assert_eq!(find_window(&list(), "NOTES").unwrap().handle, 2);
    }

    #[test]
    fn exact_title_beats_substring() {
        assert_eq!(find_window(&list(), "calculator").unwrap().handle, 3);
    }

    #[test]
    fn ambiguous_lists_candidates() {
        let e = find_window(&list(), "notepad").unwrap_err().to_string();
        assert!(
            e.contains("Untitled - Notepad") && e.contains("notes.txt - Notepad"),
            "{e}"
        );
    }

    fn we(handle: isize, title: &str, exe: &str, width: u32) -> WindowInfo {
        WindowInfo {
            exe: exe.into(),
            width,
            ..w(handle, title)
        }
    }

    #[test]
    fn saved_window_found_by_program_then_title() {
        let list = vec![
            we(1, "Red Dead Redemption 2", "RDR2.exe", 1366),
            we(2, "Launcher", "Launcher.exe", 800),
            we(3, "Inbox - Mail", "chrome.exe", 1000),
            we(4, "Docs", "chrome.exe", 1200),
        ];
        // Same program, title changed: still found.
        assert_eq!(
            find_saved(&list, "rdr2.exe", "Old title").unwrap().handle,
            1
        );
        // Same program, several windows: the same title wins...
        assert_eq!(
            find_saved(&list, "chrome.exe", "Inbox - Mail")
                .unwrap()
                .handle,
            3
        );
        // ...else the largest.
        assert_eq!(find_saved(&list, "chrome.exe", "gone").unwrap().handle, 4);
        // Program unknown or not running: exact title only.
        assert_eq!(find_saved(&list, "", "launcher").unwrap().handle, 2);
        assert!(find_saved(&list, "game.exe", "Red Dead").is_none());
        assert!(find_saved(&list, "", "").is_none());
    }

    #[test]
    fn padded_title_found_when_program_unknown() {
        // Valorant's window title has trailing spaces, and its exe name may
        // be unreadable (anti-cheat), so only the title is left to match.
        let list = vec![
            we(1, "Discord", "Discord.exe", 900),
            we(2, "VALORANT  ", "", 1366),
        ];
        assert_eq!(find_saved(&list, "", "VALORANT").unwrap().handle, 2);
        assert_eq!(find_saved(&list, "", "VALORANT  ").unwrap().handle, 2);
        assert_eq!(find_window(&list, "valorant").unwrap().handle, 2);
    }

    #[test]
    fn index_and_misses() {
        assert_eq!(find_window(&list(), "#2").unwrap().handle, 3);
        assert_eq!(find_window(&list(), "0x4").unwrap().handle, 4);
        assert!(find_window(&list(), "0x99").is_err());
        assert!(find_window(&list(), "#9").is_err());
        assert!(find_window(&list(), "#x").is_err());
        assert!(find_window(&list(), "browser").is_err());
        assert!(find_window(&list(), "  ").is_err());
    }
}
