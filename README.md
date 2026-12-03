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
| | | | | | | | | |
