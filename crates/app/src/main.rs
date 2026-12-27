//! khraycorder — low-overhead screen recorder.

mod audio_thread;
mod debug_dump;
mod gpu_pref;
mod hardware;
mod hotkey;
mod icons;
mod main_window;
mod paint;
mod pause;
mod preview;
mod recorder;
mod selftest;
mod sink;
mod tray;

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use capture::dxgi::Topology;
use capture::topology::{attached_outputs, OutputSelector, Selection};
use capture::{CaptureConfig, Report, WindowCaptureConfig};
use tracing::{error, info, warn};
use tracing_appender::non_blocking::WorkerGuard;
use tracing_appender::rolling::{RollingFileAppender, Rotation};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{fmt, EnvFilter};

const USAGE: &str = "\
khraycorder — low-overhead screen recorder

USAGE:
    khraycorder              Run in the tray (hotkeys and menu)
    khraycorder [OPTIONS]    Record from the command line

OPTIONS:
    --record            Record now (the default when any other option is given)
    --list              List adapters and displays, then exit
    --output <N>        Capture display #N from --list (default: primary)
    --list-windows      List windows that can be recorded, then exit
    --test-encoder      Check that recording works on this PC: encodes 10 s of
                        generated 1080p60 video (H.264, then HEVC) on the GPU,
                        prints the speed, then exits. Captures nothing
    --window <W>        Record one window instead of a display. W is part of its
                        title, #N or a handle (0x...) from --list-windows.
                        Recording stops when the window closes
    --fps <N>           Frame-rate cap, 1-240 (default: 60)
    --duration <SECS>   Stop after SECS seconds (default: until Ctrl+C)
    --out <PATH>        Output file (default: %USERPROFILE%\\Videos\\khraycorder-<time>.mp4)
    --quality <N>       Encoder quality 1-100 (default: 70)
    --codec <C>         h264 or hevc (default: h264). Encoded by the GPU your
                        monitor is on: NVENC on NVIDIA, Quick Sync on Intel.
                        On Intel HD 620 HEVC loads the 3D engine ~6x more
    --region <X,Y,W,H>  Record only this part of the display (display pixels,
                        rounded down to even numbers)
    --no-cursor         Don't draw the mouse pointer
    --no-audio          Don't record system audio (recorded by default)
    --mic               Also record the default microphone (separate track)
    --gpu-priority      Experimental: raise GPU priority while recording, so a
                        game starves the encoder less (can cost game FPS)
    --no-adaptive-fps   Keep the fps cap even when the encoder falls behind
                        (default: lower it, so frames stay evenly spaced)
    --dump-frame <PATH> Debug: convert one frame, write PATH.nv12 + PATH.png, exit
    -h, --help          Show this help

While recording, the pause hotkey (default Ctrl+Alt+P) pauses and resumes;
paused time is left out of the file.

Defaults for fps, quality, codec, cursor, audio, output folder and hotkeys come
from %APPDATA%\\khraycorder\\config.toml; options above override them.

Logs: console and %APPDATA%\\khraycorder\\logs. Set RUST_LOG=debug for more.";

#[derive(Debug, PartialEq)]
struct Args {
    list: bool,
    list_windows: bool,
    test_encoder: bool,
    window: Option<String>,
    output: OutputSelector,
    fps: u32,
    duration: Option<Duration>,
    dump_frame: Option<PathBuf>,
    out: Option<PathBuf>,
    codec: encode::Codec,
    quality: u32,
    region: Option<convert::Region>,
    cursor: bool,
    system_audio: bool,
    mic: bool,
    gpu_priority: bool,
    adaptive_fps: bool,
}

/// `x,y,w,h` in display pixels. Odd values are rounded down to even later.
fn parse_region(v: &str) -> Result<convert::Region> {
    let n: Vec<u32> = v
        .split(',')
        .map(|p| p.trim().parse::<u32>())
        .collect::<Result<_, _>>()
        .with_context(|| format!("--region expects x,y,width,height, got `{v}`"))?;
    let [x, y, width, height] = n[..] else {
        bail!("--region expects 4 numbers (x,y,width,height), got `{v}`");
    };
    if width < 2 || height < 2 {
        bail!("--region width and height must be at least 2");
    }
    Ok(convert::Region {
        x,
        y,
        width,
        height,
    })
}

