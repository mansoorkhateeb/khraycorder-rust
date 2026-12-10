//! Frame-timing check for a recording: walks the fragments of a fragmented
//! MP4 written by `mux::mp4` and reports the video track's frame durations
//! (gaps between consecutive frames), plus any break between fragments.
//!
//!     cargo run --release -p mux --example frame_gaps -- rec.mp4 [fps] [list_ms]
//!
//! With variable frame rate a long gap is normal when the screen didn't
//! change; on a constantly changing screen every gap should be ~1/fps.

use std::process::ExitCode;

const VIDEO_TRACK: u32 = 1;
const TIMESCALE: f64 = 90_000.0;

fn be32(d: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(d[at..at + 4].try_into().unwrap())
}

fn be64(d: &[u8], at: usize) -> u64 {
    u64::from_be_bytes(d[at..at + 8].try_into().unwrap())
}

/// (name, start, size) of the boxes in `d[from..to]`.
fn children(d: &[u8], from: usize, to: usize) -> Vec<(String, usize, usize)> {
    let mut out = Vec::new();
    let mut at = from;
    while at + 8 <= to {
        let mut size = be32(d, at) as usize;
        if size == 1 {
            size = be64(d, at + 8) as usize;
        } else if size == 0 {
            size = to - at;
        }
        if size < 8 || at + size > to {
            break;
        }
        out.push((
            String::from_utf8_lossy(&d[at + 4..at + 8]).into_owned(),
            at,
            size,
        ));
        at += size;
    }
    out
}

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let Some(path) = args.next() else {
        eprintln!("usage: frame_gaps <file.mp4> [fps]");
        return ExitCode::FAILURE;
    };
    let fps: f64 = args.next().and_then(|s| s.parse().ok()).unwrap_or(60.0);
    // Optional: list every gap longer than this many ms (default: first 15 over 1.5 frames).
    let list_ms: Option<f64> = args.next().and_then(|s| s.parse().ok());
    let d = match std::fs::read(&path) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("{path}: {e}");
            return ExitCode::FAILURE;
        }
    };

    let mut durations: Vec<u32> = Vec::new();
    let mut breaks = 0u32; // tfdt not continuing where the previous fragment ended
    let mut next: Option<u64> = None;
    for (name, at, size) in children(&d, 0, d.len()) {
        if name != "moof" {
            continue;
        }
        for (name, at, size) in children(&d, at + 8, at + size) {
            if name != "traf" {
                continue;
            }
            let parts = children(&d, at + 8, at + size);
            let get = |n: &str| parts.iter().find(|p| p.0 == n).map(|p| p.1);
            let (Some(tfhd), Some(tfdt), Some(trun)) = (get("tfhd"), get("tfdt"), get("trun"))
            else {
                continue;
            };
            if be32(&d, tfhd + 12) != VIDEO_TRACK {
                continue;
            }
            let base = be64(&d, tfdt + 12);
            if next.is_some_and(|n| n != base) {
                breaks += 1;
            }
            // trun flags 0x701: data offset, then (duration, size, flags) per sample.
            let count = be32(&d, trun + 12) as usize;
            let mut t = base;
            for i in 0..count {
                let dur = be32(&d, trun + 20 + i * 12);
                durations.push(dur);
                t += u64::from(dur);
            }
            next = Some(t);
        }
    }
    if durations.is_empty() {
        eprintln!("{path}: no video samples found");
        return ExitCode::FAILURE;
    }

    let ms = |ticks: u32| f64::from(ticks) * 1000.0 / TIMESCALE;
    let frame_ms = 1000.0 / fps;
    let total_s: f64 = durations.iter().map(|&t| ms(t)).sum::<f64>() / 1000.0;
    let mut sorted = durations.clone();
    sorted.sort_unstable();
    let pct = |p: f64| ms(sorted[((sorted.len() - 1) as f64 * p) as usize]);
    // The last frame lasts until the stop time: not a gap between frames.
    let gaps = &durations[..durations.len() - 1];
    let over = |k: f64| gaps.iter().filter(|&&t| ms(t) > frame_ms * k).count();
    let worst = gaps.iter().copied().max().map_or(0.0, ms);

    println!("file:            {path}");
    println!("video frames:    {}", durations.len());
    println!(
        "video duration:  {total_s:.2} s  (average {:.1} fps)",
        durations.len() as f64 / total_s
    );
    println!("fragment breaks: {breaks}");
    println!(
        "frame gap ms:    min {:.2}  median {:.2}  p99 {:.2}  max {:.2}",
        pct(0.0),
        pct(0.5),
        pct(0.99),
        worst
    );
    println!(
        "gaps > 1.5 frames ({:.1} ms): {}   > 2.5 frames: {}   > 100 ms: {}",
        frame_ms * 1.5,
        over(1.5),
        over(2.5),
        gaps.iter().filter(|&&t| ms(t) > 100.0).count()
    );
    if over(1.5) > 0 {
        let mut t = 0.0;
        let mut shown = 0;
        for &g in gaps {
            let hit = match list_ms {
                Some(min) => ms(g) > min,
                None => ms(g) > frame_ms * 1.5 && shown < 15,
            };
            if hit {
                println!("  at {:7.3} s: {:.1} ms", t / 1000.0, ms(g));
                shown += 1;
            }
            t += ms(g);
        }
    }
    ExitCode::SUCCESS
}
