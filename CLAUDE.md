# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

Project memory for Claude Code. Read this before every task.

## Project

**Low-overhead screen recorder for Windows, written in Rust.** It's like OBS, but lean. The single most important goal: recording must have essentially **zero noticeable impact** on whatever the user is doing (games, coding, browsing). Every design decision is judged against that.

## Target hardware (design for this, test on this)

| Part | Detail | Implication |
|---|---|---|
| Laptop | Acer Aspire E5-576G, Windows 10/11 x64 | |
| CPU | Intel Core i7-7500U, Kaby Lake, 2C/4T | CPU time is scarce. Keep work off the CPU. |
| iGPU | Intel HD Graphics 620 | Quick Sync: **H.264 + HEVC 8-bit encode only. No AV1.** |
| dGPU | NVIDIA GeForce 940MX (Optimus) | **No NVENC. Never use it for encoding.** |
| RAM | 16 GB dual-channel | Replay buffer in RAM is fine (encoded packets only). |

The Intel iGPU drives the display (Optimus). **On this laptop capture and encode must run on the Intel adapter.** Always enumerate adapters explicitly and pick the one that owns the output. Never rely on the default adapter.

**Second target (from 2026-12-27): a desktop with a Ryzen 5 5600 (no iGPU), 2x8 GB, and a GTX 1660 Super or RTX 2060.** The NVIDIA card drives the display, runs the game, and encodes with NVENC (H.264 + HEVC, no AV1). An NVIDIA adapter is accepted only if Windows has an NVENC encoder registered (`allow_nvidia`), so the 940MX is still refused.

## Non-negotiable architecture rules

1. **Zero-copy.** Frames stay in GPU memory from capture until compressed. No CPU readback (`Map` on staging textures) in the hot path, except for explicit debug dumps behind the `--dump-frame <path>` flag. *One exception (2026-12-27):* `convert::cursor_is_full_range` reads back one 128x128 test frame when a converter is created, never while recording (see gotchas, NVIDIA pointer).
2. **Capture:** DXGI Desktop Duplication for displays, Windows.Graphics.Capture for single windows.
3. **Colour conversion and crop:** `ID3D11VideoProcessor` (fixed-function) for BGRA → NV12 and for region crop via the source rect. **No pixel shaders for conversion or scaling.** Default output = native resolution, no scaling.
4. **Encode:** the hardware MFT of the GPU that owns the display (Intel Quick Sync or NVIDIA NVENC, matched by the `VEN_xxxx` attribute) driven directly (async MFT; `MFT_MESSAGE_SET_D3D_MANAGER` with `IMFDXGIDeviceManager`) and muxed by our own fragmented-MP4 writer (`encode/mp4.rs`). No Sink Writer, because it loses time with VFR (see gotchas). The user approved this on 2026-12-03. Fastest preset, quality-based rate control, B-frames 0, GOP 2 s. Low-latency mode is **off by default** (config `recording.low_latency`; user decision 2026-12-05, see gotchas).
5. **Skip unchanged frames** (variable frame rate) using Desktop Duplication's `AccumulatedFrames` / dirty rects, capped at the configured fps.
6. **Audio:** WASAPI loopback + optional mic, AAC via Media Foundation, QPC timestamps for A/V sync.
7. **Container:** fragmented MP4 (or MKV) so crashes don't corrupt files.
8. **Replay buffer** stores **encoded packets**, never raw frames.
9. **No live preview by default.** If one exists, it is off by default and fully idle when hidden. No GPU-rendered UI running while recording. *Exception, user decision 2026-12-05:* the main window's preview is on while the window is shown **before** recording, turns itself off when recording starts (back on when it stops), and the user can turn it on or off at any time. It never runs while the window is hidden, minimised or on another tab.
10. **Recover, don't crash:** handle `DXGI_ERROR_ACCESS_LOST` (resolution change, UAC, fullscreen switch) by recreating the duplication without stopping the recording.

