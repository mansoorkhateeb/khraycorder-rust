//! Fragmented MP4 writer (ISO/IEC 14496-12). Pure: writes to any
//! `Write + Seek`, unit-tested.
//!
//! Layout: `ftyp` `moov` then (`moof` `mdat`)* then `mfra`. Every fragment
//! carries its own start time (`tfdt`), so the timeline never depends on
//! summed durations, and a crash loses at most the fragment being built.
//! At finish the durations in `moov` are patched in place and an `mfra`
//! index is appended for fast seeking.

use std::io::{self, Seek, SeekFrom, Write};

use crate::settings::Codec;

/// How much media a fragment holds before it is written.
pub const FRAGMENT_SECONDS: i64 = 1;
/// Safety valve: write a fragment early if its payload grows past this.
const FRAGMENT_MAX_BYTES: usize = 32 << 20;
const MOVIE_TIMESCALE: u32 = 1000;

#[derive(Debug, Clone)]
pub enum TrackKind {
    Video {
        codec: Codec,
        width: u32,
        height: u32,
        /// avcC / hvcC payload.
        config: Vec<u8>,
    },
    Audio {
        sample_rate: u32,
        channels: u16,
        /// AudioSpecificConfig.
        asc: Vec<u8>,
        bitrate: u32,
    },
}

#[derive(Debug, Clone)]
pub struct TrackSpec {
    pub kind: TrackKind,
    pub timescale: u32,
    /// Duration given to the last sample when no end time is known.
    pub default_duration: u32,
}

#[derive(Debug, Clone, Copy)]
struct Sample {
    pts: i64,
    size: u32,
    key: bool,
}

struct Track {
    spec: TrackSpec,
    id: u32,
    /// Samples not yet written. All but the last have known durations
    /// (the gap to the next one); the last waits for its successor.
    samples: Vec<Sample>,
    data: Vec<u8>,
    last_pts: Option<i64>,
    /// End of the last written sample, in track timescale.
    end: i64,
    /// (time, moof offset, traf number, sample number) for `tfra`.
    index: Vec<(i64, u64, u32, u32)>,
}

