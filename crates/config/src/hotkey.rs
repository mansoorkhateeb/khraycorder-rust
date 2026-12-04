//! Key combinations like `Ctrl+Alt+R`: parsing, display, and Win32 values
//! (`MOD_*` flags and virtual-key codes) without depending on `windows`.

use std::fmt;
use std::str::FromStr;

/// `RegisterHotKey` modifier flags.
pub const MOD_ALT: u32 = 0x1;
pub const MOD_CONTROL: u32 = 0x2;
pub const MOD_SHIFT: u32 = 0x4;
pub const MOD_WIN: u32 = 0x8;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Hotkey {
    /// `MOD_*` flags.
    pub modifiers: u32,
    /// Win32 virtual-key code.
    pub vk: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HotkeyError {
    #[error("empty key combination")]
    Empty,
    #[error("unknown key `{0}`")]
    UnknownKey(String),
    #[error("`{0}` has no key, only modifiers")]
    NoKey(String),
    #[error("`{0}` has more than one key")]
    TwoKeys(String),
    #[error("`{0}` would block normal typing: add Ctrl, Alt or Win")]
    NeedsModifier(String),
}

/// Named keys besides letters, digits and F1-F24.
const NAMED: &[(&str, u32)] = &[
    ("Space", 0x20),
    ("PageUp", 0x21),
    ("PageDown", 0x22),
    ("End", 0x23),
    ("Home", 0x24),
    ("Left", 0x25),
    ("Up", 0x26),
    ("Right", 0x27),
    ("Down", 0x28),
    ("PrintScreen", 0x2C),
    ("Insert", 0x2D),
    ("Delete", 0x2E),
    ("Pause", 0x13),
    ("ScrollLock", 0x91),
    ("Tab", 0x09),
    ("Backspace", 0x08),
    ("Enter", 0x0D),
    ("Escape", 0x1B),
    ("NumpadMultiply", 0x6A),
    ("NumpadAdd", 0x6B),
    ("NumpadSubtract", 0x6D),
    ("NumpadDecimal", 0x6E),
    ("NumpadDivide", 0x6F),
];

fn key_from_name(name: &str) -> Option<u32> {
    let up = name.to_ascii_uppercase();
    let b = up.as_bytes();
    if b.len() == 1 && (b[0].is_ascii_uppercase() || b[0].is_ascii_digit()) {
        return Some(u32::from(b[0])); // VK codes for A-Z and 0-9 are their ASCII
    }
    if let Some(n) = up.strip_prefix('F').and_then(|n| n.parse::<u32>().ok()) {
        if (1..=24).contains(&n) {
            return Some(0x70 + n - 1);
        }
    }
    if let Some(n) = up
        .strip_prefix("NUMPAD")
        .and_then(|n| n.parse::<u32>().ok())
    {
        if n <= 9 {
            return Some(0x60 + n);
        }
    }
    let aliases: &[(&str, &str)] = &[
        ("ESC", "Escape"),
        ("DEL", "Delete"),
        ("INS", "Insert"),
        ("PRTSC", "PrintScreen"),
        ("PGUP", "PageUp"),
        ("PGDN", "PageDown"),
        ("RETURN", "Enter"),
    ];
    let canonical = aliases
        .iter()
        .find(|(a, _)| *a == up)
        .map_or(name, |(_, c)| *c);
    NAMED
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case(canonical))
        .map(|(_, vk)| *vk)
}

fn key_name(vk: u32) -> String {
    match vk {
        0x30..=0x39 | 0x41..=0x5A => char::from(vk as u8).to_string(),
        0x70..=0x87 => format!("F{}", vk - 0x70 + 1),
        0x60..=0x69 => format!("Numpad{}", vk - 0x60),
        _ => NAMED
            .iter()
            .find(|(_, v)| *v == vk)
            .map_or_else(|| format!("VK{vk:#04x}"), |(n, _)| (*n).to_string()),
    }
}

