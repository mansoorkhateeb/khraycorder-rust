//! khraycorder — low-overhead screen recorder.

mod audio_thread;
mod debug_dump;
mod hotkey;
mod pause;
mod sink;

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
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
khraycorder — low-overhead screen recorder (milestone 1: capture + timings)

USAGE:
    khraycorder [OPTIONS]

OPTIONS:
    --list              List adapters and displays, then exit
    --output <N>        Capture display #N from --list (default: primary)
    --list-windows      List windows that can be recorded, then exit
    --window <W>        Record one window instead of a display. W is part of its
                        title, #N or a handle (0x...) from --list-windows.
                        Recording stops when the window closes
    --fps <N>           Frame-rate cap, 1-240 (default: 60)
    --duration <SECS>   Stop after SECS seconds (default: until Ctrl+C)
    --out <PATH>        Output file (default: %USERPROFILE%\\Videos\\khraycorder-<time>.mp4)
    --quality <N>       Encoder quality 1-100 (default: 70)
    --codec <C>         h264 or hevc (default: h264). Both use Quick Sync
    --region <X,Y,W,H>  Record only this part of the display (display pixels,
                        rounded down to even numbers)
    --no-cursor         Don't draw the mouse pointer
    --no-audio          Don't record system audio (recorded by default)
    --mic               Also record the default microphone (separate track)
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
        window: None,
        output: OutputSelector::Primary,
        fps: defaults.fps,
        duration: None,
        dump_frame: None,
        out: None,
        codec: codec(defaults.codec),
        quality: defaults.quality,
        region: None,
        cursor: defaults.cursor,
        system_audio: defaults.system_audio,
        mic: defaults.mic,
    };
    let mut it = args.into_iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--list" => out.list = true,
            "--list-windows" => out.list_windows = true,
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
    guard
}

