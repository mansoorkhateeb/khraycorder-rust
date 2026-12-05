# khraycorder

A low-overhead screen recorder for Windows, written in Rust. Frames stay on the GPU from capture to encode: DXGI Desktop Duplication, then the D3D11 Video Processor, then Intel Quick Sync through Media Foundation.

## Build

Requires Rust stable with the MSVC toolchain (pinned in `rust-toolchain.toml`).

```powershell
cargo build --release
cargo run --release -p app
```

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