impl FromStr for Hotkey {
    type Err = HotkeyError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let parts: Vec<&str> = s
            .split('+')
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .collect();
        if parts.is_empty() {
            return Err(HotkeyError::Empty);
        }
        let mut modifiers = 0;
        let mut vk = None;
        for p in parts {
            let m = match p.to_ascii_lowercase().as_str() {
                "ctrl" | "control" => MOD_CONTROL,
                "alt" => MOD_ALT,
                "shift" => MOD_SHIFT,
                "win" | "windows" | "super" => MOD_WIN,
                _ => 0,
            };
            if m != 0 {
                modifiers |= m;
                continue;
            }
            let k = key_from_name(p).ok_or_else(|| HotkeyError::UnknownKey(p.to_string()))?;
            if vk.replace(k).is_some() {
                return Err(HotkeyError::TwoKeys(s.to_string()));
            }
        }
        let vk = vk.ok_or_else(|| HotkeyError::NoKey(s.to_string()))?;
        let hk = Hotkey { modifiers, vk };
        if !hk.safe_without_modifier() && modifiers & (MOD_CONTROL | MOD_ALT | MOD_WIN) == 0 {
            return Err(HotkeyError::NeedsModifier(s.to_string()));
        }
        Ok(hk)
    }
}

impl Hotkey {
    /// Keys nobody types text with (F13-F24, Pause, ScrollLock), which may
    /// stand alone or with only Shift.
    fn safe_without_modifier(&self) -> bool {
        matches!(self.vk, 0x7C..=0x87 | 0x13 | 0x91)
    }
}

impl fmt::Display for Hotkey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (flag, name) in [
            (MOD_CONTROL, "Ctrl"),
            (MOD_ALT, "Alt"),
            (MOD_SHIFT, "Shift"),
            (MOD_WIN, "Win"),
        ] {
            if self.modifiers & flag != 0 {
                write!(f, "{name}+")?;
            }
        }
        f.write_str(&key_name(self.vk))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hk(s: &str) -> Hotkey {
        s.parse().unwrap()
    }

    #[test]
    fn parses_common_forms() {
        assert_eq!(
            hk("Ctrl+Alt+R"),
            Hotkey {
                modifiers: MOD_CONTROL | MOD_ALT,
                vk: 0x52
            }
        );
        assert_eq!(hk(" ctrl + shift + f9 ").vk, 0x78);
        assert_eq!(hk("Win+PrintScreen").vk, 0x2C);
        assert_eq!(hk("Alt+Numpad5").vk, 0x65);
        assert_eq!(hk("Ctrl+Esc").vk, 0x1B);
        assert_eq!(hk("Ctrl+7").vk, 0x37);
    }

    #[test]
    fn round_trips_through_display() {
        for s in [
            "Ctrl+Alt+R",
            "Ctrl+Shift+F9",
            "Alt+Numpad5",
            "Win+PageDown",
            "F13",
            "Shift+Pause",
        ] {
            assert_eq!(hk(s).to_string(), s);
            assert_eq!(hk(&hk(s).to_string()), hk(s));
        }
        // Modifier order is normalised.
        assert_eq!(hk("alt+ctrl+r").to_string(), "Ctrl+Alt+R");
    }

    #[test]
    fn rejects_bad_combinations() {
        assert_eq!("".parse::<Hotkey>(), Err(HotkeyError::Empty));
        assert!(matches!(
            "Ctrl+Alt".parse::<Hotkey>(),
            Err(HotkeyError::NoKey(_))
        ));
        assert!(matches!(
            "Ctrl+A+B".parse::<Hotkey>(),
            Err(HotkeyError::TwoKeys(_))
        ));
        assert!(matches!(
            "Ctrl+Banana".parse::<Hotkey>(),
            Err(HotkeyError::UnknownKey(_))
        ));
        assert!(matches!(
            "R".parse::<Hotkey>(),
            Err(HotkeyError::NeedsModifier(_))
        ));
        assert!(matches!(
            "Shift+R".parse::<Hotkey>(),
            Err(HotkeyError::NeedsModifier(_))
        ));
        assert!(matches!(
            "F25".parse::<Hotkey>(),
            Err(HotkeyError::UnknownKey(_))
        ));
    }
}
