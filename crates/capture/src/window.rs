//! Plain-data window list and the pure "which window did the user mean"
//! logic. The enumeration itself (FFI) is in `wgc`.

use crate::CaptureError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowInfo {
    /// The `HWND` value. Only valid while the window exists.
    pub handle: isize,
    pub title: String,
    pub process_id: u32,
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
    if let Some(w) = windows.iter().find(|w| w.title.to_lowercase() == q) {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn w(handle: isize, title: &str) -> WindowInfo {
        WindowInfo {
            handle,
            title: title.into(),
            process_id: 0,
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