If a task seems to require breaking one of these rules, **stop and explain the trade-off before doing it.**

## Performance budget

Measured at 1080p30 and 1080p60, idle vs recording:

- Added CPU: **< 3%**
- Added GPU 3D engine: **< 5%** (the work should show up under **Video Encode**, not 3D, in Task Manager)
- Dropped frames: **0** under normal desktop use
- Foreground game FPS loss (PresentMon): as close to 0 as possible

Any change to the capture/convert/encode path must be re-benchmarked. Record the results in `README.md`.

## Hot-path coding rules

- No heap allocations per frame. Use texture pools and ring buffers allocated up front.
- No blocking I/O on the capture/encode thread. File writes happen on their own thread.
- Capture thread registered with MMCSS ("Capture" task), and so are the encoder threads (`encoder`, `mft-events`, `mp4-writer`): at normal priority a game using every core starved them for seconds (2026-12-10, see gotchas). The UI thread sleeps when not in use.
- No `println!` or per-frame `info!` logs. Use `trace!` or aggregated stats (once per second max).
- Don't raise GPU scheduling priority in ways that steal from the foreground app. *Exception, user decision 2026-12-20:* opt-in `recording.gpu_priority` (settings checkbox "Raise GPU priority while recording (experimental)", CLI `--gpu-priority`, **off by default**). Only while an encoder session runs (`encode/gpu_priority.rs`), it sets the process GPU scheduling class to HIGH (never REALTIME) and `SetGPUThreadPriority(7)` on the device, then restores both. Works without admin (checked 2026-12-20). Not yet measured in a game: compare the `encoder 1s` lines and the game's FPS with it on and off before changing the default.

## Workspace layout

The repo root (`khraycorder/`) is the Cargo workspace root. There is no extra `recorder/` subfolder.

```
khraycorder/
├── Cargo.toml            # workspace
├── rust-toolchain.toml   # stable, x86_64-pc-windows-msvc
├── crates/
│   ├── capture/          # adapter selection, Desktop Duplication, WGC, cursor
│   ├── convert/          # D3D11 Video Processor: BGRA -> NV12, crop
│   ├── encode/           # Quick Sync MFT + AAC, writer thread outputs (file, replay), codec settings
│   ├── audio/            # WASAPI loopback + mic, AAC
│   ├── mux/              # fragmented-MP4 writer, replay ring (pure Rust)
│   ├── config/           # TOML config in %APPDATA%\khraycorder
│   └── app/              # binary: tray, hotkeys, main window (main_window.rs, preview.rs), orchestration
└── README.md             # includes the benchmark results table
```

Toolchain: Rust stable on the MSVC target (`x86_64-pc-windows-msvc`), pinned in `rust-toolchain.toml`. The `windows` crate needs MSVC, so don't use the GNU toolchain.

Inside `capture`: every DXGI/D3D11 `unsafe` call is in `dxgi.rs`, and QPC/MMCSS/DPI calls are in `sys.rs`. Window capture (WGC, window enumeration) `unsafe` calls are in `wgc.rs`, and its loop is `window_session.rs`. `topology`, `limiter`, `stats` and `backoff` are pure and unit-tested. `session.rs` is the loop. It holds each acquired frame until just before the next `AcquireNextFrame`, which is Microsoft's recommended pattern. In milestone 2, the video processor reads the frame's texture directly while it is held, so there is no extra GPU copy.

## Rust conventions

- Use the official `windows` crate (windows-rs) for all Win32/COM/WinRT APIs.
- Keep `unsafe` inside small wrapper modules with a `// SAFETY:` comment on each block. The rest of the code uses safe wrappers.
- Errors: `thiserror` in library crates, `anyhow` in `app`. Never `unwrap()` in the hot path. Prefer explicit recovery.
- Logging: `tracing` + `tracing-subscriber`; log file in `%APPDATA%\khraycorder\logs`.
- Format with `cargo fmt`; `cargo clippy -- -D warnings` must pass.
- UI: native Win32 or similarly light. No Electron, no webview, no always-on GPU UI. The main window is real Win32 controls, custom-drawn on the CPU (`paint.rs`: GDI text, GDI+ shapes). Colours come from the logo; only the record button gets the magenta-violet sweep.

