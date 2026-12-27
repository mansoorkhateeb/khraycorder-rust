<p align="center">
  <img src="docs/images/banner.png" alt="khraycorder: the lean screen recorder for Windows" width="100%">
</p>

<p align="center">
  <b>Record your screen without feeling it.</b><br>
  A tiny, tray-based screen recorder for Windows that keeps every frame on the GPU,<br>
  from capture to the finished MP4, using about 1% CPU while you play, code or browse.
</p>

<p align="center">
  <a href="../../releases/latest"><b>Download</b></a> ·
  <a href="#features">Features</a> ·
  <a href="#using-it">Using it</a> ·
  <a href="#how-it-works">How it works</a> ·
  <a href="#building-from-source">Build</a> ·
  <a href="#benchmarks">Benchmarks</a>
</p>

---

## Why

Most recorders are built to do everything. khraycorder is built to do one thing while costing you
almost nothing: record the screen in the background without taking frames from your game.
It is a single 2 MB `.exe` with no installer, no runtime, no Electron and no network access.
It sits in the tray and uses **0% CPU** until you press a hotkey.

## Features

- **Zero-copy GPU pipeline**: frames are captured, colour-converted and encoded without ever being
  copied to system memory.
- **Hardware encoding** with NVIDIA NVENC or Intel Quick Sync (H.264 or HEVC), whichever GPU drives
  the display. Both are fixed-function, so the encode work lands on the GPU's media engine, not the
  CPU or the 3D engine your game uses.
- **Variable frame rate**: unchanged frames are skipped, so a quiet desktop costs close to nothing
  and makes small files.
- **Replay buffer**: keeps the last 5-600 seconds in RAM (as compressed video, ~100 MB) and saves them
  on a hotkey. It shares the recording's encoder, so recording and replay together cost the same as one.
- **Whole display or a single window** (OBS-style source picker), with the mouse pointer drawn or hidden.
- **System audio + microphone** as separate AAC tracks, in sync.
- **Pause / resume**, with the paused time cut out of the file.
- **Crash-safe files**: fragmented MP4, so a crash or power cut leaves a playable file, never a broken one.
- **Recovers on its own** from resolution changes, UAC prompts and fullscreen switches without
  stopping the recording.
- **Light native UI**: a tray icon that shows the state at a glance, plus a small dark Win32 window for
  controls and settings, drawn on the CPU only when something changes. No GPU-rendered UI runs while
  you record.

<p align="center">
  <img src="docs/images/main-window.png" alt="Main window, Record page" width="45%">
  &nbsp;
  <img src="docs/images/settings.png" alt="Main window, Video settings page" width="45%">
</p>

### Tray icon states

| Icon | State |
|:---:|---|
| <img src="assets/icons/tray-idle-32.png" width="24"> | Ready (nothing running) |
| <img src="assets/icons/tray-recording-32.png" width="24"> | Recording |
| <img src="assets/icons/tray-paused-32.png" width="24"> | Recording, paused |
| <img src="assets/icons/tray-replay-32.png" width="24"> | Replay buffer running |

## Requirements

- Windows 10 (1903 or newer) or Windows 11, 64-bit.
- **A GPU with a hardware encoder driving the display**, either of:
  - **NVIDIA with NVENC**: GeForce GTX 1650 / 1660, any RTX, and most GTX cards since the 600 series, with
    the normal GeForce driver. *New, and not yet run on an NVENC card: the development laptop has none.
    Run `khraycorder --test-encoder` first (below).*
  - **Intel with Quick Sync** (developed and tested on 7th-gen Core / HD 620), including laptops where an
    NVIDIA or AMD GPU is the second (Optimus) GPU.
- AMD encoders are not supported.

khraycorder refuses to fall back to a software encoder, since that would defeat its purpose. If no
hardware encoder is found it says so and stops.

### Check a new PC first

```powershell
khraycorder --list            # each GPU, its displays, and the encoders it has
khraycorder --test-encoder    # encodes 10 s of generated 1080p60 video as H.264 and HEVC
```

`--test-encoder` prints PASS or FAIL and the speed, records nothing from your screen, and leaves two
short test files in `%TEMP%` to look at.

## Install

1. Download `khraycorder-<version>-windows-x64.zip` from [Releases](../../releases/latest).
2. Unzip it anywhere and run `khraycorder.exe`. It appears in the tray (check the `^` overflow area
   and drag it onto the taskbar to keep it visible).

There is no installer and nothing is written outside `%APPDATA%\khraycorder` (settings and logs) and
your recordings folder. To uninstall, delete the folder and `%APPDATA%\khraycorder`.

