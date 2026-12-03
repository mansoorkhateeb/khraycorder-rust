//! Dev tool: inspect a recording with Media Foundation's source reader.
//!
//!     cargo run --release -p encode --example probe -- <file.mp4>
//!
//! Prints per-track timing (video frame count, span, gaps) and, for audio
//! tracks, the start time of every "beep" (RMS rising out of silence), which
//! is how A/V sync and drift are checked against a known test signal.

use windows::core::{GUID, HSTRING};
use windows::Win32::Media::MediaFoundation::*;

fn main() -> windows::core::Result<()> {
    let path = std::env::args().nth(1).expect("usage: probe <file.mp4>");
    encode::com_init_mta();
    let _mf = encode::MfRuntime::start().expect("MFStartup");
    // SAFETY: plain MF calls on objects we own; buffers are locked/unlocked in pairs.
    unsafe {
        for stream in 0u32..4 {
            let reader = MFCreateSourceReaderFromURL(&HSTRING::from(path.as_str()), None)?;
            let Ok(native) = reader.GetCurrentMediaType(stream) else {
                break;
            };
            let major = native.GetGUID(&MF_MT_MAJOR_TYPE)?;
            reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
            reader.SetStreamSelection(stream, true)?;
            if major == MFMediaType_Audio {
                probe_audio(&reader, stream)?;
            } else {
                probe_video(&reader, stream, native.GetGUID(&MF_MT_SUBTYPE)?)?;
                if std::env::args().any(|a| a == "--flashes") {
                    probe_flashes(&path, stream)?;
                }
            }
        }
    }
    Ok(())
}

/// Decodes to RGB32 and reports when the picture's mean brightness jumps from
/// dark to bright (the flash in the A/V sync test).
unsafe fn probe_flashes(path: &str, stream: u32) -> windows::core::Result<()> {
    let attrs = {
        let mut a = None;
        MFCreateAttributes(&mut a, 1)?;
        a.unwrap()
    };
    attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1)?;
    let r = MFCreateSourceReaderFromURL(&HSTRING::from(path), &attrs)?;
    r.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
    r.SetStreamSelection(stream, true)?;
    let rgb = MFCreateMediaType()?;
    rgb.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
    rgb.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)?;
    r.SetCurrentMediaType(stream, None, &rgb)?;
    let mut lumas = Vec::new();
    loop {
        let mut flags = 0u32;
        let mut ts = 0i64;
        let mut sample = None;
        r.ReadSample(
            stream,
            0,
            None,
            Some(&mut flags),
            Some(&mut ts),
            Some(&mut sample),
        )?;
        if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
            break;
        }
        let Some(sample) = sample else { continue };
        let buf = sample.ConvertToContiguousBuffer()?;
        let mut p = std::ptr::null_mut();
        let mut len = 0u32;
        buf.Lock(&mut p, None, Some(&mut len))?;
        let px = std::slice::from_raw_parts(p, len as usize);
        // Every 97th pixel is plenty for a mean.
        let (mut sum, mut cnt) = (0u64, 0u64);
        for c in px.as_chunks::<4>().0.iter().step_by(97) {
            sum += u64::from(c[0]) + u64::from(c[1]) + u64::from(c[2]);
            cnt += 3;
        }
        buf.Unlock()?;
        lumas.push((ts, sum as f64 / cnt.max(1) as f64));
    }
    let (lo, hi) = lumas
        .iter()
        .fold((f64::MAX, f64::MIN), |(lo, hi), &(_, l)| {
            (lo.min(l), hi.max(l))
        });
    let mid = (lo + hi) / 2.0;
    let mut onsets = Vec::new();
    let mut bright = true;
    for &(ts, l) in &lumas {
        if !bright && l > mid {
            onsets.push(ts as f64 / 1e7);
        }
        bright = l > mid;
    }
    let list: Vec<String> = onsets.iter().map(|t| format!("{t:.2}")).collect();
    println!("  flash onsets (s): {}", list.join(" "));
    Ok(())
}

