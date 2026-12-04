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

Notes on the 2026-12-05 RDR2 runs (15 s each, PresentMon 2.6 on RDR2.exe, perf counters 1 s; script kept outside the repo):

- Game FPS loss compares each run with the mean of the baselines just before and after it. The laptop heated up during the session and the baseline fell from 25.3 to 20.4 fps over ~5 minutes, so these numbers are rough (±2 fps). The recording and replay paths do the same work, so the 14% replay result is probably partly drift; it needs a longer, cooler rerun.
- "Added CPU" is khraycorder's own CPU time as a share of all 4 logical cores (total CPU ~70% with the game).
- Added GPU 3D is on the Intel adapter. About half is khraycorder's own process (measured; which of its steps uses it is not yet measured: probably the video processor BGRA->NV12 and encoder pre-processing on the EUs). The other half is in other processes (not broken down; likely DWM, which copies each composed frame for Desktop Duplication). **Over the 5% budget.** The game renders on the 940MX, so Intel 3D is not the game's engine, but the HD 620 shares the 15 W package power with the CPU.
- Capture: DWM presented ~33 frames/s; we acquired ~29/s (missed = presented - acquired ~4/s). 0 pool drops, 0 encoder errors in every run.
