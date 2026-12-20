//! In-memory replay buffer: an MPEG-TS stream cut into segments at video keyframes.
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const PACKET: usize = 188;
const VIDEO_PID: u16 = 0x100;
const PAT_PID: u16 = 0;
const PMT_PID: u16 = 0x1000;

pub type Segment = Arc<Vec<u8>>;

pub struct Ring {
    max_age: Duration,
    max_bytes: usize,
    closed: VecDeque<(Instant, Segment)>, // (end time, data)
    closed_bytes: usize,
    open: Vec<u8>,
    /// Where the latest (possibly incomplete) video frame begins in `open`.
    last_frame: usize,
    pat: Vec<u8>,
    pmt: Vec<u8>,
}

impl Ring {
    pub fn new(max_age: Duration, max_bytes: usize) -> Self {
        Ring {
            max_age,
            max_bytes,
            closed: VecDeque::new(),
            closed_bytes: 0,
            open: Vec::new(),
            last_frame: 0,
            pat: Vec::new(),
            pmt: Vec::new(),
        }
    }

    /// Adds one TS packet. Returns the segment this packet completed, if any.
    pub fn push(&mut self, p: &[u8], now: Instant) -> Option<Segment> {
        let pid = u16::from_be_bytes([p[1] & 0x1f, p[2]]);
        let starts_unit = p[1] & 0x40 != 0;
        let mut done = None;
        match pid {
            PAT_PID => self.pat = p.to_vec(),
            PMT_PID => self.pmt = p.to_vec(),
            VIDEO_PID if starts_unit => {
                let keyframe = p[3] & 0x20 != 0 && p[4] > 0 && p[5] & 0x40 != 0;
                if keyframe {
                    done = self.close(now);
                    // Each segment starts with the tables, so it is playable on its own.
                    self.open.extend_from_slice(&self.pat);
                    self.open.extend_from_slice(&self.pmt);
                }
                self.last_frame = self.open.len();
            }
            _ => {}
        }
        // Nothing is usable before the first keyframe.
        if !self.open.is_empty() {
            self.open.extend_from_slice(p);
        }
        done
    }

    /// Ends the open segment.
    pub fn close(&mut self, now: Instant) -> Option<Segment> {
        if self.open.is_empty() {
            return None;
        }
        let mut data = std::mem::take(&mut self.open);
        data.shrink_to_fit();
        self.last_frame = 0;
        let seg = Arc::new(data);
        self.closed_bytes += seg.len();
        self.closed.push_back((now, seg.clone()));
        while self.closed_bytes > self.max_bytes
            || self.closed.front().is_some_and(|(end, _)| now.duration_since(*end) > self.max_age)
        {
            let Some((_, old)) = self.closed.pop_front() else { break };
            self.closed_bytes -= old.len();
        }
        Some(seg)
    }

    /// The open segment up to its last complete frame.
    pub fn partial(&self) -> Option<Segment> {
        // Only tables before the first frame means there is nothing to keep.
        (self.last_frame > 2 * PACKET).then(|| Arc::new(self.open[..self.last_frame].to_vec()))
    }

    /// For when capture stopped mid-frame; call before `close`.
    pub fn drop_unfinished_frame(&mut self) {
        let keep = if self.last_frame > 2 * PACKET { self.last_frame } else { 0 };
        self.open.truncate(keep);
    }

    /// Everything from the last `max_age`.
    pub fn snapshot(&self, now: Instant) -> Vec<Segment> {
        self.closed
            .iter()
            .filter(|(end, _)| now.duration_since(*end) <= self.max_age)
            .map(|(_, s)| s.clone())
            .chain(self.partial())
            .collect()
    }

    pub fn clear(&mut self) {
        *self = Ring::new(self.max_age, self.max_bytes);
    }

    pub fn bytes(&self) -> usize {
        self.closed_bytes + self.open.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packet(pid: u16, start: bool, key: bool) -> Vec<u8> {
        let mut p = vec![0u8; PACKET];
        p[0] = 0x47;
        p[1] = (pid >> 8) as u8 | if start { 0x40 } else { 0 };
        p[2] = pid as u8;
        p[3] = if key { 0x30 } else { 0x10 };
        if key {
            p[4] = 7;
            p[5] = 0x40;
        }
        p
    }

    /// Each second: tables, a keyframe (2 packets), an audio packet and a frame.
    fn fill(r: &mut Ring, t0: Instant, secs: u64) -> usize {
        let mut closed = 0;
        for s in 0..secs {
            let now = t0 + Duration::from_secs(s);
            for p in [
                packet(PAT_PID, true, false),
                packet(PMT_PID, true, false),
                packet(VIDEO_PID, true, true),
                packet(VIDEO_PID, false, false),
                packet(0x101, true, false),
                packet(VIDEO_PID, true, false),
            ] {
                closed += r.push(&p, now).is_some() as usize;
            }
        }
        closed
    }

    #[test]
    fn segments_start_with_tables_and_keyframe() {
        let mut r = Ring::new(Duration::from_secs(60), usize::MAX);
        let t0 = Instant::now();
        assert_eq!(fill(&mut r, t0, 5), 4);
        let snap = r.snapshot(t0 + Duration::from_secs(5));
        assert_eq!(snap.len(), 5);
        for s in &snap {
            assert_eq!(s.len() % PACKET, 0);
            assert_eq!(s[..PACKET], packet(PAT_PID, true, false));
            assert_eq!(s[PACKET..2 * PACKET], packet(PMT_PID, true, false));
            assert_eq!(s[2 * PACKET..3 * PACKET], packet(VIDEO_PID, true, true));
        }
        // The unfinished last frame is left out: tables, keyframe x2, audio.
        assert_eq!(snap[4].len(), 5 * PACKET);
    }

    #[test]
    fn data_before_first_keyframe_is_ignored() {
        let mut r = Ring::new(Duration::from_secs(60), usize::MAX);
        r.push(&packet(VIDEO_PID, true, false), Instant::now());
        r.push(&packet(0x101, true, false), Instant::now());
        assert_eq!(r.bytes(), 0);
        assert!(r.snapshot(Instant::now()).is_empty());
    }

    #[test]
    fn limited_by_age_and_size() {
        let t0 = Instant::now();
        let mut r = Ring::new(Duration::from_secs(10), usize::MAX);
        fill(&mut r, t0, 100);
        assert_eq!(r.snapshot(t0 + Duration::from_secs(99)).len(), 12);
        let mut r = Ring::new(Duration::from_secs(60), 30 * PACKET);
        fill(&mut r, t0, 100);
        assert!(r.closed_bytes <= 30 * PACKET && r.closed.len() >= 3);
    }
}