unsafe fn probe_video(
    r: &IMFSourceReader,
    stream: u32,
    subtype: GUID,
) -> windows::core::Result<()> {
    let (mut n, mut first, mut last, mut max_gap) = (0u64, None, 0i64, 0i64);
    loop {
        let mut flags = 0u32;
        let mut ts = 0i64;
        let mut sample = None;
        r.ReadSample(
            stream,
            0,
            None,
            Some(&mut flags),
            Some(&mut ts),
            Some(&mut sample),
        )?;
        if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
            break;
        }
        if sample.is_none() {
            continue;
        }
        if n > 0 {
            max_gap = max_gap.max(ts - last);
        }
        first.get_or_insert(ts);
        last = ts;
        n += 1;
    }
    let first = first.unwrap_or(0);
    let codec = if subtype == MFVideoFormat_H264 {
        "H.264"
    } else if subtype == MFVideoFormat_HEVC {
        "HEVC"
    } else {
        "?"
    };
    println!(
        "stream {stream}: video {codec}, {n} frames, {:.3}s .. {:.3}s, avg {:.1} fps, max gap {:.0} ms",
        first as f64 / 1e7,
        last as f64 / 1e7,
        n as f64 / ((last - first).max(1) as f64 / 1e7),
        max_gap as f64 / 1e4
    );
    Ok(())
}

unsafe fn probe_audio(r: &IMFSourceReader, stream: u32) -> windows::core::Result<()> {
    let pcm = MFCreateMediaType()?;
    pcm.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
    pcm.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)?;
    pcm.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
    r.SetCurrentMediaType(stream, None, &pcm)?;
    let t = r.GetCurrentMediaType(stream)?;
    let rate = t.GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND)?;
    let ch = t.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS)? as usize;

    let mut first_ts = None;
    let mut samples: Vec<i16> = Vec::new();
    loop {
        let mut flags = 0u32;
        let mut ts = 0i64;
        let mut sample = None;
        r.ReadSample(
            stream,
            0,
            None,
            Some(&mut flags),
            Some(&mut ts),
            Some(&mut sample),
        )?;
        if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
            break;
        }
        let Some(sample) = sample else { continue };
        first_ts.get_or_insert(ts);
        let buf = sample.ConvertToContiguousBuffer()?;
        let mut p = std::ptr::null_mut();
        let mut len = 0u32;
        buf.Lock(&mut p, None, Some(&mut len))?;
        samples.extend_from_slice(std::slice::from_raw_parts(
            p as *const i16,
            len as usize / 2,
        ));
        buf.Unlock()?;
    }
    let first = first_ts.unwrap_or(0) as f64 / 1e7;
    let frames = samples.len() / ch.max(1);
    println!(
        "stream {stream}: audio {rate} Hz x{ch}, {:.3}s .. {:.3}s",
        first,
        first + frames as f64 / f64::from(rate)
    );
    // 10 ms RMS windows; an onset is a window above threshold after >=200 ms quiet.
    let win = rate as usize / 100 * ch;
    let mut onsets = Vec::new();
    let mut quiet = 100;
    for (i, w) in samples.chunks(win.max(1)).enumerate() {
        let rms = (w.iter().map(|&s| f64::from(s).powi(2)).sum::<f64>() / w.len() as f64).sqrt();
        if rms > 300.0 {
            if quiet >= 20 {
                onsets.push(first + i as f64 * 0.01);
            }
            quiet = 0;
        } else {
            quiet += 1;
        }
    }
    let list: Vec<String> = onsets.iter().map(|t| format!("{t:.2}")).collect();
    println!("  beep onsets (s): {}", list.join(" "));
    let deltas: Vec<String> = onsets
        .windows(2)
        .map(|w| format!("{:.2}", w[1] - w[0]))
        .collect();
    println!("  intervals (s):   {}", deltas.join(" "));
    Ok(())
}