/// `Ok(None)` means help was printed.
fn parse_args<I: IntoIterator<Item = String>>(
    args: I,
    defaults: &config::Recording,
) -> Result<Option<Args>> {
    let mut out = Args {
        list: false,
        list_windows: false,
        test_encoder: false,
        window: None,
        output: OutputSelector::Primary,
        fps: defaults.fps,
        duration: None,
        dump_frame: None,
        out: None,
        codec: recorder::codec(defaults.codec),
        quality: defaults.quality,
        region: None,
        cursor: defaults.cursor,
        system_audio: defaults.system_audio,
        mic: defaults.mic,
        gpu_priority: defaults.gpu_priority,
        adaptive_fps: defaults.adaptive_fps,
    };
    let mut it = args.into_iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--list" => out.list = true,
            "--list-windows" => out.list_windows = true,
            "--test-encoder" => out.test_encoder = true,
            "--record" => {} // command-line mode (also implied by any option)
            "--window" => out.window = Some(value(&mut it, "--window")?),
            "--output" => {
                let v = value(&mut it, "--output")?;
                out.output =
                    OutputSelector::Index(v.parse().with_context(|| {
                        format!("--output expects a display number, got `{v}`")
                    })?);
            }
            "--fps" => {
                let v = value(&mut it, "--fps")?;
                let fps: u32 = v
                    .parse()
                    .with_context(|| format!("--fps expects a number, got `{v}`"))?;
                if !(1..=240).contains(&fps) {
                    bail!("--fps must be between 1 and 240, got {fps}");
                }
                out.fps = fps;
            }
            "--duration" => {
                let v = value(&mut it, "--duration")?;
                let secs: u64 = v
                    .parse()
                    .with_context(|| format!("--duration expects whole seconds, got `{v}`"))?;
                if secs == 0 {
                    bail!("--duration must be at least 1 second");
                }
                out.duration = Some(Duration::from_secs(secs));
            }
            "--out" => out.out = Some(PathBuf::from(value(&mut it, "--out")?)),
            "--quality" => {
                let v = value(&mut it, "--quality")?;
                let q: u32 = v
                    .parse()
                    .with_context(|| format!("--quality expects 1-100, got `{v}`"))?;
                if !(1..=100).contains(&q) {
                    bail!("--quality must be between 1 and 100, got {q}");
                }
                out.quality = q;
            }
            "--codec" => {
                let v = value(&mut it, "--codec")?;
                out.codec = match v.to_ascii_lowercase().as_str() {
                    "h264" | "avc" => encode::Codec::H264,
                    "hevc" | "h265" => encode::Codec::Hevc,
                    _ => bail!("--codec expects h264 or hevc, got `{v}`"),
                };
            }
            "--region" => out.region = Some(parse_region(&value(&mut it, "--region")?)?),
            "--no-cursor" => out.cursor = false,
            "--no-audio" => out.system_audio = false,
            "--mic" => out.mic = true,
            "--gpu-priority" => out.gpu_priority = true,
            "--no-adaptive-fps" => out.adaptive_fps = false,
            "--dump-frame" => {
                out.dump_frame = Some(PathBuf::from(value(&mut it, "--dump-frame")?));
            }
            "-h" | "--help" => {
                println!("{USAGE}");
                return Ok(None);
            }
            other => bail!("unknown argument `{other}` (try --help)"),
        }
    }
    if out.window.is_some() && out.region.is_some() {
        bail!("--region can't be combined with --window");
    }
    Ok(Some(out))
}

fn value(it: &mut impl Iterator<Item = String>, flag: &str) -> Result<String> {
    it.next().with_context(|| format!("{flag} needs a value"))
}

fn log_dir() -> Result<PathBuf> {
    let appdata = std::env::var_os("APPDATA").context("APPDATA is not set")?;
    let dir = PathBuf::from(appdata).join("khraycorder").join("logs");
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    Ok(dir)
}

/// Console + daily log file. File writes happen on tracing-appender's own
/// thread, never on the capture thread. Keep the guard alive until exit.
fn init_logging() -> Option<WorkerGuard> {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let console = fmt::layer().with_writer(std::io::stderr).with_ansi(false);

    let file = log_dir().and_then(|dir| {
        RollingFileAppender::builder()
            .rotation(Rotation::DAILY)
            .filename_prefix("khraycorder")
            .filename_suffix("log")
            .max_log_files(7)
            .build(&dir)
            .context("opening log file")
    });
    let (file_layer, guard, file_err) = match file {
        Ok(appender) => {
            let (writer, guard) = tracing_appender::non_blocking(appender);
            (
                Some(fmt::layer().with_writer(writer).with_ansi(false)),
                Some(guard),
                None,
            )
        }
        Err(e) => (None, None, Some(e)),
    };

    tracing_subscriber::registry()
        .with(filter)
        .with(console)
        .with(file_layer)
        .init();
    if let Some(e) = file_err {
        warn!(error = %format!("{e:#}"), "file logging disabled");
    }
    match GPU_PREF.get() {
        Some(gpu_pref::GpuPref::Set) => {
            info!("GPU preference set to Power saving for this exe (keeps capture on the integrated GPU)")
        }
        Some(gpu_pref::GpuPref::Existing(v)) => {
            info!(value = %v, "GPU preference for this exe (left as is)")
        }
        Some(gpu_pref::GpuPref::Failed(e)) => warn!(error = %e, "could not set the GPU preference"),
        None => {}
    }
    guard
}