> The release `.exe` is not code-signed, so Windows SmartScreen may warn the first time.
> Choose **More info → Run anyway**, or build it yourself (below).

To start it with Windows, put a shortcut to `khraycorder.exe` in `shell:startup`.

## Using it

**Left-click** the tray icon to open the window. **Right-click** it for the menu.

| Default hotkey | Action |
|---|---|
| `Ctrl+Alt+R` | Start / stop recording |
| `Ctrl+Alt+P` | Pause / resume |
| `Ctrl+Alt+S` | Save the replay buffer |

Hotkeys can be changed on the **Hotkeys** page. Recordings go to your **Videos** folder by default
(`khraycorder-YYYYMMDD-HHMMSS.mp4`, replays `replay-….mp4`); the **Video** page changes the folder.

The preview in the window is on while the window is open and turns itself off when recording starts,
so it never costs anything during a recording (tick *Show preview* to watch anyway). It never runs
while the window is hidden or minimised.

### Settings

All settings are in the window, and also in `%APPDATA%\khraycorder\config.toml`, which you can edit by hand:

```toml
[recording]
output_dir = 'D:\Clips'     # default: your Videos folder
fps = 60                    # frame-rate cap, 1-240
quality = 70                # 1-100 (higher: sharper, bigger files)
codec = "h264"              # or "hevc" (smaller files; heavy on Intel 7th-gen GPUs)
cursor = true
system_audio = true
mic = false

[replay]
enabled = false             # start the replay buffer with the app
seconds = 30                # 5-600
max_mb = 500                # RAM cap

[hotkeys]
start_stop = "Ctrl+Alt+R"
pause = "Ctrl+Alt+P"
save_replay = "Ctrl+Alt+S"
```

Invalid values fall back to the defaults with a warning in the log. A file that can't be read at
all is kept as `config.toml.bad`.

### Command line

The same exe records from a terminal; any option implies `--record`:

```powershell
khraycorder --duration 60                       # record the primary display for 60 s
khraycorder --window "Notepad" --out clip.mp4   # record one window
khraycorder --region 0,0,1280,720 --fps 30      # record part of the display
khraycorder --list ; khraycorder --list-windows # what can be recorded
khraycorder --help                              # everything else
```

Logs are in `%APPDATA%\khraycorder\logs` (kept 7 days). If it ever crashes, a `crash-<time>.txt`
with the details is written there too.

## How it works

```
 DXGI Desktop Duplication ─┐
 (or Windows.Graphics.     ├─► D3D11 Video Processor ─► NVENC/Quick Sync ─► fragmented-MP4 ─► file
  Capture for one window)  ┘   BGRA → NV12, crop,       H.264 / HEVC MFT    writer (own)    └► replay ring (RAM)
        GPU texture               pointer overlay         (GPU media engine)
                                  (fixed-function)
 WASAPI loopback + mic ────────────────────────────► AAC (Media Foundation) ──┘
```

- Capture and encode run on the GPU that owns the display, chosen explicitly, never the default
  adapter. That matters on Optimus laptops. On a desktop with one NVIDIA card, that card does it all.
- Frames stay in GPU memory from capture until they are compressed: no CPU copies, no per-frame
  allocations, no blocking I/O on the capture thread.
- Colour conversion uses the GPU's fixed-function video processor, not shaders, so it stays off
  the 3D engine your game uses.
