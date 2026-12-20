//! User settings in `%APPDATA%\khraycorder\config.toml`.
//!
//! Loading never fails the app: a missing file gives defaults, and a broken
//! file or bad value gives defaults for what is broken, plus a warning to
//! log. Saving writes a temporary file and renames it over the old one, so
//! a crash mid-save can't leave half a file.

mod hotkey;

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub use hotkey::{Hotkey, HotkeyError, MOD_ALT, MOD_CONTROL, MOD_SHIFT, MOD_WIN};

pub const MAX_FPS: u32 = 240;

/// What a recording captures.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SourceKind {
    /// The whole primary display (Desktop Duplication).
    #[default]
    Display,
    /// One window (Windows.Graphics.Capture): `window_exe` / `window_title`.
    /// Measured: much lighter on DWM than Desktop Duplication for games.
    Window,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Codec {
    H264,
    Hevc,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Recording {
    /// Folder for recordings. Unset: the user's Videos folder.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_dir: Option<PathBuf>,
    /// Frame-rate cap, 1-240.
    pub fps: u32,
    /// Encoder quality, 1-100.
    pub quality: u32,
    pub codec: Codec,
    pub cursor: bool,
    pub system_audio: bool,
    pub mic: bool,
    /// Quick Sync low-latency mode. Off: the encoder pipelines a few frames
    /// (~50 ms later output). On: one frame in flight, which on HD 620 caps
    /// encoding at ~33 fps.
    pub low_latency: bool,
    /// Experimental, off by default: while recording, raise this process's
    /// GPU scheduling priority so the encoder isn't starved by a game. On
    /// Optimus the Intel GPU also shows the game's frames, so this can cost
    /// game FPS. Measure both before keeping it on.
    pub gpu_priority: bool,
    /// Lower the frame-rate cap while the encoder falls behind (evenly spaced
    /// frames instead of random drops), and raise it again once it keeps up.
    pub adaptive_fps: bool,
    /// Record the whole display or one window.
    pub source: SourceKind,
    /// The chosen window's program (`RDR2.exe`), to find it again later.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub window_exe: String,
    /// The chosen window's title when it was chosen.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub window_title: String,
}

impl Default for Recording {
    fn default() -> Self {
        Self {
            output_dir: None,
            fps: 60,
            quality: 70,
            codec: Codec::H264,
            cursor: true,
            system_audio: true,
            mic: false,
            low_latency: false,
            gpu_priority: false,
            adaptive_fps: true,
            source: SourceKind::Display,
            window_exe: String::new(),
            window_title: String::new(),
        }
    }
}

/// Hotkeys as written in the file (`"Ctrl+Alt+R"`); see [`Hotkeys::parsed`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Hotkeys {
    pub start_stop: String,
    pub pause: String,
    pub save_replay: String,
}

impl Default for Hotkeys {
    fn default() -> Self {
        Self {
            start_stop: "Ctrl+Alt+R".into(),
            pause: "Ctrl+Alt+P".into(),
            save_replay: "Ctrl+Alt+S".into(),
        }
    }
}

/// Validated hotkeys, ready to register.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParsedHotkeys {
    pub start_stop: Hotkey,
    pub pause: Hotkey,
    pub save_replay: Hotkey,
}

impl Hotkeys {
    /// Parses all three; any that is invalid or duplicated falls back to its
    /// default (with a warning).
    pub fn parsed(&self, warnings: &mut Vec<String>) -> ParsedHotkeys {
        let d = Hotkeys::default();
        let mut one = |name: &str, value: &str, default: &str| -> Hotkey {
            match value.parse() {
                Ok(h) => h,
                Err(e) => {
                    warnings.push(format!("hotkeys.{name}: {e}; using {default}"));
                    default.parse().unwrap_or(Hotkey {
                        modifiers: MOD_CONTROL | MOD_ALT,
                        vk: 0x52,
                    })
                }
            }
        };
        let mut p = ParsedHotkeys {
            start_stop: one("start_stop", &self.start_stop, &d.start_stop),
            pause: one("pause", &self.pause, &d.pause),
            save_replay: one("save_replay", &self.save_replay, &d.save_replay),
        };
        let defaults = ParsedHotkeys {
            start_stop: one("", &d.start_stop, &d.start_stop),
            pause: one("", &d.pause, &d.pause),
            save_replay: one("", &d.save_replay, &d.save_replay),
        };
        if p.pause == p.start_stop {
            warnings.push(format!(
                "hotkeys.pause duplicates start_stop ({}); using {}",
                p.pause, defaults.pause
            ));
            p.pause = defaults.pause;
        }
        if p.save_replay == p.start_stop || p.save_replay == p.pause {
            warnings.push(format!(
                "hotkeys.save_replay duplicates another hotkey ({}); using {}",
                p.save_replay, defaults.save_replay
            ));
            p.save_replay = defaults.save_replay;
        }
        p
    }
}

pub const MAX_REPLAY_SECONDS: u32 = 600;