/// Result of `gpu_pref::ensure_power_saving`, logged once logging is up.
static GPU_PREF: std::sync::OnceLock<gpu_pref::GpuPref> = std::sync::OnceLock::new();

fn print_topology(topo: &Topology) {
    let adapters = topo.adapters();
    let numbered: Vec<Selection> = attached_outputs(adapters).collect();
    let chosen = topo.select(OutputSelector::Primary, hardware::nvenc_available());

    for (ai, a) in adapters.iter().enumerate() {
        println!(
            "Adapter {ai}: {}\n    vendor {} ({:#06x}), device {:#06x}, VRAM {} MiB, shared {} MiB{}",
            a.name,
            a.vendor_name(),
            a.vendor_id,
            a.device_id,
            a.dedicated_video_memory >> 20,
            a.shared_system_memory >> 20,
            if a.software { ", software (never used)" } else { "" },
        );
        if !a.software {
            let has = |c| encode::has_hardware_encoder(a.vendor_id, c);
            let yes_no = |b| if b { "yes" } else { "no" };
            println!(
                "    {}: H.264 {}, HEVC {}",
                hardware::encoder_name(a.vendor_id),
                yes_no(has(encode::Codec::H264)),
                yes_no(has(encode::Codec::Hevc)),
            );
        }
        if a.outputs.is_empty() {
            println!("    (no outputs)");
        }
        for (oi, o) in a.outputs.iter().enumerate() {
            let here = Selection {
                adapter: ai,
                output: oi,
            };
            let label = numbered
                .iter()
                .position(|s| *s == here)
                .map_or_else(|| " -".to_string(), |n| format!("#{n}"));
            println!(
                "    {label}  {}  {}x{} at ({}, {})  {:?}{}{}",
                o.name,
                o.rect.width(),
                o.rect.height(),
                o.rect.left,
                o.rect.top,
                o.rotation,
                if o.is_primary() { "  [primary]" } else { "" },
                if !o.attached { "  [detached]" } else { "" },
            );
        }
    }
    match chosen {
        Ok(s) => println!(
            "\nDefault capture: {} on {}. Use --output <#> to pick another display.",
            adapters[s.adapter].outputs[s.output].name, adapters[s.adapter].name
        ),
        Err(e) => println!("\nDefault capture would fail: {e}"),
    }
}

fn print_windows(list: &[capture::window::WindowInfo]) {
    if list.is_empty() {
        println!("No recordable windows found.");
        return;
    }
    for (i, w) in list.iter().enumerate() {
        println!(
            "#{i:<3} {:#010x}  {:>5}x{:<5} {}{}",
            w.handle,
            w.width,
            w.height,
            w.title,
            if w.minimized { "  [minimised]" } else { "" },
        );
    }
    println!(
        "
Record one with --window \"<part of the title>\" (or its #N / 0x handle)."
    );
}

fn log_summary(r: &Report) {
    info!(
        seconds = %format!("{:.1}", r.seconds),
        sent = r.sent(),
        avg_fps = %format!("{:.1}", r.sent_fps()),
        accepted = r.accepted,
        pointer_frames = r.pointer_frames,
        flushed = r.flushed,
        acquired = r.acquired,
        rate_skipped = r.rate_skipped,
        mouse_only = r.mouse_only,
        timeouts = r.timeouts,
        missed = r.missed,
        protected = r.protected_masked,
        interruptions = r.interruptions,
        lat_avg_us = r.latency_us.map(|l| l.avg),
        lat_max_us = r.latency_us.map(|l| l.max),
        "capture summary"
    );
}