impl Track {
    fn is_video(&self) -> bool {
        matches!(self.spec.kind, TrackKind::Video { .. })
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub struct MuxStats {
    pub fragments: u64,
    pub samples: u64,
    pub bytes: u64,
}

pub struct Mp4Writer<W: Write + Seek> {
    out: W,
    pos: u64,
    tracks: Vec<Track>,
    sequence: u32,
    /// Offsets of duration fields to patch at finish.
    mvhd_duration_at: u64,
    mehd_duration_at: u64,
    tkhd_duration_at: Vec<u64>,
    scratch: Vec<u8>,
    pub stats: MuxStats,
}

impl<W: Write + Seek> Mp4Writer<W> {
    /// Writes `ftyp` + `moov`. Track IDs are 1.. in the given order.
    pub fn new(mut out: W, specs: Vec<TrackSpec>) -> io::Result<Self> {
        let mut b = BoxBuf::default();
        write_ftyp(&mut b, &specs);
        let mut tkhd_at = Vec::new();
        let (mvhd_at, mehd_at) = write_moov(&mut b, &specs, &mut tkhd_at);
        out.write_all(&b.v)?;
        let tracks = specs
            .into_iter()
            .enumerate()
            .map(|(i, spec)| Track {
                spec,
                id: i as u32 + 1,
                samples: Vec::with_capacity(512),
                data: Vec::with_capacity(1 << 20),
                last_pts: None,
                end: 0,
                index: Vec::new(),
            })
            .collect();
        Ok(Self {
            out,
            pos: b.v.len() as u64,
            tracks,
            sequence: 0,
            mvhd_duration_at: mvhd_at as u64,
            mehd_duration_at: mehd_at as u64,
            tkhd_duration_at: tkhd_at.into_iter().map(|o| o as u64).collect(),
            scratch: Vec::with_capacity(16 << 10),
            stats: MuxStats::default(),
        })
    }

    /// Adds one sample. `pts` is in the track's timescale and should
    /// increase; equal/backwards values are nudged forward by one tick.
    pub fn push(&mut self, track: usize, pts: i64, data: &[u8], key: bool) -> io::Result<()> {
        let Some(t) = self.tracks.get_mut(track) else {
            return Ok(());
        };
        let pts = match t.last_pts {
            Some(last) if pts <= last => last + 1,
            _ => pts,
        };
        t.last_pts = Some(pts);
        t.samples.push(Sample {
            pts,
            size: data.len() as u32,
            key,
        });
        t.data.extend_from_slice(data);
        let span = pts - t.samples[0].pts;
        let due = span >= FRAGMENT_SECONDS * i64::from(t.spec.timescale)
            || t.data.len() >= FRAGMENT_MAX_BYTES;
        if due {
            self.flush_fragment(None)?;
        }
        Ok(())
    }

    /// Writes every sample whose duration is known. With `ends`, also the
    /// held last sample of each track (finish).
    fn flush_fragment(&mut self, ends: Option<&[Option<i64>]>) -> io::Result<()> {
        // How many samples of each track go into this fragment.
        let counts: Vec<usize> = self
            .tracks
            .iter()
            .map(|t| {
                if ends.is_some() {
                    t.samples.len()
                } else {
                    t.samples.len().saturating_sub(1)
                }
            })
            .collect();
        if counts.iter().all(|&c| c == 0) {
            return Ok(());
        }
        self.sequence += 1;
        let moof_at = self.pos;

        let mut b = BoxBuf {
            v: std::mem::take(&mut self.scratch),
        };
        b.v.clear();
        let moof = b.begin(b"moof");
        let mfhd = b.full(b"mfhd", 0, 0);
        b.u32(self.sequence);
        b.end(mfhd);
        let mut offset_fields = Vec::with_capacity(self.tracks.len());
        let mut traf_number = 0u32;
        for (ti, t) in self.tracks.iter_mut().enumerate() {
            let n = counts[ti];
            if n == 0 {
                continue;
            }
            traf_number += 1;
            let traf = b.begin(b"traf");
            let tfhd = b.full(b"tfhd", 0, 0x02_0000); // default-base-is-moof
            b.u32(t.id);
            b.end(tfhd);
            let tfdt = b.full(b"tfdt", 1, 0);
            b.u64(t.samples[0].pts as u64);
            b.end(tfdt);
            let trun = b.full(b"trun", 0, 0x701); // offset, duration, size, flags
            b.u32(n as u32);
            offset_fields.push((b.v.len(), ti));
            b.u32(0); // data offset, patched below
            let end_pts = ends.and_then(|e| e.get(ti).copied().flatten());
            for i in 0..n {
                let s = t.samples[i];
                let next = match t.samples.get(i + 1) {
                    Some(nx) => nx.pts,
                    None => match end_pts {
                        Some(e) if e > s.pts => e,
                        _ => s.pts + i64::from(t.spec.default_duration),
                    },
                };
                let duration = (next - s.pts).clamp(1, i64::from(u32::MAX)) as u32;
                b.u32(duration);
                b.u32(s.size);
                b.u32(if s.key { 0x0200_0000 } else { 0x0101_0000 });
                if s.key && (t.is_video() || i == 0) {
                    t.index.push((s.pts, moof_at, traf_number, i as u32 + 1));
                }
                t.end = next;
            }
            b.end(trun);
            b.end(traf);
        }
        b.end(moof);

        // Payload layout: each track's bytes in traf order.
        let moof_len = b.v.len();
        let mut data_pos = moof_len as u64 + 8;
        let mut lens = vec![0usize; self.tracks.len()];
        for &(field, ti) in &offset_fields {
            let t = &self.tracks[ti];
            let len: usize = t.samples[..counts[ti]]
                .iter()
                .map(|s| s.size as usize)
                .sum();
            lens[ti] = len;
            b.v[field..field + 4].copy_from_slice(&(data_pos as u32).to_be_bytes());
            data_pos += len as u64;
        }
        let mdat_len = data_pos - moof_len as u64;
        self.out.write_all(&b.v)?;
        self.out.write_all(&(mdat_len as u32).to_be_bytes())?;
        self.out.write_all(b"mdat")?;
        for (ti, t) in self.tracks.iter_mut().enumerate() {
            let n = counts[ti];
            if n == 0 {
                continue;
            }
            self.out.write_all(&t.data[..lens[ti]])?;
            t.data.drain(..lens[ti]);
            t.samples.drain(..n);
            self.stats.samples += n as u64;
        }
        self.out.flush()?;
        self.pos += moof_len as u64 + mdat_len;
        self.stats.fragments += 1;
        self.stats.bytes = self.pos;
        self.scratch = b.v;
        Ok(())
    }

    /// Writes the remaining samples, the `mfra` index and the final
    /// durations. `ends[i]`: end time of track `i` in its timescale (the
    /// last sample lasts until then), or `None` for its default duration.
    pub fn finish(mut self, ends: &[Option<i64>]) -> io::Result<(W, MuxStats)> {
        self.flush_fragment(Some(ends))?;

        // mfra
        let mut b = BoxBuf::default();
        let mfra = b.begin(b"mfra");
        for t in &self.tracks {
            if t.index.is_empty() {
                continue;
            }
            let tfra = b.full(b"tfra", 1, 0);
            b.u32(t.id);
            b.u32(0x3F); // 4-byte traf/trun/sample numbers
            b.u32(t.index.len() as u32);
            for &(time, moof, traf, sample) in &t.index {
                b.u64(time as u64);
                b.u64(moof);
                b.u32(traf);
                b.u32(1);
                b.u32(sample);
            }
            b.end(tfra);
        }
        let mfro = b.full(b"mfro", 0, 0);
        let total = b.v.len() + 4;
        b.u32(total as u32);
        b.end(mfro);
        b.end(mfra);
        self.out.write_all(&b.v)?;

        // Durations (movie timescale).
        let movie: Vec<u64> = self
            .tracks
            .iter()
            .map(|t| {
                (i128::from(t.end.max(0)) * i128::from(MOVIE_TIMESCALE)
                    / i128::from(t.spec.timescale.max(1))) as u64
            })
            .collect();
        let longest = movie.iter().copied().max().unwrap_or(0);
        self.patch_u32(self.mvhd_duration_at, longest as u32)?;
        self.patch_u64(self.mehd_duration_at, longest)?;
        for (i, &d) in movie.iter().enumerate() {
            self.patch_u32(self.tkhd_duration_at[i], d as u32)?;
        }
        self.out.seek(SeekFrom::End(0))?;
        self.out.flush()?;
        self.stats.bytes = self.pos + b.v.len() as u64;
        Ok((self.out, self.stats))
    }

    fn patch_u32(&mut self, at: u64, v: u32) -> io::Result<()> {
        self.out.seek(SeekFrom::Start(at))?;
        self.out.write_all(&v.to_be_bytes())
    }

    fn patch_u64(&mut self, at: u64, v: u64) -> io::Result<()> {
        self.out.seek(SeekFrom::Start(at))?;
        self.out.write_all(&v.to_be_bytes())
    }
}

// --- box building ---------------------------------------------------------

#[derive(Default)]
struct BoxBuf {
    v: Vec<u8>,
}

impl BoxBuf {
    fn u8(&mut self, x: u8) {
        self.v.push(x);
    }
    fn u16(&mut self, x: u16) {
        self.v.extend_from_slice(&x.to_be_bytes());
    }
    fn u32(&mut self, x: u32) {
        self.v.extend_from_slice(&x.to_be_bytes());
    }
    fn u64(&mut self, x: u64) {
        self.v.extend_from_slice(&x.to_be_bytes());
    }
    fn bytes(&mut self, x: &[u8]) {
        self.v.extend_from_slice(x);
    }
    fn zeros(&mut self, n: usize) {
        self.v.resize(self.v.len() + n, 0);
    }
    /// Starts a box; returns its offset for [`end`](Self::end).
    fn begin(&mut self, fourcc: &[u8; 4]) -> usize {
        let at = self.v.len();
        self.u32(0);
        self.bytes(fourcc);
        at
    }
    fn full(&mut self, fourcc: &[u8; 4], version: u8, flags: u32) -> usize {
        let at = self.begin(fourcc);
        self.u32((u32::from(version) << 24) | (flags & 0xFF_FFFF));
        at
    }
    fn end(&mut self, at: usize) {
        let size = (self.v.len() - at) as u32;
        self.v[at..at + 4].copy_from_slice(&size.to_be_bytes());
    }
    fn matrix(&mut self) {
        for x in [0x0001_0000u32, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000] {
            self.u32(x);
        }
    }
}

fn write_ftyp(b: &mut BoxBuf, specs: &[TrackSpec]) {
    let at = b.begin(b"ftyp");
    b.bytes(b"isom");
    b.u32(0x200);
    b.bytes(b"isom");
    b.bytes(b"iso6");
    b.bytes(b"mp41");
    for s in specs {
        if let TrackKind::Video { codec, .. } = s.kind {
            b.bytes(match codec {
                Codec::H264 => b"avc1",
                Codec::Hevc => b"hvc1",
            });
        }
    }
    b.end(at);
}

/// Returns the offsets of the mvhd and mehd duration fields; pushes each
/// tkhd duration offset into `tkhd_at`.
fn write_moov(b: &mut BoxBuf, specs: &[TrackSpec], tkhd_at: &mut Vec<usize>) -> (usize, usize) {
    let moov = b.begin(b"moov");

    let mvhd = b.full(b"mvhd", 0, 0);
    b.u32(0); // creation
    b.u32(0); // modification
    b.u32(MOVIE_TIMESCALE);
    let mvhd_duration = b.v.len();
    b.u32(0);
    b.u32(0x0001_0000); // rate 1.0
    b.u16(0x0100); // volume 1.0
    b.zeros(10);
    b.matrix();
    b.zeros(24);
    b.u32(specs.len() as u32 + 1); // next track id
    b.end(mvhd);

    for (i, s) in specs.iter().enumerate() {
        let id = i as u32 + 1;
        let trak = b.begin(b"trak");
        let tkhd = b.full(b"tkhd", 0, 3); // enabled, in movie
        b.u32(0);
        b.u32(0);
        b.u32(id);
        b.u32(0);
        tkhd_at.push(b.v.len());
        b.u32(0); // duration
        b.zeros(8);
        b.u16(0); // layer
        b.u16(if matches!(s.kind, TrackKind::Audio { .. }) {
            1
        } else {
            0
        }); // alt group
        b.u16(if matches!(s.kind, TrackKind::Audio { .. }) {
            0x0100
        } else {
            0
        });
        b.u16(0);
        b.matrix();
        let (w, h) = match s.kind {
            TrackKind::Video { width, height, .. } => (width, height),
            TrackKind::Audio { .. } => (0, 0),
        };
        b.u32(w << 16);
        b.u32(h << 16);
        b.end(tkhd);

        let mdia = b.begin(b"mdia");
        let mdhd = b.full(b"mdhd", 0, 0);
        b.u32(0);
        b.u32(0);
        b.u32(s.timescale);
        b.u32(0);
        b.u16(0x55C4); // "und"
        b.u16(0);
        b.end(mdhd);
        let hdlr = b.full(b"hdlr", 0, 0);
        b.u32(0);
        let (handler, name): (&[u8; 4], &[u8]) = match s.kind {
            TrackKind::Video { .. } => (b"vide", b"VideoHandler\0"),
            TrackKind::Audio { .. } => (b"soun", b"SoundHandler\0"),
        };
        b.bytes(handler);
        b.zeros(12);
        b.bytes(name);
        b.end(hdlr);

        let minf = b.begin(b"minf");
        match s.kind {
            TrackKind::Video { .. } => {
                let vmhd = b.full(b"vmhd", 0, 1);
                b.zeros(8);
                b.end(vmhd);
            }
            TrackKind::Audio { .. } => {
                let smhd = b.full(b"smhd", 0, 0);
                b.zeros(4);
                b.end(smhd);
            }
        }
        let dinf = b.begin(b"dinf");
        let dref = b.full(b"dref", 0, 0);
        b.u32(1);
        let url = b.full(b"url ", 0, 1); // self-contained
        b.end(url);
        b.end(dref);
        b.end(dinf);

        let stbl = b.begin(b"stbl");
        let stsd = b.full(b"stsd", 0, 0);
        b.u32(1);
        write_sample_entry(b, s, id);
        b.end(stsd);
        for fourcc in [b"stts", b"stsc", b"stco"] {
            let at = b.full(fourcc, 0, 0);
            b.u32(0);
            b.end(at);
        }
        let stsz = b.full(b"stsz", 0, 0);
        b.u32(0);
        b.u32(0);
        b.end(stsz);
        b.end(stbl);
        b.end(minf);
        b.end(mdia);
        b.end(trak);
    }

    let mvex = b.begin(b"mvex");
    let mehd = b.full(b"mehd", 1, 0);
    let mehd_duration = b.v.len();
    b.u64(0);
    b.end(mehd);
    for i in 0..specs.len() {
        let trex = b.full(b"trex", 0, 0);
        b.u32(i as u32 + 1);
        b.u32(1); // sample description index
        b.u32(0);
        b.u32(0);
        b.u32(0);
        b.end(trex);
    }
    b.end(mvex);
    b.end(moov);
    (mvhd_duration, mehd_duration)
}

fn write_sample_entry(b: &mut BoxBuf, s: &TrackSpec, track_id: u32) {
    match &s.kind {
        TrackKind::Video {
            codec,
            width,
            height,
            config,
        } => {
            let (entry, cfg): (&[u8; 4], &[u8; 4]) = match codec {
                Codec::H264 => (b"avc1", b"avcC"),
                Codec::Hevc => (b"hvc1", b"hvcC"),
            };
            let at = b.begin(entry);
            b.zeros(6);
            b.u16(1); // data reference index
            b.zeros(16);
            b.u16(*width as u16);
            b.u16(*height as u16);
            b.u32(0x0048_0000); // 72 dpi
            b.u32(0x0048_0000);
            b.u32(0);
            b.u16(1); // frame count
            let mut name = [0u8; 32];
            let label = b"khraycorder";
            name[0] = label.len() as u8;
            name[1..=label.len()].copy_from_slice(label);
            b.bytes(&name);
            b.u16(0x0018); // depth
            b.u16(0xFFFF);
            let c = b.begin(cfg);
            b.bytes(config);
            b.end(c);
            // BT.709, limited range (what the video processor writes).
            let colr = b.begin(b"colr");
            b.bytes(b"nclx");
            b.u16(1);
            b.u16(1);
            b.u16(1);
            b.u8(0);
            b.end(colr);
            let pasp = b.begin(b"pasp");
            b.u32(1);
            b.u32(1);
            b.end(pasp);
            b.end(at);
        }
        TrackKind::Audio {
            sample_rate,
            channels,
            asc,
            bitrate,
        } => {
            let at = b.begin(b"mp4a");
            b.zeros(6);
            b.u16(1);
            b.zeros(8);
            b.u16(*channels);
            b.u16(16);
            b.u16(0);
            b.u16(0);
            b.u32(sample_rate << 16);
            let esds = b.full(b"esds", 0, 0);
            // ES_Descriptor > DecoderConfigDescriptor > DecoderSpecificInfo,
            // then SLConfigDescriptor. All lengths fit in one byte.
            let dsi_len = asc.len() as u8;
            let dcd_len = 13 + 2 + dsi_len;
            let es_len = 3 + 2 + dcd_len + 3;
            b.u8(0x03);
            b.u8(es_len);
            b.u16(track_id as u16);
            b.u8(0);
            b.u8(0x04);
            b.u8(dcd_len);
            b.u8(0x40); // MPEG-4 audio
            b.u8(0x15); // audio stream
            b.u8(0);
            b.u16(0x1800); // buffer size (24 bits total)
            b.u32(*bitrate);
            b.u32(*bitrate);
            b.u8(0x05);
            b.u8(dsi_len);
            b.bytes(asc);
            b.u8(0x06);
            b.u8(1);
            b.u8(0x02);
            b.end(esds);
            b.end(at);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn specs() -> Vec<TrackSpec> {
        vec![
            TrackSpec {
                kind: TrackKind::Video {
                    codec: Codec::H264,
                    width: 1920,
                    height: 1080,
                    config: vec![1, 0x64, 0, 0x28, 0xFF, 0xE1, 0, 0, 1, 0, 0],
                },
                timescale: 90_000,
                default_duration: 1500,
            },
            TrackSpec {
                kind: TrackKind::Audio {
                    sample_rate: 48_000,
                    channels: 2,
                    asc: vec![0x11, 0x90],
                    bitrate: 192_000,
                },
                timescale: 48_000,
                default_duration: 1024,
            },
        ]
    }

    /// (fourcc, offset, size) of the boxes directly inside `range`.
    fn children(d: &[u8], start: usize, end: usize) -> Vec<(String, usize, usize)> {
        let mut out = Vec::new();
        let mut o = start;
        while o + 8 <= end {
            let size = u32::from_be_bytes(d[o..o + 4].try_into().unwrap()) as usize;
            assert!(size >= 8 && o + size <= end, "bad box at {o}");
            out.push((
                String::from_utf8_lossy(&d[o + 4..o + 8]).into_owned(),
                o,
                size,
            ));
            o += size;
        }
        assert_eq!(o, end, "boxes don't fill their parent");
        out
    }

    fn find<'a>(
        boxes: &'a [(String, usize, usize)],
        name: &str,
    ) -> Vec<&'a (String, usize, usize)> {
        boxes.iter().filter(|b| b.0 == name).collect()
    }

    fn be32(d: &[u8], o: usize) -> u32 {
        u32::from_be_bytes(d[o..o + 4].try_into().unwrap())
    }

    fn be64(d: &[u8], o: usize) -> u64 {
        u64::from_be_bytes(d[o..o + 8].try_into().unwrap())
    }

    fn record() -> Vec<u8> {
        let mut w = Mp4Writer::new(Cursor::new(Vec::new()), specs()).unwrap();
        // 2.5 s of uneven video and steady audio.
        let video = [
            0i64, 1500, 3000, 9000, 9100, 90_000, 91_500, 180_000, 200_000,
        ];
        let mut ai = 0i64;
        for (i, &pts) in video.iter().enumerate() {
            while ai * 1024 * 90_000 / 48_000 <= pts {
                w.push(1, ai * 1024, &[0xA0; 10], true).unwrap();
                ai += 1;
            }
            w.push(0, pts, &[i as u8; 100], i % 5 == 0).unwrap();
        }
        let (cur, stats) = w.finish(&[Some(225_000), None]).unwrap();
        assert_eq!(stats.samples, video.len() as u64 + ai as u64);
        cur.into_inner()
    }

    #[test]
    fn structure_is_well_formed() {
        let d = record();
        let top = children(&d, 0, d.len());
        let names: Vec<&str> = top.iter().map(|b| b.0.as_str()).collect();
        assert_eq!(names[..2], ["ftyp", "moov"]);
        assert_eq!(*names.last().unwrap(), "mfra");
        assert!(find(&top, "moof").len() >= 2, "expected several fragments");
        assert_eq!(find(&top, "moof").len(), find(&top, "mdat").len());
        // Every container nests cleanly.
        let moov = find(&top, "moov")[0];
        let traks = children(&d, moov.1 + 8, moov.1 + moov.2);
        assert_eq!(find(&traks, "trak").len(), 2);
        assert_eq!(find(&traks, "mvex").len(), 1);
        // mfro at the very end points back to the start of mfra.
        let mfra_size = be32(&d, d.len() - 4) as usize;
        assert_eq!(
            &d[d.len() - mfra_size + 4..d.len() - mfra_size + 8],
            b"mfra"
        );
    }

    #[test]
    fn timeline_is_exact() {
        let d = record();
        let top = children(&d, 0, d.len());
        // Sum per-track durations and check tfdt continuity.
        let mut next = [None::<u64>; 2];
        let mut total = [0u64; 2];
        for moof in find(&top, "moof") {
            for traf in find(&children(&d, moof.1 + 8, moof.1 + moof.2), "traf") {
                let parts = children(&d, traf.1 + 8, traf.1 + traf.2);
                let tfhd = find(&parts, "tfhd")[0];
                let track = be32(&d, tfhd.1 + 12) as usize - 1;
                let tfdt = find(&parts, "tfdt")[0];
                let base = be64(&d, tfdt.1 + 12);
                if let Some(n) = next[track] {
                    assert_eq!(base, n, "gap or overlap in track {track}");
                }
                let trun = find(&parts, "trun")[0];
                let count = be32(&d, trun.1 + 12) as usize;
                let mut dur = 0u64;
                for i in 0..count {
                    dur += u64::from(be32(&d, trun.1 + 20 + i * 12));
                }
                next[track] = Some(base + dur);
                total[track] += dur;
            }
        }
        assert_eq!(next[0], Some(225_000)); // video ends exactly at the given end
        assert_eq!(total[0], 225_000);
        assert_eq!(total[1] % 1024, 0); // audio frames are all 1024 long
                                        // mvhd duration = longest track in ms.
        let moov = find(&top, "moov")[0];
        let inner = children(&d, moov.1 + 8, moov.1 + moov.2);
        let mvhd = find(&inner, "mvhd")[0];
        assert_eq!(be32(&d, mvhd.1 + 24), 2500);
    }

    #[test]
    fn data_offsets_point_at_payload() {
        let d = record();
        let top = children(&d, 0, d.len());
        let moof = find(&top, "moof")[0];
        let traf = find(&children(&d, moof.1 + 8, moof.1 + moof.2), "traf")
            .into_iter()
            .find(|t| {
                let parts = children(&d, t.1 + 8, t.1 + t.2);
                be32(&d, find(&parts, "tfhd")[0].1 + 12) == 1
            })
            .unwrap()
            .clone();
        let parts = children(&d, traf.1 + 8, traf.1 + traf.2);
        let trun = find(&parts, "trun")[0];
        let offset = be32(&d, trun.1 + 16) as usize;
        // First video sample payload is 100 bytes of 0x00 (frame index 0).
        assert_eq!(&d[moof.1 + offset..moof.1 + offset + 100], &[0u8; 100][..]);
        let second = moof.1 + offset + 100;
        assert_eq!(d[second], 1);
    }

    #[test]
    fn backwards_pts_is_nudged() {
        let mut w = Mp4Writer::new(Cursor::new(Vec::new()), specs()).unwrap();
        w.push(0, 100, &[1], true).unwrap();
        w.push(0, 100, &[2], false).unwrap();
        w.push(0, 50, &[3], false).unwrap();
        let (_, stats) = w.finish(&[None, None]).unwrap();
        assert_eq!(stats.samples, 3);
    }
}