## Commands

```powershell
cargo build --release          # release profile uses LTO, opt-level 3, codegen-units 1
cargo run --release -p app     # tray mode: no args (binary: khraycorder.exe); settings in %APPDATA%\khraycorder\config.toml
cargo run --release -p app -- --record --duration 10  # record from the command line (any option implies --record)
cargo run --release -p app -- --list                  # adapters/displays and their #numbers
cargo run --release -p app -- --fps 30 --duration 60  # capture with per-second timing logs
cargo test --workspace
cargo test -p capture                      # one crate
cargo test -p capture <test_name>          # one test (substring match)
cargo test -p capture <module::test_name> -- --exact --nocapture   # --exact needs the full path
cargo run --release -p app -- --dump-frame out.nv12   # debug: dump one frame (only CPU readback allowed)
cargo clippy --workspace -- -D warnings
cargo fmt --all
```

Release profile in the workspace `Cargo.toml`:

```toml
[profile.release]
opt-level = 3
lto = "fat"
codegen-units = 1
panic = "abort"
```

## Milestones

Work one milestone at a time. Each must build, run and be verified before moving on. Update the checkboxes as you go.

- [x] 1. Enumerate adapters/outputs; Desktop Duplication on the Intel adapter; log frame timings
- [x] 2. Video Processor BGRA → NV12 on GPU; verify with a single-frame debug dump (`--dump-frame <path>`)
- [x] 3. Hardware H.264 encode via MF Sink Writer to fragmented MP4 (video only); confirm "Video Encode" engine usage in Task Manager (on HD 620 it shows as "Video Decode", see gotchas)
- [x] 4. WASAPI loopback + mic audio with A/V sync (beeps exactly 1.00 s apart; AAC round-trip delay 0; ~70 ms audio-after-video in the flash/beep test, likely the test's own SoundPlayer latency)
- [x] 5. Cursor, region crop, window capture (WGC), HEVC, pause/resume
- [x] 6. Global hotkeys, tray icon, settings window, TOML config (tray idle 0 ms CPU; settings window checked by function and layout maths, not yet by eye)
- [x] 7. Replay buffer (encoded packets in RAM, save on hotkey): shares the recording encoder; tray toggle + Ctrl+Alt+S (hotkey registration verified, the key itself not pressed in tests)
- [ ] 8. Benchmarks vs the performance budget; record results in README

## Known risks / gotchas

- **Optimus:** Desktop Duplication fails with `DXGI_ERROR_UNSUPPORTED` if the device is on the wrong adapter. Always use the adapter that owns the output. **Per-app GPU preference (measured 2026-12-13, fresh Windows install):** with no Windows graphics preference for khraycorder.exe, the NVIDIA driver moved the process to the 940MX and DXGI listed the panel under NVIDIA, so every recording failed with `WrongAdapter`. `app/src/gpu_pref.rs` now writes "Power saving" (`HKCU\Software\Microsoft\DirectX\UserGpuPreferences`, value name = exe path, `GpuPreference=1;`) at startup when the user has no entry for the exe, before any DXGI call; it takes effect in the same process. An existing entry is left alone; the `WrongAdapter` error text says how to fix it by hand.
- **Kaby Lake + Media Foundation:** the Intel hardware MFT may reject some attribute combinations. Query `ICodecAPI` support before setting properties and fall back gracefully. Log which encoder MFT was actually picked; **fail loudly if it falls back to a software encoder.**
- **NV12 sizes:** width and height must be even. Align crop rects accordingly.
- **Desktop Duplication** returns no frame when nothing changed. That's expected, not an error (it's how VFR works).
- **Protected content** (DRM video, some UAC/secure-desktop moments) shows as black. Handle it without crashing.
- **Laptop power:** test on AC power and on battery. Quick Sync clocks drop on battery.
- **Task Manager naming on HD 620 (measured):** Quick Sync encode shows up under the **"Video Decode"** engine, not "Video Encode". On Gen9 the same fixed-function media engine (VDBOX) does both. The encoder also uses a little of the **3D** engine (~0.8% at 1366x768, probably motion search on the shader units). Judge the budget by the 3D engine staying under 5%.
- **MF sample pool buffers** start with a current length of 0. `WriteSample` then fails with E_INVALIDARG, so set the length to the buffer's maximum before submitting.
- **Sink Writer fMP4 + VFR is broken (measured):** Windows' fragmented-MP4 sink writes no per-fragment start time and gives the last sample of each fragment a 1/fps duration, so with uneven frame times the video track shrinks (8 s recording → 6.5 s video). That's why we mux ourselves with `tfdt` per fragment.
- **Keyframes with VFR:** GOP is counted in frames, so a quiet desktop got a keyframe only every 10+ s. `encoder_loop` now forces one every `gop_seconds` of media time (`KeyframeClock` + `CODECAPI_AVEncVideoForceKeyFrame`). Measured: 12 s of desktop at 60 fps cap went from 1 to 6 keyframes. Milestone 7 cuts at these.
- **Pause (Ctrl+Alt+P):** the file output (`encode/output.rs`, `FileClock`) cuts the paused span out of the file's time base; capture and audio timestamps stay continuous. When no replay buffer needs frames, the capture loop also releases its frame and stops calling `AcquireNextFrame`. Desktop Duplication accumulates the changes, so the first acquire after resume returns the current screen, stamped at the resume time. Measured (before the file-side pause, same capture behaviour): a change made mid-pause shows at exactly the resume point (1.99 s in a 12 s run with 4 s paused; audio 7.98 s).
- **Replay buffer + recording share one encoder (user decision, 2026-12-05):** a capture session's writer thread feeds an optional file and an optional `mux::replay::ReplayRing`; the tray starts/stops either through `OutputControl` while the session runs. A file starting or resuming needs a keyframe: it must be forced on the first frame *stamped at or after* that moment (`EncMsg::ForceKey(at)`); forcing "the next input frame" hit an older queued frame and lost up to 2 s. Audio reaches the writer ~0.35 s before the video of the same moment, so the ring keeps one extra GOP and picks clip audio by timestamp. Measured: replay buffer alone ~0.4% CPU, ~100 MB process RAM at 1366x768.
- **WGC (window capture), measured on Windows 10:** (a) a window that isn't changing still delivers a frame every refresh, so `--window` runs at the fps cap where Desktop Duplication would skip frames (642x512 test window: ~1.4% total CPU, static frames ~90 bytes each). Win10 has no dirty-region API for WGC; a possible fix is Desktop Duplication dirty rects intersected with the window rect. (b) `GraphicsCaptureItem.Closed` did not fire when the window closed, so the loop checks `IsWindow` on every 100 ms timeout. (c) `SystemRelativeTime` is DWM's *target* present time and can be ahead of QPC now: clamp it. (d) Captures the whole window including the title bar. The yellow border can only be turned off on Windows 11.
- **DWM cost of capture (measured 2026-12-05, 800x500 window changing at 60 fps, capture only):** Desktop Duplication makes DWM use +4.6 to +4.9 pts more Intel 3D (RDR2: +4.0); it scales partly with frames acquired (small animation: +2.2 at 60 fps, +1.0 at 15). WGC of the whole monitor is worse (+6.3, our CPU 3.7%). WGC of just the window: +1.9 (our CPU 1.5%). So the tray has a source picker ("Record" submenu, config `recording.source = "display" | "window"` + `window_exe`/`window_title`, found again by `capture::window::find_saved`); a missing window falls back to the display with a notification. Window mode on Win10 keeps the yellow border and records only that window; the pointer setting applies when capture starts (WGC draws it).
- **Main window (2026-12-05):** opened by left-clicking the tray icon (right-click: menu). Record tab: source list (whole display or an open window), preview, Record/Pause/Replay/Save replay, live status (time, size, fps, drops) refreshed once a second only while visible and something runs; other tabs hold the settings. The global hotkeys are released only while the Hotkeys tab is the active window. **One Desktop Duplication per process:** a second `DuplicateOutput` fails with E_INVALIDARG, so while a recording or the replay buffer runs the preview is drawn by the recording sink from its own frames (`Shared::preview`, at most 10 fps, one atomic load per frame when off), and `main_window::release_preview` stops the standalone preview capture before a session starts. Measured on a quiet desktop: window + preview 0.1% CPU, 0 3D, 1.5% videoprocessing, DWM +1.2 pts 3D; minimised or closed: 0.
- **Games missing from the window pickers (2026-12-06, Valorant):** a fullscreen game minimises itself when you alt-tab to the tray or main window, so the pickers list minimised windows too (marked `[minimised]`; capture starts when the window is restored). Some games pad their titles (`"VALORANT  "`) and anti-cheat may hide the exe name, so title matching (`find_saved`, `find_window`) trims both sides. Not tested against Valorant itself (Vanguard risk); only unit tests and the window list. **Minimised at start (2026-12-10):** the first window size fixes the file's resolution, and a minimised window (or a stale frame right after restore) is ~160x28, so a Valorant recording came out at 160x28. `window_session::size_ok` now skips frames while the window is minimised and a first frame whose size doesn't match the window's DWM bounds (gives up after 60 frames).
- **CPU starvation by games (measured 2026-12-10):** Valorant (~100 fps on the 940MX) uses all 4 threads of the i7-7500U. Only the capture thread had MMCSS, so the encoder threads stalled for seconds (27 min clip: 17 fps average, gaps up to 20 s, 44,678 pool drops) and WGC's normal-priority `FrameArrived` thread fired up to 2.2 s late. Fix: MMCSS "Capture" on the encoder threads (`encode::mmcss_boost`), and `WindowCapture::next` polls the frame pool every 4 ms from the boosted capture thread. Test with 8 busy-loop processes (scratchpad `wintestun.ps1`): gaps > 100 ms 49-55 -> 0, worst gap 200-400 ms -> 51-67 ms, frames in file x2. Still ~350 pool drops per 20 s under that load (file ~39 fps of 60). Part of that was our own `sample-pool` helper thread not being scheduled: in a real Valorant clip it never found the pool empty, yet the capture thread dropped 566 frames for lack of a ready one. Since 1.0.2 the capture thread picks a free texture itself (no helper thread). A/B 2026-12-13 (640x360 test window, 8 burners, 4 pairs): no measurable difference; drops went to whichever build ran first in a pair (38/36/27/17 vs 0-7), so that synthetic test is dominated by warm-up, not the code. Needs a real game session to judge. The rest is the Intel MFT's own threads, which are not ours to boost.
- **Encoder throughput under a game (logs 2026-12-14/18, Valorant, display capture, build 1.0.1):** capture accepted ~60 frames/s but the encoder sustained only ~24-36 fps (17,084 encoded + 9,755 pool drops in 490 s; `pool_empty_waits` 75,620 = the encoder really held all 10 textures, not a helper-thread problem). At a 30 fps cap: 16-19% drops. **OBS on the same laptop is not clean either** (its logs, 30 fps, game capture on the 940MX, QSV fed from system memory, CBR 5000): 36-83% "lagged frames due to rendering lag" + 3-14% "skipped due to encoding lag" on 2026-12-18; 0.6-13% on 2026-12-19. Different game moments, so not a head-to-head. OBS raises GPU priority (`D3DKMTSetProcessSchedulingPriorityClass` + `SetGPUThreadPriority`) **only on non-Intel adapters**; ours runs on Intel, so that is not the missing piece. Since 2026-12-20 the encoder thread logs `encoder 1s` (frames_in, packets_out, pool_drops, queued = waiting for the MFT to ask, in_mft, lat_avg/max_us = ProcessInput -> packet, input_max_us). Quiet desktop baseline: in_mft=2, latency ≈ one frame interval (the MFT returns frame N when N+1 arrives), 0 drops. Next game session: read these lines to tell GPU starvation (latency up, in_mft high) from the MFT not asking for input (queued high).
- **Adaptive fps (2026-12-20, config `recording.adaptive_fps`, on by default; CLI `--no-adaptive-fps`; settings checkbox):** instead of random pool-empty drops, `encode::adaptive::RateGovernor` (pure, unit-tested; owned by `app/src/sink.rs`) judges each second of frames. More than 5% dropped (and at least 2): one step down the ladder cap, 3/4, 1/2, 1/3, 1/4 (floor 10 fps). After 10 clean seconds with enough frames offered (a quiet desktop doesn't count), one step up. A step up that fails within 3 s doubles the wait (max 160 s), and 30 s held resets it. The capture loops poll `FrameSink::fps_cap()` each iteration and retune `FrameLimiter::set_fps` (clamped to the configured cap), so the frames kept stay evenly spaced. Changes are logged as "encoder behind: lowering the frame rate" / "encoder keeping up: raising the frame rate". Verified on a quiet desktop (no changes, 0 drops); not yet seen stepping in a real game.
- **AAC MFT** rejects input samples without a timestamp (`MF_E_NO_SAMPLE_TIMESTAMP`).
- **Encoder MFT name:** the Intel MFT publishes no friendly name, only its hardware URL and `VEN_8086`. That's enough to log and verify.
- **Encoder throughput (measured 2026-12-05, 1366x768 animated desktop at 60 fps):** before these fixes only ~27 of 60 fps reached the file. Three causes. (a) MF's `AllocateSample` took ~30 ms per call while the Intel MFT encoded, so `encode` now owns its input pool (`SamplePool`: 10 NV12 textures each wrapped once in an `IMFSample`; a slot is free when only the pool holds a reference; since 1.0.2 the capture thread picks one itself, see the CPU starvation gotcha). (b) Waiting inside `AcquireNextFrame` holds the D3D11 device lock the encoder needs (`ProcessInput` 46 ms), so the capture loop polls with timeout 0 + 1 ms sleeps, paced to the fps slot, and waits inside DXGI only after 500 ms without frames. (c) Low-latency mode keeps one frame in flight (~30 ms), capping encoding at ~33 fps, so it is off by default. After the fixes: 59.8 fps, all frames encoded, 0 drops, ~1.3% CPU. Frame gaps in the file (`cargo run --release -p mux --example frame_gaps -- <file.mp4> 60`): median 16.67 ms, 6-8 single-refresh gaps (~33 ms) per 23 s, none longer.
- **Intel 3D engine (measured 2026-12-05, 1366x768, constant 60 changes/s):** a `VideoProcessorBlt` with the cursor as a second stream runs entirely on the 3D engine (5.7%); single-stream BGRA->NV12 runs on the fixed-function videoprocessing engine (0% 3D). So `convert` does pass 1 single-stream for the whole picture, then pass 2 only over the even-aligned patch under the cursor (`geometry::cursor_patch`); checked on synthetic images by `cargo run --release -p convert --example cursor_check` (outside the patch +-1 level, Intel snaps the cursor to even pixels). Pass 2 still costs ~2.5% 3D (fixed per-Blt overhead); it is skipped when the pointer is hidden (usual in fullscreen games). The H.264 MFT itself uses ~3.4% 3D at 60 fps (fewer reference frames: no change). **HEVC uses ~21% 3D** on Kaby Lake: prefer H.264. Totals: our process ~5.2% 3D with cursor, ~3.4% without; DWM adds ~2.2 points for Desktop Duplication.

- **NVENC through Media Foundation (2026-12-27, NOT YET RUN ON REAL HARDWARE):** the dev laptop has no NVENC, so only the vendor selection, the D3D11 conversion on the 940MX and the whole path on Intel are tested. Follows Chromium's handling of the NVIDIA MFT: `Flush()` the D3D11 context before submitting (the MFT may otherwise read an old picture), NV12 pool textures with RENDER_TARGET + SHADER_RESOURCE, nominal sample durations, and SPS/PPS from `MF_MT_MPEG_SEQUENCE_HEADER` when not in-band. First step on the new PC: `khraycorder --test-encoder`.
- **NVIDIA pointer colours (measured 2026-12-27, 940MX):** in the cursor pass the driver writes the cursor stream in full range (white = luma 255, not 235) whatever colour space is set; everything else is right. `convert` asks the driver once with a tiny test frame and, only if needed, squeezes the cursor image to 16-235. Check any GPU with `cargo run --release -p convert --example color_check -- <adapter>`.
- **One GPU for game and recorder:** on the desktop, conversion shares the NVIDIA card with the game. If frames drop in heavy games, try `recording.gpu_priority` (off by default).
- **Custom-drawn controls (2026-12-27):** never compare `PCWSTR`s with `==` (compares addresses; it silently skipped our subclassing). An owner-drawn combo whose WM_DRAWITEM invalidates itself repaints forever: `combo_proc` must own WM_PAINT. After UI changes check that the open window uses 0 CPU when idle.

## Working style for Claude

- Before writing code for a milestone, give a short plan and any risks.
- Prefer small, reviewable changes. Explain any deviation from this file and why.
- When unsure whether something costs performance, measure it. Don't guess.
- Keep this file up to date when architecture decisions change.
## Release notes for maintainers (1.0.0, 2026-12-05)

- **Branding:** `assets/brand/logo-source.png` is the user's master logo. Tray icons (`assets/icons/tray-<state>-<size>.png`, states idle/recording/paused/replay, sizes 16-64) and `assets/icons/app.ico` are rendered from it ahead of time (System.Drawing script, not in the repo) and embedded: tray PNGs via `include_bytes!` in `icons.rs`, the `.ico` plus version info via `crates/app/khraycorder.rc` (`embed-resource`, needs the Windows SDK's `rc.exe`). README images are in `docs/images`.
- **Hardening:** `.cargo/config.toml` enables Control Flow Guard; `build.rs` adds `/DEPENDENTLOADFLAG:0x800` (DLLs from System32 only). Panics write `logs\crash-<time>.txt` synchronously (panic = abort would lose the buffered log).
- **Files:** automatic names are reserved atomically (`recorder::reserve_path`, `-2`, `-3`… suffixes); a recording stopped before its first keyframe removes its empty file and reports "too short"; a write failure (disk full) closes the file at once and the tray leaves recording mode. Writer threads hand finished-file events to the tray through a queue (`FILE_EVENTS`), never a pointer in a window message.
- **Config:** an unparseable `config.toml` is copied to `config.toml.bad` before defaults are used.
- **Preview:** `PreviewDrawer`'s `Drop` presents one black frame, so a stopped preview never leaves the last desktop frame in the window (it would also leak into screenshots).
- **Release package:** `scripts/release.ps1` builds `dist/khraycorder.exe`, `dist/khraycorder-<version>-windows-x64.zip` (exe + `scripts/README.txt` + LICENSE if present) and `SHA256SUMS.txt`, in its own `target/package`. The C runtime is linked in (`+crt-static`, since 1.1.0; 1.0.x needed the VC++ runtime) and the script fails if a runtime DLL is still imported. It remaps Cargo/rustup/repo paths so the build machine's user folder isn't baked into the exe (it checks). `dist/` is gitignored.