fn real_main(args: Args, cfg: &config::Config) -> Result<()> {
    info!(version = env!("CARGO_PKG_VERSION"), "khraycorder starting");
    if let Err(e) = capture::sys::enable_per_monitor_dpi_awareness() {
        warn!(error = %e, "could not set per-monitor DPI awareness; duplication may fall back to DuplicateOutput");
    }

    if args.list {
        let topo = Topology::enumerate().context("enumerating adapters")?;
        print_topology(&topo);
        return Ok(());
    }
    if args.list_windows {
        print_windows(&capture::wgc::list_windows());
        return Ok(());
    }

    if args.test_encoder {
        return selftest::run(args.output, args.quality);
    }

    // Resolve the window now, so a bad name fails before anything starts.
    let window = match &args.window {
        Some(q) => {
            let list = capture::wgc::list_windows();
            let w = capture::window::find_window(&list, q)?;
            info!(title = %w.title, handle = %format_args!("{:#x}", w.handle), width = w.width, height = w.height, "recording window");
            if w.minimized {
                warn!("the window is minimised: recording starts when it is restored");
            }
            Some(w.handle)
        }
        None => None,
    };

    let source = match window {
        Some(handle) => recorder::Source::Window(WindowCaptureConfig {
            window: handle,
            fps: args.fps,
            cursor: args.cursor,
            allow_nvidia: hardware::nvenc_available(),
        }),
        None => recorder::Source::Display(CaptureConfig {
            output: args.output,
            fps: args.fps,
            cursor: args.cursor,
            allow_nvidia: hardware::nvenc_available(),
        }),
    };
    let output = match &args.dump_frame {
        Some(path) => recorder::Output::Dump(path.clone()),
        None => recorder::Output::Encode {
            path: Some(match &args.out {
                Some(p) => {
                    if let Some(dir) = p.parent().filter(|d| !d.as_os_str().is_empty()) {
                        std::fs::create_dir_all(dir)
                            .with_context(|| format!("creating {}", dir.display()))?;
                    }
                    p.clone()
                }
                None => recorder::default_output_path(cfg.recording.output_dir.as_deref())?,
            }),
            codec: args.codec,
            quality: args.quality,
            fps: args.fps,
            low_latency: cfg.recording.low_latency,
            gpu_priority: args.gpu_priority,
            adaptive_fps: args.adaptive_fps,
        },
    };
    let request = recorder::Request {
        source,
        output,
        region: args.region,
        system_audio: args.system_audio,
        mic: args.mic,
        replay: None,
        show_cursor: args.cursor,
        on_file_done: None,
    };

    // The main thread sleeps until Ctrl+C, the duration elapses, or capture
    // ends by itself; each of those unparks it.
    let main_thread = thread::current();
    let recording = {
        let main_thread = main_thread.clone();
        recorder::Recording::start(request, move || main_thread.unpark())?
    };
    {
        let stop = recording.stop_flag();
        ctrlc::set_handler(move || {
            stop.store(true, Ordering::SeqCst);
            main_thread.unpark();
        })
        .context("installing Ctrl+C handler")?;
    }

    // Dropped (unregistered, thread joined) when this function returns.
    let _hotkey = if args.dump_frame.is_none() {
        let mut warnings = Vec::new(); // already logged at load
        let pause_key = cfg.hotkeys.parsed(&mut warnings).pause;
        Some(
            hotkey::HotkeyThread::spawn(recording.shared(), pause_key)
                .context("spawning hotkey thread")?,
        )
    } else {
        None
    };

    let deadline = args.duration.map(|d| Instant::now() + d);
    while !recording.is_finished() {
        match deadline {
            Some(d) => {
                let now = Instant::now();
                if now >= d {
                    break;
                }
                thread::park_timeout(d - now);
            }
            None => thread::park(),
        }
    }
    log_summary(&recording.stop()?);
    Ok(())
}

/// No arguments: tray mode. Logs go to the file (the console is closed when
/// it was opened just for us).
fn tray_main(
    cfg: config::Config,
    cfg_path: Option<PathBuf>,
    mut cfg_warnings: Vec<String>,
) -> ExitCode {
    tray::detach_console_if_owned();
    let _log_guard = init_logging();
    info!(
        version = env!("CARGO_PKG_VERSION"),
        "khraycorder starting (tray)"
    );
    if let Err(e) = capture::sys::enable_per_monitor_dpi_awareness() {
        warn!(error = %e, "could not set per-monitor DPI awareness");
    }
    if let Some(p) = &cfg_path {
        info!(path = %p.display(), "settings");
    }
    for w in cfg_warnings.drain(..) {
        warn!("settings: {w}");
    }
    match tray::run(cfg, cfg_path) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            error!("{e:#}");
            ExitCode::FAILURE
        }
    }
}