- Our own MP4 muxer writes a timestamped fragment per keyframe interval. That keeps variable frame
  rate timing exact (Windows' Sink Writer drifts with VFR) and makes files crash-safe.
- The replay buffer holds **encoded** packets, never raw frames.

The crates: `capture` (adapters, Desktop Duplication, WGC), `convert` (video processor), `encode`
(NVENC, Quick Sync and AAC MFTs, writer thread), `audio` (WASAPI), `mux` (fMP4 writer and replay ring,
pure Rust), `config` (TOML settings) and `app` (tray, hotkeys, window, CLI).

## Security and privacy

- No network access, no telemetry, no update checks.
- Hardened build: ASLR, DEP, Control Flow Guard, and DLLs load from System32 only, so a planted DLL
  next to the exe is ignored.
- Automatic file names never overwrite existing files. `cargo audit` reports no known vulnerabilities in the
  dependencies.

## Building from source

Needs Rust stable with the MSVC toolchain (pinned in `rust-toolchain.toml`) and the Windows 10/11 SDK
(installed with the *Desktop development with C++* workload of Visual Studio Build Tools).

```powershell
cargo build --release          # target\release\khraycorder.exe
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
```

`assets/brand/logo-source.png` is the master logo. The tray icons and `app.ico` in `assets/icons`
are rendered from it ahead of time and embedded in the exe.

## Benchmarks

Target: Acer Aspire E5-576G (i7-7500U, HD 620, 940MX Optimus, 16 GB). Budget: added CPU < 3%, added GPU 3D < 5%, 0 dropped frames.

| Date | Change | Res/fps | Power | Added CPU | Added GPU 3D | Video Encode | Dropped | Game FPS loss |
|---|---|---|---|---|---|---|---|---|
| 2026-12-05 | first measurement, RDR2 borderless (1366x768, game ~24 fps on the 940MX) | 1366x768 / 60 cap | AC | 1.2% | +8.4 pts (ours 4.1, others +4.3) | 6.5% ("Video Decode" engine) | 0 | ~0% (24.6 vs 24.6) |
| 2026-12-05 | same, 30 fps cap | 1366x768 / 30 cap | AC | 1.3% | +8.3 pts (ours 4.1) | 6.4% | 0 | ~3.5% (22.9 vs 23.7) |
| 2026-12-05 | same, replay buffer only (30 s) | 1366x768 / 60 cap | AC | 1.4% | +7.4 pts (ours 3.9) | 6.0% | 0 | ~14% (18.1 vs 20.9), see notes |
| 2026-12-05 (f1faeaa) | own input pool, polled capture, low-latency off, 2-pass cursor; RDR2 standing still, 4 alternating base/rec pairs of 60 s | 1366x768 / 60 cap | AC | 1.3% | +5.1 pts (ours 1.1, others +4.0) | 4.9% ("Video Decode") + 3.3% videoprocessing | 3 of ~6300 | none measurable (22.0 recording vs 21.2 baseline) |

Notes on the f1faeaa run: the game stood still in one scene for all 8 runs (no input). Baselines 20.2/21.2/21.7/21.6 fps, recordings 21.2/22.8/22.9/21.2 fps; 1% lows 13.0 vs 12.9. The recorder kept every frame the game drew (21-23 fps in the files, no gap over 100 ms; 3 pool drops in ~6300 frames). Our process now uses little of the Intel 3D engine (1.1%; conversion runs on the videoprocessing engine, the pointer was hidden in-game). The rest of the +5.1 pts is in other processes, most likely DWM's copy for Desktop Duplication (not broken down): that is now the largest cost, and puts the total at the edge of the 5% budget.

Notes on the earlier 2026-12-05 RDR2 runs (15 s each, PresentMon 2.6 on RDR2.exe, perf counters 1 s; script kept outside the repo):

- Game FPS loss compares each run with the mean of the baselines just before and after it. The laptop heated up during the session and the baseline fell from 25.3 to 20.4 fps over ~5 minutes, so these numbers are rough (±2 fps). The recording and replay paths do the same work, so the 14% replay result is probably partly drift; it needs a longer, cooler rerun.
- "Added CPU" is khraycorder's own CPU time as a share of all 4 logical cores (total CPU ~70% with the game).
- Added GPU 3D is on the Intel adapter. About half is khraycorder's own process (measured; which of its steps uses it is not yet measured: probably the video processor BGRA->NV12 and encoder pre-processing on the EUs). The other half is in other processes (not broken down; likely DWM, which copies each composed frame for Desktop Duplication). **Over the 5% budget.** The game renders on the 940MX, so Intel 3D is not the game's engine, but the HD 620 shares the 15 W package power with the CPU.
- Capture: DWM presented ~33 frames/s; we acquired ~29/s (missed = presented - acquired ~4/s). 0 pool drops, 0 encoder errors in every run.

### Reliability tests (1.0.0)

Run against the release build, driving the app only through its own window messages:

- 60 start/stop cycles, 30 replay-buffer cycles with 60 saves (some within the same second),
  40 rapid pause/resume, start/stop spam at 100 ms, 20 window open/close cycles with preview
  toggles, and 15 replay + recording + preview combinations. **No crash.** Memory, handles,
  threads and GDI/USER objects level off and stop growing (no leaks). All 145 files written
  parse cleanly.
- Edge cases: unreadable or out-of-range config, missing, Unicode or read-only output folder,
  a window that doesn't exist, bad arguments, recordings stopped before the first frame. Each is
  handled with a clear message, nothing is left half-written, and the process never crashes.

## License

[MIT](LICENSE).