/// The replay buffer: the last few seconds kept in RAM (encoded), saved on
/// a hotkey.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Replay {
    /// Start it with the tray.
    pub enabled: bool,
    /// Length of a saved replay.
    pub seconds: u32,
    /// RAM cap; the oldest seconds are dropped first.
    pub max_mb: u32,
}

impl Default for Replay {
    fn default() -> Self {
        Self {
            enabled: false,
            seconds: 30,
            max_mb: 500,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub recording: Recording,
    pub replay: Replay,
    pub hotkeys: Hotkeys,
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("APPDATA is not set")]
    NoAppData,
    #[error("writing {path}: {source}")]
    Write {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("serialising settings: {0}")]
    Serialize(#[from] toml::ser::Error),
}

/// `%APPDATA%\khraycorder\config.toml`.
pub fn default_path() -> Result<PathBuf, ConfigError> {
    let appdata = std::env::var_os("APPDATA").ok_or(ConfigError::NoAppData)?;
    Ok(PathBuf::from(appdata)
        .join("khraycorder")
        .join("config.toml"))
}

impl Config {
    /// Parses TOML text. Never fails: problems become warnings and defaults.
    pub fn from_toml(text: &str) -> (Self, Vec<String>) {
        let mut warnings = Vec::new();
        let mut cfg = match toml::from_str::<Config>(text) {
            Ok(c) => c,
            Err(e) => {
                warnings.push(format!(
                    "settings file is not valid ({}); using defaults",
                    e.message().split_whitespace().collect::<Vec<_>>().join(" ")
                ));
                Config::default()
            }
        };
        cfg.validate(&mut warnings);
        (cfg, warnings)
    }

    /// Reads `path`. A missing file is not a problem (defaults, no warning).
    pub fn load(path: &Path) -> (Self, Vec<String>) {
        match std::fs::read_to_string(path) {
            Ok(text) => {
                let (cfg, mut warnings) = Self::from_toml(&text);
                // A file we couldn't read is kept as config.toml.bad, so a later
                // Save (which writes the defaults back) doesn't lose hand edits.
                if toml::from_str::<Config>(&text).is_err() {
                    let bad = path.with_extension("toml.bad");
                    match std::fs::copy(path, &bad) {
                        Ok(_) => warnings.push(format!("a copy was kept as {}", bad.display())),
                        Err(e) => warnings.push(format!("could not keep a copy: {e}")),
                    }
                }
                (cfg, warnings)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (Config::default(), Vec::new()),
            Err(e) => (
                Config::default(),
                vec![format!("reading {}: {e}; using defaults", path.display())],
            ),
        }
    }

    /// Writes `path` atomically (temp file + rename), creating the folder.
    pub fn save(&self, path: &Path) -> Result<(), ConfigError> {
        let text = format!(
            "# khraycorder settings. Edited by the settings window; hand edits are fine too.\n\n{}",
            toml::to_string_pretty(self)?
        );
        let write_err = |source| ConfigError::Write {
            path: path.to_path_buf(),
            source,
        };
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(write_err)?;
        }
        let tmp = path.with_extension("toml.tmp");
        std::fs::write(&tmp, text).map_err(write_err)?;
        std::fs::rename(&tmp, path).map_err(write_err)
    }

    /// Clamps out-of-range numbers back to defaults and checks hotkeys.
    fn validate(&mut self, warnings: &mut Vec<String>) {
        let d = Recording::default();
        let r = &mut self.recording;
        if !(1..=MAX_FPS).contains(&r.fps) {
            warnings.push(format!(
                "recording.fps {} is not 1-{MAX_FPS}; using {}",
                r.fps, d.fps
            ));
            r.fps = d.fps;
        }
        if !(1..=100).contains(&r.quality) {
            warnings.push(format!(
                "recording.quality {} is not 1-100; using {}",
                r.quality, d.quality
            ));
            r.quality = d.quality;
        }
        if r.output_dir
            .as_ref()
            .is_some_and(|p| p.as_os_str().is_empty())
        {
            r.output_dir = None;
        }
        if r.source == SourceKind::Window
            && r.window_exe.trim().is_empty()
            && r.window_title.trim().is_empty()
        {
            warnings.push(
                "recording.source is \"window\" but no window is set; recording the display".into(),
            );
            r.source = SourceKind::Display;
        }
        let dr = Replay::default();
        let rp = &mut self.replay;
        if !(5..=MAX_REPLAY_SECONDS).contains(&rp.seconds) {
            warnings.push(format!(
                "replay.seconds {} is not 5-{MAX_REPLAY_SECONDS}; using {}",
                rp.seconds, dr.seconds
            ));
            rp.seconds = dr.seconds;
        }
        if !(50..=8192).contains(&rp.max_mb) {
            warnings.push(format!(
                "replay.max_mb {} is not 50-8192; using {}",
                rp.max_mb, dr.max_mb
            ));
            rp.max_mb = dr.max_mb;
        }
        // Report bad hotkeys now; callers use `parsed()` for the values.
        let _ = self.hotkeys.parsed(warnings);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_file_is_defaults() {
        let (c, w) = Config::from_toml("");
        assert_eq!(c, Config::default());
        assert!(w.is_empty());
    }

    #[test]
    fn partial_file_keeps_other_defaults() {
        let (c, w) = Config::from_toml("[recording]\nfps = 30\ncodec = \"hevc\"\n");
        assert!(w.is_empty(), "{w:?}");
        assert_eq!(c.recording.fps, 30);
        assert_eq!(c.recording.codec, Codec::Hevc);
        assert_eq!(c.recording.quality, 70);
        assert!(!c.recording.low_latency, "low latency is off by default");
        assert!(!c.recording.gpu_priority, "GPU priority is off by default");
        assert!(c.recording.adaptive_fps, "adaptive fps is on by default");
        assert_eq!(c.hotkeys, Hotkeys::default());
    }

    #[test]
    fn window_source_without_a_window_falls_back() {
        let (c, w) = Config::from_toml(
            "[recording]
source = \"window\"
",
        );
        assert_eq!(c.recording.source, SourceKind::Display);
        assert_eq!(w.len(), 1, "{w:?}");
        let (c, w) = Config::from_toml(
            "[recording]
source = \"window\"
window_exe = \"RDR2.exe\"
",
        );
        assert_eq!(c.recording.source, SourceKind::Window);
        assert!(w.is_empty(), "{w:?}");
        assert_eq!(Config::default().recording.source, SourceKind::Display);
    }

    #[test]
    fn bad_values_fall_back_with_warnings() {
        let (c, w) = Config::from_toml(
            "[recording]\nfps = 0\nquality = 500\n[hotkeys]\nstart_stop = \"R\"\npause = \"Ctrl+Alt+R\"\n",
        );
        assert_eq!(c.recording.fps, 60);
        assert_eq!(c.recording.quality, 70);
        // fps, quality, invalid start_stop, then pause clashing with its default.
        assert_eq!(w.len(), 4, "{w:?}");
        for key in [
            "recording.fps",
            "recording.quality",
            "hotkeys.start_stop",
            "hotkeys.pause duplicates",
        ] {
            assert!(
                w.iter().any(|m| m.starts_with(key)),
                "{key} missing from {w:?}"
            );
        }
        let mut w2 = Vec::new();
        let p = c.hotkeys.parsed(&mut w2);
        // start_stop invalid → default Ctrl+Alt+R; pause then duplicates it → its default.
        assert_eq!(p.start_stop.to_string(), "Ctrl+Alt+R");
        assert_eq!(p.pause.to_string(), "Ctrl+Alt+P");
    }

    #[test]
    fn broken_toml_gives_defaults() {
        let (c, w) = Config::from_toml("[recording\nfps = ");
        assert_eq!(c, Config::default());
        assert_eq!(w.len(), 1);
        let (_, w) = Config::from_toml("[recording]\nfps = \"fast\"\n");
        assert_eq!(w.len(), 1);
    }

    #[test]
    fn save_and_load_round_trip() {
        let dir =
            std::env::temp_dir().join(format!("khraycorder-config-test-{}", std::process::id()));
        let path = dir.join("config.toml");
        let mut c = Config::default();
        c.recording.output_dir = Some(PathBuf::from(r"D:\Clips"));
        c.recording.fps = 144;
        c.recording.mic = true;
        c.recording.low_latency = true;
        c.recording.gpu_priority = true;
        c.recording.adaptive_fps = false;
        c.recording.source = SourceKind::Window;
        c.recording.window_exe = "RDR2.exe".into();
        c.recording.window_title = "Red Dead Redemption 2".into();
        c.hotkeys.pause = "Ctrl+Shift+F9".into();
        c.save(&path).unwrap();
        let (back, w) = Config::load(&path);
        assert!(w.is_empty(), "{w:?}");
        assert_eq!(back, c);
        assert!(!path.with_extension("toml.tmp").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_file_is_silent_defaults() {
        let (c, w) = Config::load(Path::new(r"Z:\definitely\not\here\config.toml"));
        assert_eq!(c, Config::default());
        assert!(w.is_empty());
    }
}

#[cfg(test)]
mod replay_tests {
    use super::*;

    #[test]
    fn replay_section_defaults_and_limits() {
        let (c, w) = Config::from_toml("[replay]\nenabled = true\n");
        assert!(c.replay.enabled && c.replay.seconds == 30 && c.replay.max_mb == 500);
        assert!(w.is_empty());
        let (c, w) = Config::from_toml("[replay]\nseconds = 2\nmax_mb = 99999\n");
        assert_eq!((c.replay.seconds, c.replay.max_mb), (30, 500));
        assert_eq!(w.len(), 2);
    }
}

#[cfg(test)]
mod load_tests {
    use super::*;

    #[test]
    fn an_unreadable_file_is_kept_as_bad() {
        let dir = std::env::temp_dir().join(format!("kc-cfg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, "not [toml ==").unwrap();
        let (cfg, warnings) = Config::load(&path);
        assert_eq!(cfg, Config::default());
        assert!(
            warnings.iter().any(|w| w.contains("config.toml.bad")),
            "{warnings:?}"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("config.toml.bad")).unwrap(),
            "not [toml =="
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