/// panic = "abort": the buffered log writer would lose the message, so a
/// panic also goes straight to `logsash-<time>.txt` (synchronously),
/// then to the log. A file being recorded stays playable (fragmented MP4).
fn install_panic_hook() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let text = format!(
            "khraycorder {} crashed
{info}

thread: {}

{}
",
            env!("CARGO_PKG_VERSION"),
            std::thread::current().name().unwrap_or("?"),
            std::backtrace::Backtrace::force_capture()
        );
        if let Ok(dir) = log_dir() {
            let path = dir.join(format!("crash-{}.txt", encode::local_timestamp()));
            let _ = std::fs::write(path, &text);
        }
        tracing::error!(panic = %info, "crashed");
        default(info);
    }));
}

fn main() -> ExitCode {
    install_panic_hook();
    // Before anything touches DXGI: hybrid laptops need it (see gpu_pref.rs).
    let _ = GPU_PREF.set(gpu_pref::ensure_power_saving());
    // Settings first (they supply option defaults); warnings are logged once
    // logging is up.
    let (cfg, cfg_path, mut cfg_warnings) = match config::default_path() {
        Ok(p) => {
            let (c, w) = config::Config::load(&p);
            (c, Some(p), w)
        }
        Err(e) => (config::Config::default(), None, vec![e.to_string()]),
    };
    let raw: Vec<String> = std::env::args().skip(1).collect();
    if raw.is_empty() {
        return tray_main(cfg, cfg_path, cfg_warnings);
    }
    let args = match parse_args(raw, &cfg.recording) {
        Ok(Some(a)) => a,
        Ok(None) => return ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e:#}\n\n{USAGE}");
            return ExitCode::FAILURE;
        }
    };
    let _log_guard = init_logging();
    if let Some(p) = &cfg_path {
        info!(path = %p.display(), "settings");
    }
    for w in cfg_warnings.drain(..) {
        warn!("settings: {w}");
    }
    match real_main(args, &cfg) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            error!("{e:#}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(s: &[&str]) -> Result<Option<Args>> {
        parse_args(
            s.iter().map(|a| a.to_string()),
            &config::Recording::default(),
        )
    }

    #[test]
    fn defaults() {
        let a = parse(&[]).unwrap().unwrap();
        assert_eq!(
            a,
            Args {
                list: false,
                list_windows: false,
                test_encoder: false,
                window: None,
                output: OutputSelector::Primary,
                fps: 60,
                duration: None,
                dump_frame: None,
                out: None,
                codec: encode::Codec::H264,
                quality: 70,
                region: None,
                cursor: true,
                system_audio: true,
                mic: false,
                gpu_priority: false,
                adaptive_fps: true,
            }
        );
        assert!(parse(&["--test-encoder"]).unwrap().unwrap().test_encoder);
        assert!(parse(&["--gpu-priority"]).unwrap().unwrap().gpu_priority);
    }

    #[test]
    fn all_options() {
        let a = parse(&["--output", "1", "--fps", "30", "--duration", "10", "--list"])
            .unwrap()
            .unwrap();
        assert_eq!(a.output, OutputSelector::Index(1));
        assert_eq!(a.fps, 30);
        assert_eq!(a.duration, Some(Duration::from_secs(10)));
        assert!(a.list);
    }

    #[test]
    fn codec_option() {
        let a = parse(&["--codec", "HEVC"]).unwrap().unwrap();
        assert_eq!(a.codec, encode::Codec::Hevc);
        let a = parse(&["--codec", "h264"]).unwrap().unwrap();
        assert_eq!(a.codec, encode::Codec::H264);
        assert!(parse(&["--codec", "av1"]).is_err());
    }

    #[test]
    fn region_option() {
        let a = parse(&["--region", "100, 50,641,481"]).unwrap().unwrap();
        assert_eq!(
            a.region,
            Some(convert::Region {
                x: 100,
                y: 50,
                width: 641,
                height: 481
            })
        );
        assert!(parse(&["--region", "1,2,3"]).is_err());
        assert!(parse(&["--region", "1,2,3,x"]).is_err());
        assert!(parse(&["--region", "0,0,1,100"]).is_err());
    }

    #[test]
    fn rejects_bad_input() {
        assert!(parse(&["--fps", "0"]).is_err());
        assert!(parse(&["--fps", "500"]).is_err());
        assert!(parse(&["--fps"]).is_err());
        assert!(parse(&["--output", "x"]).is_err());
        assert!(parse(&["--duration", "0"]).is_err());
        assert!(parse(&["--bogus"]).is_err());
    }
}
