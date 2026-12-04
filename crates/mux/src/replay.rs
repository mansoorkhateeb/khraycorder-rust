//! Replay buffer: the last N seconds of *encoded* packets in RAM (never raw
//! frames). Pure and single-threaded; the writer thread owns it.
//!
//! Packet bytes go into fixed-size chunks that are reused once the ring is
//! warm, so steady state does no allocation per packet. The ring always
//! starts at a video keyframe and drops whole keyframe groups (GOPs) from
//! the front, so any saved clip can start cleanly.

use std::collections::VecDeque;
use std::ops::Range;

/// Track 0 is video; the others are audio.
pub const VIDEO_TRACK: usize = 0;

const HNS_PER_SEC: i64 = 10_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReplayConfig {
    /// Keep at least this much (100 ns units), when available.
    pub window_hns: i64,
    /// Upper bound on chunk memory; whole GOPs are dropped to stay under it
    /// (the newest GOP is always kept).
    pub max_bytes: usize,
    /// Size of one storage chunk. Larger packets get a chunk of their own.
    pub chunk_bytes: usize,
}

impl ReplayConfig {
    pub fn new(seconds: u32, max_mb: u32) -> Self {
        Self {
            window_hns: i64::from(seconds) * HNS_PER_SEC,
            max_bytes: max_mb as usize * 1024 * 1024,
            chunk_bytes: 4 * 1024 * 1024,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Entry {
    track: u8,
    key: bool,
    pts: i64,
    time_hns: i64,
    chunk: u64,
    off: u32,
    len: u32,
}

struct Chunk {
    seq: u64,
    buf: Vec<u8>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ReplayStats {
    /// Chunk buffers allocated so far (flat once warm).
    pub chunks_allocated: u64,
    /// Packets refused because the ring had no keyframe to start from.
    pub dropped_before_key: u64,
    /// GOPs dropped because of `max_bytes` (not the time window).
    pub evicted_for_memory: u64,
}

pub struct ReplayRing {
    cfg: ReplayConfig,
    entries: VecDeque<Entry>,
    /// Absolute index of `entries[0]`.
    base: u64,
    /// Video keyframes in the ring: (absolute entry index, time).
    keys: VecDeque<(u64, i64)>,
    chunks: VecDeque<Chunk>,
    next_chunk: u64,
    spare: Vec<Vec<u8>>,
    /// Capacity of all chunks held (what the ring really costs in RAM).
    held: usize,
    newest_hns: i64,
    pub stats: ReplayStats,
}

/// A copy of the end of the ring, ready to be written to a file.
#[derive(Debug, Clone, Default)]
pub struct Clip {
    /// Time of the first (key)frame: the clip's zero.
    pub start_hns: i64,
    /// Time of the newest packet.
    pub end_hns: i64,
    pub packets: Vec<ClipPacket>,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipPacket {
    pub track: usize,
    pub key: bool,
    /// As pushed (track timescale, recording time base).
    pub pts: i64,
    pub time_hns: i64,
    pub range: Range<usize>,
}

impl Clip {
    /// `p.pts` moved so the clip starts at 0 (in a track of `timescale`).
    pub fn rebased_pts(&self, p: &ClipPacket, timescale: u32) -> i64 {
        let base = i128::from(self.start_hns) * i128::from(timescale) / i128::from(HNS_PER_SEC);
        (i128::from(p.pts) - base).max(0) as i64
    }

    pub fn duration_hns(&self) -> i64 {
        self.end_hns - self.start_hns
    }
}

impl ReplayRing {
    pub fn new(cfg: ReplayConfig) -> Self {
        Self {
            cfg,
            entries: VecDeque::with_capacity(4096),
            base: 0,
            keys: VecDeque::with_capacity(64),
            chunks: VecDeque::new(),
            next_chunk: 0,
            spare: Vec::new(),
            held: 0,
            newest_hns: 0,
            stats: ReplayStats::default(),
        }
    }

    pub fn config(&self) -> ReplayConfig {
        self.cfg
    }

    /// RAM held by packet data.
    pub fn held_bytes(&self) -> usize {
        self.held
    }

    /// Span from the first keyframe to the newest packet.
    pub fn duration_hns(&self) -> i64 {
        self.keys.front().map_or(0, |&(_, t)| self.newest_hns - t)
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Drops everything (keeps the spare chunks for reuse).
    pub fn clear(&mut self) {
        self.base += self.entries.len() as u64;
        self.entries.clear();
        self.keys.clear();
        while let Some(c) = self.chunks.pop_front() {
            self.recycle(c);
        }
    }

    /// Adds one encoded packet. `time_hns` is its time in 100 ns on the
    /// recording time base (same for all tracks).
    pub fn push(&mut self, track: usize, pts: i64, time_hns: i64, key: bool, data: &[u8]) {
        let video_key = track == VIDEO_TRACK && key;
        if self.entries.is_empty() && !video_key {
            self.stats.dropped_before_key += 1;
            return;
        }
        let (chunk, off) = self.store(data);
        let abs = self.base + self.entries.len() as u64;
        self.entries.push_back(Entry {
            track: track as u8,
            key,
            pts,
            time_hns,
            chunk,
            off,
            len: data.len() as u32,
        });
        if video_key {
            self.keys.push_back((abs, time_hns));
        }
        self.newest_hns = self.newest_hns.max(time_hns);
        self.evict();
    }

    /// Copies the last `seconds_hns` (from the keyframe at or before that
    /// point, or the oldest one). Audio before the keyframe is left out.
    pub fn snapshot(&self, seconds_hns: i64) -> Option<Clip> {
        let target = self.newest_hns - seconds_hns;
        let &(start_abs, start_hns) = self
            .keys
            .iter()
            .rev()
            .find(|&&(_, t)| t <= target)
            .or(self.keys.front())?;
        let first = (start_abs - self.base) as usize;
        let mut clip = Clip {
            start_hns,
            end_hns: self.newest_hns,
            ..Default::default()
        };
        // Video from the keyframe on (by position); audio by its time, since
        // it can arrive before the keyframe it belongs after.
        let wanted = |i: usize, e: &Entry| {
            if e.track as usize == VIDEO_TRACK {
                i >= first
            } else {
                e.time_hns >= start_hns
            }
        };
        let total: usize = (self.entries.iter().enumerate())
            .filter(|(i, e)| wanted(*i, e))
            .map(|(_, e)| e.len as usize)
            .sum();
        clip.data.reserve_exact(total);
        for (i, e) in self.entries.iter().enumerate() {
            if !wanted(i, e) {
                continue;
            }
            let bytes = self.bytes(e);
            let at = clip.data.len();
            clip.data.extend_from_slice(bytes);
            clip.packets.push(ClipPacket {
                track: e.track as usize,
                key: e.key,
                pts: e.pts,
                time_hns: e.time_hns,
                range: at..at + bytes.len(),
            });
        }
        Some(clip)
    }

    fn bytes(&self, e: &Entry) -> &[u8] {
        let front = self.chunks.front().map_or(0, |c| c.seq);
        let c = &self.chunks[(e.chunk - front) as usize];
        &c.buf[e.off as usize..e.off as usize + e.len as usize]
    }

    /// Appends to the newest chunk, or starts a new one.
    fn store(&mut self, data: &[u8]) -> (u64, u32) {
        let fits = self
            .chunks
            .back()
            .is_some_and(|c| c.buf.capacity() - c.buf.len() >= data.len());
        if !fits {
            let buf = if data.len() <= self.cfg.chunk_bytes {
                self.spare.pop().unwrap_or_else(|| {
                    self.stats.chunks_allocated += 1;
                    Vec::with_capacity(self.cfg.chunk_bytes)
                })
            } else {
                self.stats.chunks_allocated += 1;
                Vec::with_capacity(data.len())
            };
            self.held += buf.capacity();
            self.chunks.push_back(Chunk {
                seq: self.next_chunk,
                buf,
            });
            self.next_chunk += 1;
        }
        let c = self.chunks.back_mut().expect("a chunk was just ensured");
        let off = c.buf.len() as u32;
        c.buf.extend_from_slice(data);
        (c.seq, off)
    }

    fn evict(&mut self) {
        // One GOP more than the window needs: audio reaches the ring before
        // the video of the same moment (which waits in the encoder), so the
        // audio for the start of a clip sits before its keyframe.
        let limit = self.newest_hns - self.cfg.window_hns;
        while self.keys.len() >= 3 && self.keys[2].1 <= limit {
            self.drop_first_gop();
        }
        while self.held > self.cfg.max_bytes && self.keys.len() >= 2 {
            self.drop_first_gop();
            self.stats.evicted_for_memory += 1;
        }
    }

    fn drop_first_gop(&mut self) {
        let next_key = self.keys[1].0;
        self.keys.pop_front();
        while self.base < next_key {
            self.entries.pop_front();
            self.base += 1;
        }
        let keep_from = self.entries.front().map_or(u64::MAX, |e| e.chunk);
        while self.chunks.front().is_some_and(|c| c.seq < keep_from) {
            let c = self.chunks.pop_front().expect("checked");
            self.recycle(c);
        }
    }

    fn recycle(&mut self, mut c: Chunk) {
        self.held -= c.buf.capacity();
        if c.buf.capacity() == self.cfg.chunk_bytes {
            c.buf.clear();
            self.spare.push(c.buf);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: i64 = 10_000;

    fn cfg(window_s: i64, max_bytes: usize, chunk: usize) -> ReplayConfig {
        ReplayConfig {
            window_hns: window_s * HNS_PER_SEC,
            max_bytes,
            chunk_bytes: chunk,
        }
    }

    /// Video every 100 ms (key every 2 s), audio every 20 ms; bytes encode
    /// the time so copies can be checked.
    fn feed(r: &mut ReplayRing, from_ms: i64, to_ms: i64, frame_len: usize) {
        let mut t = from_ms;
        while t < to_ms {
            if t % 100 == 0 {
                let key = t % 2000 == 0;
                let data = vec![(t / 100 % 251) as u8; frame_len];
                r.push(0, t * 90, t * MS, key, &data);
            }
            if t % 20 == 0 {
                r.push(1, t * 48, t * MS, true, &[0xA0; 8]);
            }
            t += 10;
        }
    }

    #[test]
    fn starts_at_a_video_keyframe() {
        let mut r = ReplayRing::new(cfg(10, usize::MAX, 1 << 16));
        r.push(1, 0, 0, true, &[1]);
        r.push(0, 0, 0, false, &[2]);
        assert!(r.is_empty());
        assert_eq!(r.stats.dropped_before_key, 2);
        r.push(0, 90, MS, true, &[3]);
        r.push(1, 48, MS, true, &[4]);
        assert!(!r.is_empty());
        assert!(r.snapshot(HNS_PER_SEC).unwrap().packets[0].key);
    }

    #[test]
    fn keeps_the_window_from_a_keyframe() {
        let mut r = ReplayRing::new(cfg(6, usize::MAX, 1 << 16));
        feed(&mut r, 0, 20_000, 1000);
        // Newest 19.98 s; window 6 s: the clip start is the key at 12 s (at or
        // before 13.98 s); one more GOP (from 10 s) is kept for early audio.
        assert_eq!(r.keys[0].1, 10_000 * MS);
        assert!(r.duration_hns() >= 8 * HNS_PER_SEC);
        assert!(r.duration_hns() < 10 * HNS_PER_SEC);
        assert_eq!(r.snapshot(6 * HNS_PER_SEC).unwrap().start_hns, 12_000 * MS);
        assert!(r.entries[0].key && r.entries[0].track == 0);
    }

    #[test]
    fn chunks_are_reused_once_warm() {
        let mut r = ReplayRing::new(cfg(4, usize::MAX, 64 * 1024));
        feed(&mut r, 0, 10_000, 3000);
        let warm = r.stats.chunks_allocated;
        feed(&mut r, 10_000, 60_000, 3000);
        assert_eq!(
            r.stats.chunks_allocated, warm,
            "no new chunks in steady state"
        );
        assert!(r.held_bytes() <= (warm as usize) * 64 * 1024);
    }

    #[test]
    fn memory_cap_drops_whole_gops() {
        // 20 frames per GOP x 10 kB = ~200 kB per GOP; cap 450 kB.
        let mut r = ReplayRing::new(cfg(60, 450 * 1024, 64 * 1024));
        feed(&mut r, 0, 20_000, 10_000);
        assert!(r.held_bytes() <= 450 * 1024);
        assert!(r.stats.evicted_for_memory > 0);
        assert!(r.entries[0].key && r.entries[0].track == 0);
        // The newest GOP (keyframe at 18 s, last packet: audio at 19.98 s) is kept.
        assert_eq!(r.keys.back().unwrap().1, 18_000 * MS);
        assert_eq!(r.duration_hns(), 1_980 * MS);
    }

    #[test]
    fn oversized_packets_get_their_own_chunk() {
        let mut r = ReplayRing::new(cfg(2, usize::MAX, 1024));
        r.push(0, 0, 0, true, &[7; 5000]);
        r.push(0, 9000, 100 * MS, false, &[8; 10]);
        let clip = r.snapshot(HNS_PER_SEC).unwrap();
        assert_eq!(clip.data.len(), 5010);
        assert_eq!(&clip.data[clip.packets[0].range.clone()], &[7; 5000][..]);
        // Push far ahead: the big chunk is freed and not kept as a spare.
        r.push(0, 900_000, 10_000 * MS, true, &[9; 10]);
        r.push(0, 1_800_000, 20_000 * MS, true, &[9; 10]);
        assert!(r.spare.iter().all(|b| b.capacity() == 1024));
    }

    #[test]
    fn snapshot_starts_at_a_key_and_trims_audio() {
        let mut r = ReplayRing::new(cfg(30, usize::MAX, 1 << 16));
        feed(&mut r, 0, 20_000, 500);
        // Last 5 s from 19.98 s: target 14.98 s, so the key at 14 s.
        let clip = r.snapshot(5 * HNS_PER_SEC).unwrap();
        assert_eq!(clip.start_hns, 14_000 * MS);
        let first = &clip.packets[0];
        assert!(first.key && first.track == 0);
        assert_eq!(clip.rebased_pts(first, 90_000), 0);
        assert!(clip.packets.iter().all(|p| p.time_hns >= clip.start_hns));
        // Audio from the keyframe on, rebased to its own timescale.
        let a = clip.packets.iter().find(|p| p.track == 1).unwrap();
        assert_eq!(clip.rebased_pts(a, 48_000), 0);
        // Bytes copied with the right packet.
        let v = clip
            .packets
            .iter()
            .find(|p| p.track == 0 && p.time_hns == 15_000 * MS)
            .unwrap();
        assert!(clip.data[v.range.clone()].iter().all(|&b| b == 150));
        // Asking for more than is held gives everything from the first key.
        assert_eq!(
            r.snapshot(100 * HNS_PER_SEC).unwrap().start_hns,
            r.keys[0].1
        );
    }

    #[test]
    fn clear_empties_and_waits_for_a_key() {
        let mut r = ReplayRing::new(cfg(10, usize::MAX, 1 << 16));
        feed(&mut r, 0, 3000, 100);
        r.clear();
        assert!(r.is_empty() && r.held_bytes() == 0 && r.snapshot(HNS_PER_SEC).is_none());
        r.push(0, 0, 4000 * MS, false, &[1]);
        assert!(r.is_empty());
        feed(&mut r, 4000, 5000, 100);
        assert!(!r.is_empty());
    }
}

#[cfg(test)]
mod order_tests {
    use super::*;

    const MS: i64 = 10_000;

    /// Audio is pushed 350 ms ahead of the video of the same moment (the
    /// encoder delays video): a clip must still have audio from its start.
    #[test]
    fn early_audio_is_kept_for_the_clip_start() {
        let mut r = ReplayRing::new(ReplayConfig {
            window_hns: 4 * HNS_PER_SEC,
            max_bytes: usize::MAX,
            chunk_bytes: 1 << 16,
        });
        let lag = 350;
        let mut t = 0;
        while t < 12_000 {
            if t % 20 == 0 {
                r.push(1, (t + lag) * 48, (t + lag) * MS, true, &[1; 8]);
            }
            if t % 100 == 0 {
                r.push(0, t * 90, t * MS, t % 2000 == 0, &[2; 100]);
            }
            t += 10;
        }
        let clip = r.snapshot(4 * HNS_PER_SEC).unwrap();
        assert!(clip.packets[0].track == 0 || clip.packets[0].track == 1);
        let first_video = clip.packets.iter().find(|p| p.track == 0).unwrap();
        assert!(first_video.key);
        let first_audio = clip
            .packets
            .iter()
            .filter(|p| p.track == 1)
            .map(|p| p.time_hns)
            .min();
        // Audio packets are 20 ms apart: the first one is within 20 ms of the start.
        let gap = first_audio.unwrap() - clip.start_hns;
        assert!(
            (0..20 * MS).contains(&gap),
            "audio starts {gap} hns after the clip"
        );
        assert!(clip.packets.iter().all(|p| p.time_hns >= clip.start_hns));
    }
}