fn print_topology(topo: &Topology) {
    let adapters = topo.adapters();
    let numbered: Vec<Selection> = attached_outputs(adapters).collect();
    let chosen = topo.select(OutputSelector::Primary);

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

    let stop = Arc::new(AtomicBool::new(false));
    let main_thread = thread::current();
    {
        let stop = Arc::clone(&stop);
        let main_thread = main_thread.clone();
        ctrlc::set_handler(move || {
            stop.store(true, Ordering::SeqCst);
            main_thread.unpark();
        })
        .context("installing Ctrl+C handler")?;
    }

    let source = match window {
        Some(handle) => Source::Window(WindowCaptureConfig {
            window: handle,
            fps: args.fps,
            cursor: args.cursor,
        }),
        None => Source::Display(CaptureConfig {
            output: args.output,
            fps: args.fps,
            cursor: args.cursor,
        }),
    };
    let _mf = encode::MfRuntime::start().context("starting Media Foundation")?;
    let freq = capture::sys::qpc_frequency()?;
    let pause = Arc::new(pause::PauseClock::default());

    // Audio first: the encoder needs the track formats when it starts.
    let mut audio = None;
    if args.dump_frame.is_none() && (args.system_audio || args.mic) {
        let mut kinds = Vec::new();
        if args.system_audio {
            kinds.push(audio::SourceKind::System);
        }
        if args.mic {
            kinds.push(audio::SourceKind::Microphone);
        }
        audio = Some(audio_thread::spawn(
            kinds,
            freq,
            Arc::clone(&pause),
            Arc::clone(&stop),
        )?);
    }

    let mode = match &args.dump_frame {
        Some(path) => sink::Mode::Dump(path.clone()),
        None => {
            let path = match &args.out {
                Some(p) => p.clone(),
                None => default_output_path(cfg.recording.output_dir.as_deref())?,
            };
            info!(path = %path.display(), "output file");
            sink::Mode::Record(sink::RecordConfig {
                path,
                codec: args.codec,
                quality: args.quality,
                fps: args.fps,
                audio: audio
                    .as_ref()
                    .map(|a| (a.configs.clone(), a.targets.clone())),
            })
        }
    };
    let region = args.region;
    let capture_thread = {
        let stop = Arc::clone(&stop);
        let pause = Arc::clone(&pause);
        thread::Builder::new()
            .name("capture".into())
            .spawn(move || {
                let result = capture_thread_main(&source, mode, region, &stop, freq, pause);
                // Signal through the flag, not is_finished(): this thread is
                // still running when the main thread wakes.
                stop.store(true, Ordering::SeqCst);
                main_thread.unpark();
                result
            })
            .context("spawning capture thread")?
    };

    // Dropped (unregistered, thread joined) when this function returns.
    let _hotkey = if args.dump_frame.is_none() {
        let mut warnings = Vec::new(); // already logged at load
        let pause_key = cfg.hotkeys.parsed(&mut warnings).pause;
        Some(
            hotkey::HotkeyThread::spawn(Arc::clone(&pause), pause_key)
                .context("spawning hotkey thread")?,
        )
    } else {
        None
    };

    // The main thread sleeps until Ctrl+C, the duration elapses, or capture exits.
    let deadline = args.duration.map(|d| Instant::now() + d);
    while !stop.load(Ordering::SeqCst) && !capture_thread.is_finished() {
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
    stop.store(true, Ordering::SeqCst);

    let totals = capture_thread
        .join()
        .map_err(|_| anyhow!("capture thread panicked"));
    if let Some(a) = audio {
        let _ = a.thread.join();
    }
    log_summary(&totals??);
    Ok(())
}

/// Body of the capture thread: MF runtime, sink, capture loop, finalise.
enum Source {
    Display(CaptureConfig),
    Window(WindowCaptureConfig),
}

fn capture_thread_main(
    source: &Source,
    mode: sink::Mode,
    region: Option<convert::Region>,
    stop: &AtomicBool,
    freq: i64,
    pause: Arc<pause::PauseClock>,
) -> Result<Report> {
    encode::com_init_mta();
    let origin = capture::sys::qpc_now();
    let mut sink = sink::VideoSink::new(mode, region, origin, freq, pause);
    let result = match source {
        Source::Display(cfg) => capture::run(cfg, stop, &mut sink),
        Source::Window(cfg) => capture::run_window(cfg, stop, &mut sink),
    };
    // Finalise the file even if capture failed, so what was recorded is kept.
    let finished = sink.finish();
    info!(
        converted = sink.converted,
        errors = sink.errors,
        "video pipeline summary"
    );
    let totals = result.context("capture failed")?;
    finished?;
    if let Some(e) = sink.failure.take() {
        return Err(e);
    }
    Ok(totals)
}

/// `<dir>/khraycorder-<time>.mp4`; `dir` defaults to the user's Videos folder.
fn default_output_path(dir: Option<&std::path::Path>) -> Result<PathBuf> {
    let dir = match dir {
        Some(d) => d.to_path_buf(),
        None => {
            let profile = std::env::var_os("USERPROFILE").context("USERPROFILE is not set")?;
            PathBuf::from(profile).join("Videos")
        }
    };
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    Ok(dir.join(format!("khraycorder-{}.mp4", encode::local_timestamp())))
}

fn codec(c: config::Codec) -> encode::Codec {
    match c {
        config::Codec::H264 => encode::Codec::H264,
        config::Codec::Hevc => encode::Codec::Hevc,
    }
}

fn main() -> ExitCode {
    // Settings first (they supply option defaults); warnings are logged once
    // logging is up.
    let (cfg, cfg_path, mut cfg_warnings) = match config::default_path() {
        Ok(p) => {
            let (c, w) = config::Config::load(&p);
            (c, Some(p), w)
        }
        Err(e) => (config::Config::default(), None, vec![e.to_string()]),
    };
    let args = match parse_args(std::env::args().skip(1), &cfg.recording) {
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
            }
        );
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
