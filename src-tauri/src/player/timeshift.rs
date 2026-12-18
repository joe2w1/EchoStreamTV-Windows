use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use parking_lot::Mutex;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, CONTENT_TYPE, REFERER, USER_AGENT};

use crate::recording::live_share::LiveShare;
use crate::recording::recorder::HlsPlaylist;

const TS_PACKET: usize = 188;
const TS_SYNC: u8 = 0x47;
/// 90 kHz PTS ticks per millisecond.
const TICKS_PER_MS: i64 = 90;
/// PTS wraps at 2^33 ticks (about every 26.5 hours).
const PTS_WRAP: i64 = 1i64 << 33;

/// One MPEG-TS packet found by `TsScanner`, at `off` in the bytes scanned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TsPacket {
    off: usize,
    pid: u16,
    /// A PES packet or a PSI section starts in this packet.
    pusi: bool,
    /// The adaptation field's random_access_indicator: a keyframe starts here.
    rai: bool,
    /// Where the payload starts in the packet, if it has one.
    payload: Option<usize>,
}

impl TsPacket {
    fn parse(p: &[u8], off: usize) -> Self {
        let pusi = p[1] & 0x40 != 0;
        let pid = (((p[1] & 0x1F) as u16) << 8) | p[2] as u16;
        let afc = (p[3] >> 4) & 0x03;
        let mut rai = false;
        let mut q = 4usize;
        if afc & 0x02 != 0 {
            let alen = p[4] as usize;
            if alen > 0 {
                rai = p[5] & 0x40 != 0;
            }
            q = 5 + alen;
        }
        let payload = (afc & 0x01 != 0 && q < TS_PACKET).then_some(q);
        Self { off, pid, pusi, rai, payload }
    }
}

/// Finds 188-byte packets. A sync byte counts only when two more follow 188 and 376 bytes on,
/// and a locked packet only when the next one's sync byte follows it, so a 0x47 inside a
/// payload or in junk between packets does not shift the packet grid (P4-08).
#[derive(Default)]
struct TsScanner {
    locked: bool,
}

impl TsScanner {
    /// Appends the packets found in `data` to `out` and returns how many bytes were dealt with.
    /// The rest (the last packet, until the sync byte after it arrives, or too few bytes to
    /// confirm a sync) must be scanned again in front of the next data.
    fn scan(&mut self, data: &[u8], out: &mut Vec<TsPacket>) -> usize {
        let n = data.len();
        let mut i = 0usize;
        loop {
            if self.locked {
                if n - i < TS_PACKET + 1 {
                    return i;
                }
                if data[i] == TS_SYNC && data[i + TS_PACKET] == TS_SYNC {
                    out.push(TsPacket::parse(&data[i..i + TS_PACKET], i));
                    i += TS_PACKET;
                    continue;
                }
                self.locked = false;
            }
            if n - i < 2 * TS_PACKET + 1 {
                return i;
            }
            if data[i] == TS_SYNC && data[i + TS_PACKET] == TS_SYNC && data[i + 2 * TS_PACKET] == TS_SYNC {
                self.locked = true;
            } else {
                i += 1;
            }
        }
    }
}

/// The PTS of the audio or video PES packet that starts in `p`, if it carries one.
fn pes_pts(p: &[u8], pk: &TsPacket) -> Option<i64> {
    if !pk.pusi {
        return None;
    }
    let q = pk.payload?;
    if q + 14 > TS_PACKET || p[q] != 0 || p[q + 1] != 0 || p[q + 2] != 1 {
        return None;
    }
    if !(0xC0..=0xEF).contains(&p[q + 3]) || p[q + 7] & 0x80 == 0 {
        return None;
    }
    Some(read_ts33(&p[q + 9..]))
}

/// A PES time stamp (PTS or DTS): 33 bits in 5 bytes, with marker bits.
fn read_ts33(b: &[u8]) -> i64 {
    (((b[0] as i64) & 0x0E) << 29)
        | ((b[1] as i64) << 22)
        | (((b[2] as i64) & 0xFE) << 14)
        | ((b[3] as i64) << 7)
        | (((b[4] as i64) & 0xFE) >> 1)
}

/// Writes a PES time stamp, keeping its 4-bit prefix and marker bits.
fn write_ts33(b: &mut [u8], v: i64) {
    let v = v as u64;
    b[0] = (b[0] & 0xF1) | (((v >> 29) as u8) & 0x0E);
    b[1] = (v >> 22) as u8;
    b[2] = (b[2] & 0x01) | (((v >> 14) as u8) & 0xFE);
    b[3] = (v >> 7) as u8;
    b[4] = (b[4] & 0x01) | (((v << 1) as u8) & 0xFE);
}

/// Where the PTS, and the DTS if there is one, of the PES that starts in `p` are, when its
/// header is in this packet. Any stream with the optional PES header: audio, video and private
/// streams (AC-3, subtitles, teletext).
fn pes_time_fields(p: &[u8], pk: &TsPacket) -> Option<(usize, Option<usize>)> {
    if !pk.pusi {
        return None;
    }
    let q = pk.payload?;
    if q + 9 > TS_PACKET || p[q] != 0 || p[q + 1] != 0 || p[q + 2] != 1 {
        return None;
    }
    if matches!(p[q + 3], 0xBC | 0xBE | 0xBF | 0xF0 | 0xF1 | 0xF2 | 0xF8 | 0xFF) || p[q + 6] & 0xC0 != 0x80 {
        return None;
    }
    let x = q + 9;
    match p[q + 7] >> 6 {
        0b10 if x + 5 <= TS_PACKET => Some((x, None)),
        0b11 if x + 10 <= TS_PACKET => Some((x, Some(x + 5))),
        _ => None,
    }
}

/// Where the PCR base is in `p`'s adaptation field, if it carries one.
fn pcr_field(p: &[u8]) -> Option<usize> {
    let afc = (p[3] >> 4) & 0x03;
    (afc & 0x02 != 0 && p[4] >= 7 && p[5] & 0x10 != 0).then_some(6)
}

/// The 33-bit PCR base (90 kHz); the 9-bit extension that follows is left alone.
fn read_pcr_base(b: &[u8]) -> i64 {
    ((b[0] as i64) << 25) | ((b[1] as i64) << 17) | ((b[2] as i64) << 9) | ((b[3] as i64) << 1) | ((b[4] as i64) >> 7)
}

fn write_pcr_base(b: &mut [u8], v: i64) {
    let v = v as u64;
    b[0] = (v >> 25) as u8;
    b[1] = (v >> 17) as u8;
    b[2] = (v >> 9) as u8;
    b[3] = (v >> 1) as u8;
    b[4] = (b[4] & 0x7F) | (((v & 1) as u8) << 7);
}

/// `d` as the nearest difference on the 33-bit clock: within half its range either way.
fn wrap_delta(d: i64) -> i64 {
    (d + PTS_WRAP / 2).rem_euclid(PTS_WRAP) - PTS_WRAP / 2
}

/// A stretch of the stream's own time, written with one shift for all its streams.
#[derive(Debug, Clone, Copy)]
struct Epoch {
    id: u32,
    /// A source time in the epoch (33-bit) and where it is on the buffer's time line (not
    /// wrapped).
    anchor: i64,
    anchor_out: i64,
    /// The latest time the epoch reached on the buffer's time line.
    hi: i64,
}

impl Epoch {
    fn out(&self, src: i64) -> i64 {
        self.anchor_out + wrap_delta(src - self.anchor)
    }
}

#[derive(Debug, Clone, Copy)]
struct PidClock {
    epoch: u32,
    last_src: i64,
    last_out: i64,
    /// The latest gap between two of its PES: about how long its last one lasts.
    step: i64,
}

/// Rewrites PTS, DTS and PCR so the buffer's time runs on where the stream's restarts or jumps
/// (a looped file, an encoder restart, a splice): lavf's HLS reader passes such a reset on, and
/// mpv then stalls on it (found in Sprint 10). Each stretch of the source's time is an epoch
/// with one shift for all its streams, so audio and video stay in step; a stream whose own time
/// jumps moves on to the epoch the others are in, or starts one just after where everything
/// written so far ends. The first epoch is not shifted: a stream that never jumps is written as
/// it came.
#[derive(Default)]
struct Rebaser {
    epochs: Vec<Epoch>,
    next_id: u32,
    pids: HashMap<u16, PidClock>,
    /// Where the latest PES of any stream ends on the buffer's time line.
    out_end: i64,
}

impl Rebaser {
    /// A stream's own time runs on: at most this far back (B-frames, a muxer's jitter) ...
    const CONT_BACK: i64 = TimeshiftBuffer::JUMP_BACK_TICKS;
    /// ... or this far ahead (a gap).
    const CONT_AHEAD: i64 = TimeshiftBuffer::JUMP_AHEAD_TICKS;
    /// A stream that jumped joins an epoch when it lands this close to where the epoch is now.
    const NEAR_BACK: i64 = 2 * 90_000;
    const NEAR_AHEAD: i64 = 10 * 90_000;
    /// A PCR runs up to a few seconds before the PES times of its epoch.
    const PCR_NEAR_BACK: i64 = 10 * 90_000;
    /// A new epoch starts this long after everything before it ends.
    const GAP: i64 = 9_000;
    const MAX_STEP: i64 = 90_000;
    const MAX_EPOCHS: usize = 8;
    /// The anchor moves along so differences stay far inside the clock's half range.
    const ANCHOR_MOVE: i64 = 3_600 * 90_000;

    fn near(e: &Epoch, src: i64) -> bool {
        let o = e.out(src);
        o >= e.hi - Self::NEAR_BACK && o <= e.hi + Self::NEAR_AHEAD
    }

    fn new_epoch(&mut self, src: i64) -> usize {
        let anchor_out = if self.epochs.is_empty() && self.next_id == 0 { src } else { self.out_end + Self::GAP };
        self.epochs.push(Epoch { id: self.next_id, anchor: src, anchor_out, hi: anchor_out });
        self.next_id += 1;
        if self.epochs.len() > Self::MAX_EPOCHS {
            self.epochs.remove(0);
        }
        self.epochs.len() - 1
    }

    fn epoch_for(&mut self, pid: u16, src: i64) -> usize {
        if let Some(pc) = self.pids.get(&pid) {
            if let Some(i) = self.epochs.iter().position(|e| e.id == pc.epoch) {
                if (-Self::CONT_BACK..=Self::CONT_AHEAD).contains(&wrap_delta(src - pc.last_src)) {
                    return i;
                }
                // Its time jumped: an epoch another stream started since, or its own where the
                // others are now (only this stream had a gap).
                if let Some(j) = (i + 1..self.epochs.len()).find(|&j| Self::near(&self.epochs[j], src)) {
                    return j;
                }
                if Self::near(&self.epochs[i], src) {
                    return i;
                }
                return self.new_epoch(src);
            }
        }
        // A stream not seen before: the newest epoch it fits.
        if let Some(j) = (0..self.epochs.len()).rev().find(|&j| Self::near(&self.epochs[j], src)) {
            return j;
        }
        self.new_epoch(src)
    }

    /// The shift for the PES of `pid` whose DTS (or PTS, without one) is `src`.
    fn pes_shift(&mut self, pid: u16, src: i64) -> i64 {
        let i = self.epoch_for(pid, src);
        let e = &mut self.epochs[i];
        let out = e.out(src);
        e.hi = e.hi.max(out);
        if out - e.anchor_out > Self::ANCHOR_MOVE {
            e.anchor = src;
            e.anchor_out = out;
        }
        let id = e.id;
        let pc = self.pids.entry(pid).or_insert(PidClock { epoch: id, last_src: src, last_out: out, step: 0 });
        let step = out - pc.last_out;
        if pc.epoch != id {
            pc.step = 0;
        } else if step > 0 && step <= Self::MAX_STEP {
            pc.step = step;
        }
        *pc = PidClock { epoch: id, last_src: src, last_out: out, step: pc.step };
        self.out_end = self.out_end.max(out + pc.step);
        out - src
    }

    /// The shift for a PCR: that of the newest epoch it is near, else the newest.
    fn pcr_shift(&self, src: i64) -> i64 {
        let fits = |e: &&Epoch| {
            let o = e.out(src);
            o >= e.hi - Self::PCR_NEAR_BACK && o <= e.hi + Self::NEAR_AHEAD
        };
        match self.epochs.iter().rev().find(fits).or(self.epochs.last()) {
            Some(e) => e.out(src) - src,
            None => 0,
        }
    }

    /// Shifts the times in `p`, a packet about to be written; `out` is where to write them,
    /// made from `make` the first time anything changes.
    fn rebase_packet(&mut self, p: &[u8], pk: &TsPacket, out: &mut Option<Vec<u8>>, make: impl Fn() -> Vec<u8>, at: usize) {
        // The PES first: a jump there starts the epoch a PCR in the same packet belongs to.
        if let Some((pts_at, dts_at)) = pes_time_fields(p, pk) {
            let pts = read_ts33(&p[pts_at..]);
            let dts = dts_at.map(|d| read_ts33(&p[d..]));
            let shift = self.pes_shift(pk.pid, dts.unwrap_or(pts));
            if shift.rem_euclid(PTS_WRAP) != 0 {
                let o = out.get_or_insert_with(&make);
                write_ts33(&mut o[at + pts_at..], (pts + shift).rem_euclid(PTS_WRAP));
                if let (Some(d), Some(v)) = (dts_at, dts) {
                    write_ts33(&mut o[at + d..], (v + shift).rem_euclid(PTS_WRAP));
                }
            }
        }
        if let Some(f) = pcr_field(p) {
            let pcr = read_pcr_base(&p[f..]);
            let shift = self.pcr_shift(pcr);
            if shift.rem_euclid(PTS_WRAP) != 0 {
                let o = out.get_or_insert_with(&make);
                write_pcr_base(&mut o[at + f..], (pcr + shift).rem_euclid(PTS_WRAP));
            }
        }
    }
}

/// The PSI section (PAT or PMT) that starts in `p`, if it fits in this packet.
fn psi_section<'a>(p: &'a [u8], pk: &TsPacket) -> Option<&'a [u8]> {
    if !pk.pusi {
        return None;
    }
    let q = pk.payload?;
    let s = q + 1 + *p.get(q)? as usize;
    if s + 3 > TS_PACKET {
        return None;
    }
    let len = (((p[s + 1] & 0x0F) as usize) << 8) | p[s + 2] as usize;
    let end = s + 3 + len;
    (len >= 9 && end <= TS_PACKET).then(|| &p[s..end])
}

/// Stream types that carry video: MPEG-1/2, MPEG-4 part 2, H.264, HEVC, VVC, AVS, Dirac, VC-1.
fn is_video_stream_type(t: u8) -> bool {
    matches!(t, 0x01 | 0x02 | 0x10 | 0x1B | 0x24 | 0x33 | 0x42 | 0xD1 | 0xEA)
}

#[derive(Debug, Clone)]
pub struct TimeshiftSegment {
    pub index: u64,
    pub file: PathBuf,
    pub duration_ms: i64,
    pub bytes: u64,
}

/// Work for the buffer's writer thread, in stream order (P2-19).
enum Cmd {
    Open { index: u64 },
    Data(Bytes),
    /// Flush and close segment `index`, then list it in the playlist.
    Finish { index: u64, duration_ms: i64, discontinuity: bool },
    /// The stream ended: the playlist ends after the segments before this.
    End,
    /// Wakes the thread (after `delete`).
    Stop,
    #[cfg(test)]
    Barrier(tokio::sync::oneshot::Sender<()>),
}

/// What the playlist shows: segments the writer thread has flushed and closed.
struct Published {
    segment_ms: i64,
    window_ms: i64,
    segments: VecDeque<TimeshiftSegment>,
    discontinuities: HashSet<u64>,
    ended: bool,
    /// The most the listed segments may take on disk now (P4-09).
    max_bytes: u64,
    /// The budget the buffer started with; free space can only lower `max_bytes` below it.
    cap_bytes: u64,
    total_bytes: u64,
    /// Time in segments dropped from the front, for where the live edge is (P4-09).
    evicted_ms: i64,
}

struct Shared {
    dir: PathBuf,
    published: Mutex<Published>,
    /// No more input: the feeder ended, the buffer was deleted, or a file could not be written.
    closed: AtomicBool,
    deleted: AtomicBool,
    /// Why the stream cannot be buffered, for the user (P4-07).
    failure: Mutex<Option<String>>,
}

/// Where the next segment cut falls: touched only by the feeder's `append`, `stream_restarted`
/// and `close`, which run one after another.
struct ParseState {
    segment_ms: i64,
    next_index: u64,
    seg_open: bool,
    seg_discontinuity: bool,
    seg_start_pts: i64,
    last_pts: i64,
    discontinuity_next: bool,
    skip_until_pts: i64,
    scanner: TsScanner,
    /// Bytes not yet scanned, put in front of the next data.
    pending: Bytes,
    found: Vec<TsPacket>,
    pmt_pid: Option<u16>,
    pmt_seen: bool,
    video_pid: Option<u16>,
    /// The latest single-packet PAT and PMT, put in front of each segment (P4-08).
    pat: Option<[u8; TS_PACKET]>,
    pmt: Option<[u8; TS_PACKET]>,
    /// The stream whose PTS times the segments: the video stream once the PMT names one.
    clock_pid: Option<u16>,
    raw_last: i64,
    wraps: i64,
    /// The video stream marks keyframes (random_access_indicator): segments start at one.
    rai_seen: bool,
    /// Nothing marked a keyframe within START_WAIT: segments start at any PES of the clock.
    no_rai: bool,
    /// Bytes are dropped until a segment can start: at the start, after a reconnect and after
    /// a jump in the stream's time.
    waiting: bool,
    wait_since_pts: i64,
    /// Keeps the written stream's time running across jumps in the source's.
    rebaser: Rebaser,
}

impl ParseState {
    fn new(segment_ms: i64) -> Self {
        Self {
            segment_ms,
            next_index: 0,
            seg_open: false,
            seg_discontinuity: false,
            seg_start_pts: -1,
            last_pts: -1,
            discontinuity_next: false,
            skip_until_pts: -1,
            scanner: TsScanner::default(),
            pending: Bytes::new(),
            found: Vec::new(),
            pmt_pid: None,
            pmt_seen: false,
            video_pid: None,
            pat: None,
            pmt: None,
            clock_pid: None,
            raw_last: -1,
            wraps: 0,
            rai_seen: false,
            no_rai: false,
            waiting: true,
            wait_since_pts: -1,
            rebaser: Rebaser::default(),
        }
    }

    /// Writes `data[from..to]`, whole packets found in `found`, with their times rebased.
    fn write_range(&mut self, cmds: &mut Vec<Cmd>, data: &Bytes, found: &[TsPacket], from: usize, to: usize) {
        if from >= to {
            return;
        }
        let first = found.partition_point(|pk| pk.off < from);
        let mut copy: Option<Vec<u8>> = None;
        for pk in found[first..].iter().take_while(|pk| pk.off + TS_PACKET <= to) {
            let p = &data[pk.off..pk.off + TS_PACKET];
            self.rebaser.rebase_packet(p, pk, &mut copy, || data[from..to].to_vec(), pk.off - from);
        }
        self.write(cmds, copy.map_or_else(|| data.slice(from..to), Bytes::from));
    }

    fn write(&mut self, cmds: &mut Vec<Cmd>, data: Bytes) {
        if data.is_empty() {
            return;
        }
        if !self.seg_open {
            cmds.push(Cmd::Open { index: self.next_index });
            self.seg_open = true;
            self.seg_discontinuity = std::mem::take(&mut self.discontinuity_next);
            // The stream's tables first, so a player that starts or seeks here can decode it.
            if let (Some(pat), Some(pmt)) = (self.pat.as_ref(), self.pmt.as_ref()) {
                let mut head = Vec::with_capacity(2 * TS_PACKET);
                head.extend_from_slice(pat);
                head.extend_from_slice(pmt);
                cmds.push(Cmd::Data(Bytes::from(head)));
            }
        }
        cmds.push(Cmd::Data(data));
    }

    fn finish_segment(&mut self, cmds: &mut Vec<Cmd>, end_pts: i64) {
        if !self.seg_open {
            return;
        }
        let ms = if self.seg_start_pts >= 0 && end_pts > self.seg_start_pts {
            (end_pts - self.seg_start_pts) / TICKS_PER_MS
        } else {
            self.segment_ms
        };
        cmds.push(Cmd::Finish { index: self.next_index, duration_ms: ms.max(1), discontinuity: self.seg_discontinuity });
        self.seg_open = false;
        self.next_index += 1;
        self.seg_start_pts = -1;
    }

    /// Keeps the latest PAT and PMT, learns the video PID, and notes keyframe marks.
    fn note_packet(&mut self, p: &[u8], pk: &TsPacket) {
        if pk.pid == 0 {
            if let Some(sec) = psi_section(p, pk).filter(|s| s[0] == 0x00) {
                // Programs follow the 8-byte header, the CRC ends the section; program 0 is the NIT.
                let pmt_pid = sec[8..sec.len() - 4]
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .find(|e| (e[0], e[1]) != (0, 0))
                    .map(|e| (((e[2] & 0x1F) as u16) << 8) | e[3] as u16);
                if let Some(pid) = pmt_pid {
                    if self.pmt_pid != Some(pid) {
                        self.pmt_pid = Some(pid);
                        self.pmt = None;
                    }
                    self.pat = <[u8; TS_PACKET]>::try_from(p).ok();
                }
            }
        } else if Some(pk.pid) == self.pmt_pid {
            if let Some(sec) = psi_section(p, pk).filter(|s| s[0] == 0x02 && s.len() >= 16) {
                let info = (((sec[10] & 0x0F) as usize) << 8) | sec[11] as usize;
                let end = sec.len() - 4;
                let mut i = 12 + info;
                let mut video = None;
                while i + 5 <= end {
                    let pid = (((sec[i + 1] & 0x1F) as u16) << 8) | sec[i + 2] as u16;
                    if video.is_none() && is_video_stream_type(sec[i]) {
                        video = Some(pid);
                    }
                    i += 5 + ((((sec[i + 3] & 0x0F) as usize) << 8) | sec[i + 4] as usize);
                }
                if video != self.video_pid {
                    self.video_pid = video;
                    self.rai_seen = false;
                    self.no_rai = false;
                    if video.is_some() && self.clock_pid != video {
                        self.clock_pid = None; // taken again at the video stream's next PTS
                    }
                }
                self.pmt = <[u8; TS_PACKET]>::try_from(p).ok();
                self.pmt_seen = true;
            }
        }
        if pk.pusi && pk.rai && Some(pk.pid) == self.video_pid {
            self.rai_seen = true;
        }
    }

    /// The clock stream's PTS in `p`, unwrapped. Until the PMT names a video stream, the
    /// first stream with a PTS is the clock.
    fn clock_pts(&mut self, p: &[u8], pk: &TsPacket) -> Option<i64> {
        match self.clock_pid {
            Some(c) if c != pk.pid => return None,
            None if self.video_pid.is_some_and(|v| v != pk.pid) => return None,
            _ => {}
        }
        let pts = pes_pts(p, pk)?;
        if self.clock_pid.is_none() {
            self.clock_pid = Some(pk.pid);
            self.raw_last = -1;
        }
        if self.raw_last >= 0 && pts < self.raw_last - PTS_WRAP / 2 {
            self.wraps += 1;
        }
        self.raw_last = pts;
        Some(pts + self.wraps * PTS_WRAP)
    }

    fn keyframes_marked(&self) -> bool {
        self.video_pid.is_some() && self.rai_seen
    }

    fn is_keyframe(&self, pk: &TsPacket) -> bool {
        pk.pusi && pk.rai && Some(pk.pid) == self.video_pid
    }

    /// Whether a segment may end before this packet (a PES start of the clock stream).
    fn is_cut_point(&self, pk: &TsPacket) -> bool {
        !self.keyframes_marked() || self.is_keyframe(pk)
    }

    /// Whether a segment may start at this packet (a PES start of the clock stream at `pts`).
    fn is_start_point(&mut self, pk: &TsPacket, pts: i64) -> bool {
        if self.keyframes_marked() {
            return self.is_keyframe(pk);
        }
        if self.no_rai || (self.pmt_seen && self.video_pid.is_none()) {
            return true; // nothing to wait for: no keyframe marks, or no video
        }
        if self.wait_since_pts >= 0 && pts - self.wait_since_pts >= TimeshiftBuffer::START_WAIT_TICKS {
            self.no_rai = true; // no tables or no keyframe marks came in time
            return true;
        }
        false
    }
}

/// Disk-backed `.ts` segments of about 2 s up to 60 min (`WINDOW_MS = 3_600_000`), served as
/// a local live HLS playlist. Each segment starts at a keyframe, with the stream's PAT and PMT in
/// front, where the stream marks keyframes (P4-08). The feeder only parses and queues; files are written,
/// flushed and deleted by the buffer's own thread, so neither the feeder's Tokio worker nor the
/// playlist and segment requests wait for the disk (P2-19).
pub struct TimeshiftBuffer {
    parse: Mutex<ParseState>,
    shared: Arc<Shared>,
    tx: tokio::sync::mpsc::Sender<Cmd>,
}

impl TimeshiftBuffer {
    pub const SEGMENT_MS: i64 = 2_000;
    pub const WINDOW_MS: i64 = 3_600_000;
    const JUMP_BACK_TICKS: i64 = 90_000;
    const SKIP_WINDOW_TICKS: i64 = 120 * 90_000;
    const JUMP_AHEAD_TICKS: i64 = 10 * 90_000;
    /// How long to wait for the tables and a marked keyframe before starting a segment anyway.
    const START_WAIT_TICKS: i64 = 3 * 90_000;
    /// A segment is cut at a clock PES even without a keyframe once it is this many times
    /// `segment_ms` long.
    const MAX_SEGMENT_FACTOR: i64 = 5;
    /// Commands queued for the writer before the feeder waits (each `Data` is one HTTP chunk).
    const QUEUE: usize = 64;
    const FILE_BUFFER: usize = 1 << 20;

    /// Free space the buffer always leaves on its drive (P4-09).
    pub const FREE_FLOOR_BYTES: u64 = 2 << 30;
    /// Timeshift does not start with less room than this above the floor.
    pub const MIN_BUDGET_BYTES: u64 = 256 << 20;
    /// The most the buffer keeps on disk however much is free (about 60 min at 18 Mbit/s).
    pub const MAX_BYTES: u64 = 8 << 30;
    /// Free space is checked again after this many segments (about a minute).
    const FREE_RECHECK_SEGMENTS: u64 = 30;

    /// A buffer of up to `max_bytes` (see `disk_budget`) and the usual 60-minute window.
    pub fn with_budget(dir: PathBuf, max_bytes: u64) -> std::io::Result<Self> {
        Self::with_limits(dir, Self::SEGMENT_MS, Self::WINDOW_MS, max_bytes)
    }

    /// How much the buffer may keep on the drive that holds `dir`: the smaller of `MAX_BYTES` and
    /// free space less `FREE_FLOOR_BYTES`; an error saying why when that is too little (P4-09).
    pub fn disk_budget(dir: &Path) -> Result<u64, String> {
        let _ = fs::create_dir_all(dir);
        Self::budget_for_free(free_bytes(dir))
    }

    fn budget_for_free(free: u64) -> Result<u64, String> {
        let need = Self::FREE_FLOOR_BYTES + Self::MIN_BUDGET_BYTES;
        if free < need {
            const GB: f64 = (1u64 << 30) as f64;
            return Err(format!(
                "only {:.1} GB is free on the drive that holds the timeshift buffer, and it needs {:.2} GB",
                free as f64 / GB,
                need as f64 / GB
            ));
        }
        Ok((free - Self::FREE_FLOOR_BYTES).min(Self::MAX_BYTES))
    }

    pub fn with_config(dir: PathBuf, segment_ms: i64, window_ms: i64) -> std::io::Result<Self> {
        Self::with_limits(dir, segment_ms, window_ms, u64::MAX)
    }

    /// Segments go to a new folder under `dir`; what an earlier buffer left in `dir` is removed.
    /// An earlier buffer's writer may still be finishing, so each buffer has its own folder.
    /// The oldest segments go once the newest are `window_ms` long or `max_bytes` big; with a
    /// limited `max_bytes`, free space is checked as the buffer grows.
    pub fn with_limits(dir: PathBuf, segment_ms: i64, window_ms: i64, max_bytes: u64) -> std::io::Result<Self> {
        fs::create_dir_all(&dir)?;
        if let Ok(entries) = fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                let _ = if p.is_dir() { fs::remove_dir_all(&p) } else { fs::remove_file(&p) };
            }
        }
        let own = dir.join(format!("b{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&own)?;
        let shared = Arc::new(Shared {
            dir: own,
            published: Mutex::new(Published {
                segment_ms,
                window_ms,
                segments: VecDeque::new(),
                discontinuities: HashSet::new(),
                ended: false,
                max_bytes,
                cap_bytes: max_bytes,
                total_bytes: 0,
                evicted_ms: 0,
            }),
            closed: AtomicBool::new(false),
            deleted: AtomicBool::new(false),
            failure: Mutex::new(None),
        });
        let (tx, rx) = tokio::sync::mpsc::channel(Self::QUEUE);
        let sh = Arc::clone(&shared);
        std::thread::Builder::new().name("timeshift-writer".into()).spawn(move || writer(sh, rx))?;
        Ok(Self {
            parse: Mutex::new(ParseState::new(segment_ms)),
            shared,
            tx,
        })
    }

    pub fn segments_now(&self) -> Vec<TimeshiftSegment> {
        self.shared.published.lock().segments.iter().cloned().collect()
    }

    pub fn duration_ms(&self) -> i64 {
        self.shared.published.lock().segments.iter().map(|s| s.duration_ms).sum()
    }

    /// How far the newest data received is from the first segment the buffer ever listed: the
    /// listed and dropped segments, and the one being written (P4-09). Grows with every packet,
    /// so "behind live" moves on while paused.
    pub fn live_edge_ms(&self) -> i64 {
        let open = {
            let g = self.parse.lock();
            if g.seg_open && g.seg_start_pts >= 0 && g.last_pts > g.seg_start_pts {
                (g.last_pts - g.seg_start_pts) / TICKS_PER_MS
            } else {
                0
            }
        };
        let g = self.shared.published.lock();
        g.evicted_ms + g.segments.iter().map(|s| s.duration_ms).sum::<i64>() + open
    }

    pub fn total_bytes(&self) -> u64 {
        self.shared.published.lock().total_bytes
    }

    pub fn is_closed(&self) -> bool {
        self.shared.closed.load(Ordering::Acquire)
    }

    /// Ends input because the stream cannot be buffered; `failure` says why (P4-07).
    pub fn fail(&self, why: &str) {
        *self.shared.failure.lock() = Some(why.to_string());
        self.shared.closed.store(true, Ordering::Release);
    }

    pub fn failure(&self) -> Option<String> {
        self.shared.failure.lock().clone()
    }

    /// The source marks a discontinuity here (an HLS #EXT-X-DISCONTINUITY): the segment ends, and
    /// the next starts at a keyframe and is marked as one (P4-07).
    pub async fn discontinuity(&self) {
        let mut cmds = Vec::new();
        {
            let mut g = self.parse.lock();
            let last = g.last_pts;
            g.finish_segment(&mut cmds, last);
            g.pending = Bytes::new();
            g.scanner = TsScanner::default();
            g.discontinuity_next = g.next_index > 0;
            g.skip_until_pts = -1;
            g.waiting = true;
            g.wait_since_pts = -1;
            g.last_pts = -1;
        }
        self.send(cmds).await;
    }

    async fn send(&self, cmds: Vec<Cmd>) {
        for c in cmds {
            if self.tx.send(c).await.is_err() {
                self.shared.closed.store(true, Ordering::Release);
                return;
            }
        }
    }

    pub async fn stream_restarted(&self) {
        let mut cmds = Vec::new();
        {
            let mut g = self.parse.lock();
            let last = g.last_pts;
            g.finish_segment(&mut cmds, last);
            // A partial packet from the old connection is not continued by the new one.
            g.pending = Bytes::new();
            g.scanner = TsScanner::default();
            g.discontinuity_next = g.next_index > 0;
            g.skip_until_pts = g.last_pts;
            g.waiting = true;
            g.wait_since_pts = -1;
        }
        self.send(cmds).await;
    }

    pub async fn append(&self, data: Bytes) {
        if self.is_closed() || data.is_empty() {
            return;
        }
        let mut cmds = Vec::new();
        self.plan_append(&mut cmds, data);
        self.send(cmds).await;
    }

    fn plan_append(&self, cmds: &mut Vec<Cmd>, data: Bytes) {
        let mut guard = self.parse.lock();
        let g = &mut *guard;
        let data = if g.pending.is_empty() {
            data
        } else {
            let mut joined = Vec::with_capacity(g.pending.len() + data.len());
            joined.extend_from_slice(&g.pending);
            joined.extend_from_slice(&data);
            Bytes::from(joined)
        };
        let mut found = std::mem::take(&mut g.found);
        found.clear();
        let scanned = g.scanner.scan(&data, &mut found);
        g.pending = data.slice(scanned..);

        // Bytes before `from` are written or dropped.
        let mut from = 0usize;
        for pk in &found {
            let p = &data[pk.off..pk.off + TS_PACKET];
            g.note_packet(p, pk);
            let pts = g.clock_pts(p, pk);

            if g.waiting {
                let Some(pts) = pts else {
                    from = pk.off + TS_PACKET;
                    continue;
                };
                if g.skip_until_pts >= 0 {
                    // After a reconnect: what the server sends again is skipped.
                    if pts > g.skip_until_pts || pts < g.skip_until_pts - Self::SKIP_WINDOW_TICKS {
                        if pts > g.skip_until_pts && pts - g.skip_until_pts < Self::JUMP_AHEAD_TICKS {
                            g.discontinuity_next = false;
                        }
                        g.skip_until_pts = -1;
                        g.wait_since_pts = pts;
                    } else {
                        from = pk.off + TS_PACKET;
                        continue;
                    }
                }
                g.last_pts = pts;
                if g.wait_since_pts < 0 {
                    g.wait_since_pts = pts;
                }
                if g.is_start_point(pk, pts) {
                    g.waiting = false;
                    from = pk.off;
                    g.seg_start_pts = pts;
                } else {
                    from = pk.off + TS_PACKET;
                }
                continue;
            }

            let Some(pts) = pts else { continue };
            let jumped = g.last_pts >= 0
                && (pts < g.last_pts - Self::JUMP_BACK_TICKS || pts > g.last_pts + Self::JUMP_AHEAD_TICKS);
            if jumped {
                // The stream's time jumped: the segment ends here and the next starts at a keyframe.
                g.write_range(cmds, &data, &found, from, pk.off);
                let last = g.last_pts;
                g.finish_segment(cmds, last);
                g.discontinuity_next = true;
                g.last_pts = pts;
                g.wait_since_pts = pts;
                if g.is_start_point(pk, pts) {
                    from = pk.off;
                    g.seg_start_pts = pts;
                } else {
                    g.waiting = true;
                    from = pk.off + TS_PACKET;
                }
                continue;
            }
            g.last_pts = pts;
            let elapsed = pts - g.seg_start_pts;
            let due = (elapsed >= g.segment_ms * TICKS_PER_MS && g.is_cut_point(pk))
                || elapsed >= Self::MAX_SEGMENT_FACTOR * g.segment_ms * TICKS_PER_MS;
            if due && (g.seg_open || pk.off > from) {
                g.write_range(cmds, &data, &found, from, pk.off);
                g.finish_segment(cmds, pts);
                from = pk.off;
                g.seg_start_pts = pts;
            }
        }
        if !g.waiting {
            g.write_range(cmds, &data, &found, from, scanned);
        }
        g.found = found;
    }

    pub fn playlist(&self) -> String {
        let g = self.shared.published.lock();
        let max_dur = g
            .segments
            .iter()
            .map(|s| s.duration_ms)
            .max()
            .unwrap_or(g.segment_ms);
        let target = (max_dur + 999) / 1000;
        let media_seq = g.segments.front().map(|s| s.index).unwrap_or(0);

        let mut out = String::new();
        out.push_str("#EXTM3U\n#EXT-X-VERSION:3\n");
        out.push_str(&format!("#EXT-X-TARGETDURATION:{target}\n"));
        out.push_str(&format!("#EXT-X-MEDIA-SEQUENCE:{media_seq}\n"));
        for s in &g.segments {
            if g.discontinuities.contains(&s.index) {
                out.push_str("#EXT-X-DISCONTINUITY\n");
            }
            out.push_str(&format!("#EXTINF:{:.3},\n", (s.duration_ms as f64) / 1000.0));
            out.push_str(&format!("seg{}.ts\n", s.index));
        }
        if g.ended {
            out.push_str("#EXT-X-ENDLIST\n");
        }
        out
    }

    pub fn segment_file(&self, index: u64) -> Option<PathBuf> {
        self.shared
            .published
            .lock()
            .segments
            .iter()
            .find(|s| s.index == index)
            .map(|s| s.file.clone())
    }

    /// Ends the stream: the open segment is listed once written, then the playlist ends.
    pub async fn close(&self) {
        let mut cmds = Vec::new();
        {
            let mut g = self.parse.lock();
            let last = g.last_pts;
            g.finish_segment(&mut cmds, last);
        }
        cmds.push(Cmd::End);
        self.shared.closed.store(true, Ordering::Release);
        self.send(cmds).await;
    }

    /// Empties the playlist at once; the writer thread drops what is queued and removes the
    /// buffer's folder. Does not wait for the disk.
    pub fn delete(&self) {
        self.shared.closed.store(true, Ordering::Release);
        self.shared.deleted.store(true, Ordering::Release);
        {
            let mut g = self.shared.published.lock();
            g.segments.clear();
            g.discontinuities.clear();
            g.ended = true;
        }
        let _ = self.tx.try_send(Cmd::Stop); // full: the thread is busy and sees the flag next
    }

    /// Waits until the writer has handled everything queued so far.
    #[cfg(test)]
    async fn settle(&self) {
        let (tx, rx) = tokio::sync::oneshot::channel();
        if self.tx.send(Cmd::Barrier(tx)).await.is_ok() {
            let _ = rx.await;
        }
    }
}

/// Free space on the drive that holds `dir`. Debug builds read `ECHOSTREAM_DEBUG_FREE_BYTES`
/// instead when it is set (P4-09 test).
fn free_bytes(dir: &Path) -> u64 {
    if cfg!(debug_assertions) {
        if let Some(v) = std::env::var("ECHOSTREAM_DEBUG_FREE_BYTES").ok().and_then(|v| v.parse::<u64>().ok()) {
            return v;
        }
    }
    crate::recording::recorder::free_space_bytes(dir)
}

fn writer(shared: Arc<Shared>, mut rx: tokio::sync::mpsc::Receiver<Cmd>) {
    let mut cur: Option<(u64, PathBuf, BufWriter<File>, u64)> = None;
    let mut finished = 0u64;
    while let Some(cmd) = rx.blocking_recv() {
        if shared.deleted.load(Ordering::Acquire) {
            break;
        }
        match cmd {
            Cmd::Open { index } => {
                let path = shared.dir.join(format!("seg{index}.ts"));
                cur = match File::create(&path) {
                    Ok(f) => Some((index, path, BufWriter::with_capacity(TimeshiftBuffer::FILE_BUFFER, f), 0)),
                    Err(_) => {
                        shared.closed.store(true, Ordering::Release);
                        None
                    }
                };
            }
            Cmd::Data(b) => {
                if let Some((_, _, w, n)) = cur.as_mut() {
                    *n += b.len() as u64;
                    if w.write_all(&b).is_err() {
                        shared.closed.store(true, Ordering::Release);
                        cur = None; // a segment with a hole is not listed
                    }
                }
            }
            Cmd::Finish { index, duration_ms, discontinuity } => {
                let Some((i, path, w, bytes)) = cur.take() else { continue };
                if i != index || w.into_inner().is_err() {
                    shared.closed.store(true, Ordering::Release);
                    continue;
                }
                finished += 1;
                // With a limited budget, free space taken by others lowers it as the buffer grows.
                let free = {
                    let cap = shared.published.lock().cap_bytes;
                    (cap != u64::MAX && finished.is_multiple_of(TimeshiftBuffer::FREE_RECHECK_SEGMENTS)).then(|| free_bytes(&shared.dir))
                };
                let removed = {
                    let mut g = shared.published.lock();
                    g.segments.push_back(TimeshiftSegment { index, file: path, duration_ms, bytes });
                    g.total_bytes += bytes;
                    if discontinuity {
                        g.discontinuities.insert(index);
                    }
                    if let Some(free) = free {
                        g.max_bytes = (g.total_bytes + free.saturating_sub(TimeshiftBuffer::FREE_FLOOR_BYTES)).min(g.cap_bytes);
                    }
                    let mut removed = Vec::new();
                    while g.segments.len() > 2 {
                        let total: i64 = g.segments.iter().map(|s| s.duration_ms).sum();
                        let first_dur = g.segments.front().map(|s| s.duration_ms).unwrap_or(0);
                        if total - first_dur <= g.window_ms && g.total_bytes <= g.max_bytes {
                            break;
                        }
                        if let Some(old) = g.segments.pop_front() {
                            g.discontinuities.remove(&old.index);
                            g.total_bytes -= old.bytes;
                            g.evicted_ms += old.duration_ms;
                            removed.push(old.file);
                        }
                    }
                    removed
                };
                for f in removed {
                    let _ = fs::remove_file(f);
                }
            }
            Cmd::End => shared.published.lock().ended = true,
            Cmd::Stop => {}
            #[cfg(test)]
            Cmd::Barrier(done) => {
                let _ = done.send(());
            }
        }
    }
    drop(cur);
    if shared.deleted.load(Ordering::Acquire) {
        let _ = fs::remove_dir_all(&shared.dir);
    }
}

/// How feeding an HLS stream ended.
enum HlsEnd {
    /// The connection or a playlist reload failed: reconnect.
    Interrupted,
    /// The list ended (#EXT-X-ENDLIST) and every segment was fed.
    Ended,
    /// The stream cannot be buffered: fMP4 or encrypted segments.
    Unsupported(String),
}

/// Fetches a playlist; returns its text and the URL it came from after redirects, which its
/// relative segment URLs are resolved against.
async fn fetch_playlist(client: &reqwest::Client, url: &str, headers: &HeaderMap) -> Option<(String, String)> {
    let resp = client.get(url).headers(headers.clone()).send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let base = resp.url().to_string();
    Some((resp.text().await.ok()?, base))
}

/// Feeds an HLS stream's TS segments into `buffer` in order, reloading the list (P4-07). A live
/// list starts three segments before its end, where a player joining live starts; a finished one
/// at its first segment. After a reconnect it goes on at `next_seq` while that is still listed.
#[allow(clippy::too_many_arguments)]
async fn feed_hls(
    client: &reqwest::Client,
    headers: &HeaderMap,
    url: &str,
    first: (String, String),
    buffer: &TimeshiftBuffer,
    cancelled: &AtomicBool,
    next_seq: &mut Option<u64>,
    got_bytes: &mut bool,
    live_share: &Option<(Arc<LiveShare>, String)>,
) -> HlsEnd {
    let mut playlist_url = url.to_string();
    let mut list = HlsPlaylist::parse(&first.0, &first.1);
    if let Some(best) = list.best_variant().map(str::to_string) {
        playlist_url = best;
        let Some((text, base)) = fetch_playlist(client, &playlist_url, headers).await else {
            return HlsEnd::Interrupted;
        };
        list = HlsPlaylist::parse(&text, &base);
    }
    let mut fed = next_seq.is_some();
    loop {
        if cancelled.load(Ordering::Relaxed) || buffer.is_closed() {
            return HlsEnd::Interrupted;
        }
        if let Some(why) = list.unsupported.take() {
            return HlsEnd::Unsupported(if why.contains("encrypted") {
                "the stream is encrypted".to_string()
            } else {
                "the stream's format (fMP4 HLS) cannot be buffered".to_string()
            });
        }
        let count = list.segments.len() as u64;
        if count > 0 {
            let first_seq = list.media_sequence;
            let last = first_seq + count - 1;
            let restarted = next_seq.is_some_and(|n| n > last + 1); // the list's numbering went back
            let mut cur = match *next_seq {
                Some(n) if n >= first_seq && n <= last + 1 => n,
                Some(n) if n < first_seq => first_seq, // fell behind the list: the time gap shows
                _ if list.ended => first_seq,
                _ => last.saturating_sub(2).max(first_seq),
            };
            if restarted && fed {
                buffer.discontinuity().await;
            }
            while cur <= last {
                if cancelled.load(Ordering::Relaxed) || buffer.is_closed() {
                    *next_seq = Some(cur);
                    return HlsEnd::Interrupted;
                }
                let idx = (cur - first_seq) as usize;
                if fed && list.discontinuity.get(idx).copied().unwrap_or(false) {
                    buffer.discontinuity().await;
                }
                if let Ok(mut seg) = client.get(&list.segments[idx]).headers(headers.clone()).send().await {
                    if seg.status().is_success() {
                        while let Ok(Some(chunk)) = seg.chunk().await {
                            if chunk.is_empty() {
                                continue;
                            }
                            *got_bytes = true;
                            if let Some((share, id)) = live_share {
                                share.publish(id, &chunk);
                            }
                            buffer.append(chunk).await;
                        }
                    }
                }
                fed = true;
                cur += 1;
            }
            *next_seq = Some(cur);
        }
        if list.ended {
            return HlsEnd::Ended;
        }
        let wait_ms = ((list.target_duration_s * 1000) / 2).clamp(1000, 5000);
        tokio::time::sleep(Duration::from_millis(wait_ms)).await;
        let Some((text, base)) = fetch_playlist(client, &playlist_url, headers).await else {
            return HlsEnd::Interrupted;
        };
        list = HlsPlaylist::parse(&text, &base);
    }
}

/// Streams a live channel with auto-reconnect into a `TimeshiftBuffer` (and optionally a
/// `LiveShare` feed): an MPEG-TS URL as it arrives, an HLS one segment by segment (P4-07).
pub struct TimeshiftFeeder {
    cancelled: Arc<AtomicBool>,
    handle: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl TimeshiftFeeder {
    const RETRY_DELAYS_MS: [u64; 5] = [1500, 3000, 5000, 10_000, 15_000];

    pub fn start(
        buffer: Arc<TimeshiftBuffer>,
        url: String,
        user_agent: String,
        referrer: String,
        extra_headers: Vec<(String, String)>,
        live_share: Option<(Arc<LiveShare>, String)>,
    ) -> Self {
        let cancelled = Arc::new(AtomicBool::new(false));
        let cancel_clone = Arc::clone(&cancelled);

        let handle = tokio::spawn(crate::perf::PollTimed::new("timeshift_feeder", async move {
            let client = reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(10))
                .read_timeout(Duration::from_secs(20))
                .build()
                .unwrap_or_default();

            let mut failures = 0usize;
            let mut hls_next_seq: Option<u64> = None;
            while !cancel_clone.load(Ordering::Relaxed) && !buffer.is_closed() {
                buffer.stream_restarted().await;

                let mut headers = HeaderMap::new();
                let ua = if user_agent.trim().is_empty() {
                    crate::USER_AGENT
                } else {
                    user_agent.trim()
                };
                if let Ok(v) = HeaderValue::from_str(ua) {
                    headers.insert(USER_AGENT, v);
                }
                if !referrer.trim().is_empty() {
                    if let Ok(v) = HeaderValue::from_str(referrer.trim()) {
                        headers.insert(REFERER, v);
                    }
                }
                for (k, v) in &extra_headers {
                    if let (Ok(name), Ok(val)) = (
                        HeaderName::from_bytes(k.as_bytes()),
                        HeaderValue::from_str(v),
                    ) {
                        headers.insert(name, val);
                    }
                }

                let mut got_bytes = false;
                let mut finished = false;
                if let Ok(mut resp) = client.get(&url).headers(headers.clone()).send().await {
                    let content_type = resp
                        .headers()
                        .get(CONTENT_TYPE)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    if resp.status().is_success() && HlsPlaylist::looks_like_hls(&url, &content_type) {
                        let base = resp.url().to_string();
                        let end = match resp.text().await {
                            Ok(text) => {
                                feed_hls(&client, &headers, &url, (text, base), &buffer, &cancel_clone, &mut hls_next_seq, &mut got_bytes, &live_share).await
                            }
                            Err(_) => HlsEnd::Interrupted,
                        };
                        match end {
                            HlsEnd::Interrupted => {}
                            HlsEnd::Ended => finished = true,
                            HlsEnd::Unsupported(why) => {
                                buffer.fail(&why);
                                finished = true;
                            }
                        }
                    } else if resp.status().is_success() {
                        while !cancel_clone.load(Ordering::Relaxed) && !buffer.is_closed() {
                            match resp.chunk().await {
                                Ok(Some(chunk)) if !chunk.is_empty() => {
                                    got_bytes = true;
                                    if let Some((ref share, ref id)) = live_share {
                                        share.publish(id, &chunk);
                                    }
                                    buffer.append(chunk).await;
                                }
                                Ok(Some(_)) => {}
                                Ok(None) | Err(_) => break,
                            }
                        }
                    }
                }

                if got_bytes {
                    failures = 0;
                } else {
                    failures += 1;
                }

                if finished || cancel_clone.load(Ordering::Relaxed) || buffer.is_closed() {
                    break;
                }
                let delay = Self::RETRY_DELAYS_MS[failures.min(Self::RETRY_DELAYS_MS.len() - 1)];
                tokio::time::sleep(Duration::from_millis(delay)).await;
            }

            buffer.close().await;
            if let Some((ref share, ref id)) = live_share {
                share.close(id);
            }
        }));

        Self {
            cancelled,
            handle: Mutex::new(Some(handle)),
        }
    }

    pub fn stop(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.lock().take() {
            h.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VIDEO: u16 = 0x100;
    const AUDIO: u16 = 0x101;
    const PMT_PID: u16 = 0x1000;

    /// A PES start packet with a PTS; with `rai`, an adaptation field marks a keyframe.
    fn pes_packet(pid: u16, stream_id: u8, pts_90k: i64, rai: bool) -> [u8; 188] {
        let mut pkt = [0xFFu8; 188];
        pkt[0] = TS_SYNC;
        pkt[1] = 0x40 | ((pid >> 8) as u8 & 0x1F); // PUSI=1
        pkt[2] = (pid & 0xFF) as u8;
        let mut q = 4;
        if rai {
            pkt[3] = 0x30; // adaptation field and payload
            pkt[4] = 1;
            pkt[5] = 0x40; // random_access_indicator
            q = 6;
        } else {
            pkt[3] = 0x10; // payload only
        }
        let p = pts_90k as u64;
        let pes = [
            0x00, 0x00, 0x01, stream_id, 0x00, 0x00, 0x80, 0x80, 0x05,
            0x21 | (((p >> 29) as u8) & 0x0E),
            ((p >> 22) & 0xFF) as u8,
            0x01 | (((p >> 14) as u8) & 0xFE),
            ((p >> 7) & 0xFF) as u8,
            0x01 | (((p << 1) as u8) & 0xFE),
        ];
        pkt[q..q + pes.len()].copy_from_slice(&pes);
        pkt
    }

    /// A packet that continues a PES; its payload has 0x47 bytes here and there.
    fn cont_packet(pid: u16, seed: u8) -> [u8; 188] {
        let mut pkt = [0u8; 188];
        pkt[0] = TS_SYNC;
        pkt[1] = (pid >> 8) as u8 & 0x1F;
        pkt[2] = (pid & 0xFF) as u8;
        pkt[3] = 0x10 | (seed & 0x0F);
        for (j, b) in pkt.iter_mut().enumerate().skip(4) {
            *b = if (j * 7 + seed as usize * 13) % 29 == 0 { TS_SYNC } else { 0x80 | ((j as u8).wrapping_mul(3) ^ seed) };
        }
        pkt
    }

    fn psi_packet(pid: u16, section: &[u8]) -> [u8; 188] {
        let mut pkt = [0xFFu8; 188];
        pkt[0] = TS_SYNC;
        pkt[1] = 0x40 | ((pid >> 8) as u8 & 0x1F);
        pkt[2] = (pid & 0xFF) as u8;
        pkt[3] = 0x10;
        pkt[4] = 0; // pointer field
        pkt[5..5 + section.len()].copy_from_slice(section);
        pkt
    }

    /// A PAT naming PMT_PID for program 1.
    fn pat_packet() -> [u8; 188] {
        psi_packet(0, &[0x00, 0xB0, 13, 0x00, 0x01, 0xC1, 0, 0, 0x00, 0x01, 0xE0 | (PMT_PID >> 8) as u8, PMT_PID as u8, 0, 0, 0, 0])
    }

    /// A PMT listing `(stream_type, pid)` streams.
    fn pmt_packet(streams: &[(u8, u16)]) -> [u8; 188] {
        let mut sec = vec![0x02, 0xB0, (13 + 5 * streams.len()) as u8, 0x00, 0x01, 0xC1, 0, 0, 0xE0 | (VIDEO >> 8) as u8, VIDEO as u8, 0xF0, 0];
        for &(t, pid) in streams {
            sec.extend_from_slice(&[t, 0xE0 | (pid >> 8) as u8, pid as u8, 0xF0, 0]);
        }
        sec.extend_from_slice(&[0, 0, 0, 0]);
        psi_packet(PMT_PID, &sec)
    }

    fn tables(streams: &[(u8, u16)]) -> Vec<u8> {
        let mut v = pat_packet().to_vec();
        v.extend_from_slice(&pmt_packet(streams));
        v
    }

    /// `frames` video frames at 25 fps from PTS 1 s, each a PES start and 3 more packets, audio
    /// every other frame, the tables every 10 frames. With `gop`, frames 6, 6+gop, ... are
    /// marked keyframes, so the stream does not start at one.
    fn sample_stream(frames: usize, gop: Option<usize>, streams: &[(u8, u16)]) -> Vec<u8> {
        sample_stream_from(frames, gop, streams, 90_000)
    }

    fn sample_stream_from(frames: usize, gop: Option<usize>, streams: &[(u8, u16)], first_pts: i64) -> Vec<u8> {
        let mut out = Vec::new();
        let video = streams.iter().any(|&(_, pid)| pid == VIDEO);
        for k in 0..frames {
            if k % 10 == 0 {
                out.extend_from_slice(&tables(streams));
            }
            let pts = first_pts + k as i64 * 3_600;
            if video {
                out.extend_from_slice(&pes_packet(VIDEO, 0xE0, pts, gop.is_some_and(|n| k % n == 6)));
                for c in 0..3 {
                    out.extend_from_slice(&cont_packet(VIDEO, (k * 3 + c) as u8));
                }
            }
            if k % 2 == 0 {
                out.extend_from_slice(&pes_packet(AUDIO, 0xC0, pts + 1_800, false));
            }
        }
        out
    }

    async fn feed_in_pieces(buf: &TimeshiftBuffer, data: &[u8]) {
        let sizes = [1000usize, 7, 4096, 188, 333, 20_000];
        let mut at = 0;
        let mut n = 0;
        while at < data.len() {
            let end = (at + sizes[n % sizes.len()]).min(data.len());
            buf.append(Bytes::copy_from_slice(&data[at..end])).await;
            at = end;
            n += 1;
        }
    }

    fn packets_of(file: &std::path::Path) -> Vec<([u8; 188], TsPacket)> {
        let b = fs::read(file).unwrap();
        assert_eq!(b.len() % 188, 0, "{} holds whole packets", file.display());
        b.chunks(188).map(|p| (<[u8; 188]>::try_from(p).unwrap(), TsPacket::parse(p, 0))).collect()
    }

    fn temp_dir() -> PathBuf {
        std::env::temp_dir().join(format!("echostream_ts_test_{}", uuid::Uuid::new_v4()))
    }

    /// A PES start with a PTS, a DTS with `dts`, and a PCR in the adaptation field with `pcr`.
    fn timed_packet(pid: u16, stream_id: u8, pts: i64, dts: Option<i64>, pcr: Option<i64>, rai: bool) -> [u8; 188] {
        let mut pkt = [0xFFu8; 188];
        pkt[0] = TS_SYNC;
        pkt[1] = 0x40 | ((pid >> 8) as u8 & 0x1F);
        pkt[2] = (pid & 0xFF) as u8;
        let mut q = 4;
        if rai || pcr.is_some() {
            pkt[3] = 0x30;
            pkt[4] = if pcr.is_some() { 7 } else { 1 };
            pkt[5] = if rai { 0x40 } else { 0 } | if pcr.is_some() { 0x10 } else { 0 };
            if let Some(v) = pcr {
                write_pcr_base(&mut pkt[6..], v);
                pkt[11] = 0;
            }
            q = 5 + pkt[4] as usize;
        } else {
            pkt[3] = 0x10;
        }
        let stamp = |prefix: u8, v: i64| {
            let mut b = [(prefix << 4) | 1, 0, 1, 0, 1];
            write_ts33(&mut b, v);
            b
        };
        let flags = if dts.is_some() { 0xC0 } else { 0x80 };
        let mut pes = vec![0x00, 0x00, 0x01, stream_id, 0x00, 0x00, 0x80, flags, if dts.is_some() { 10 } else { 5 }];
        pes.extend_from_slice(&stamp(if dts.is_some() { 3 } else { 2 }, pts));
        if let Some(d) = dts {
            pes.extend_from_slice(&stamp(1, d));
        }
        pkt[q..q + pes.len()].copy_from_slice(&pes);
        pkt
    }

    /// Video and audio PES times in the buffer's segments, in order.
    fn written_times(buf: &TimeshiftBuffer) -> (Vec<i64>, Vec<i64>) {
        let (mut video, mut audio) = (Vec::new(), Vec::new());
        for s in buf.segments_now() {
            for (p, pk) in packets_of(&s.file) {
                match (pes_pts(&p, &pk), pk.pid) {
                    (Some(t), VIDEO) => video.push(t),
                    (Some(t), AUDIO) => audio.push(t),
                    _ => {}
                }
            }
        }
        (video, audio)
    }

    #[test]
    fn time_stamps_and_pcr_are_read_and_written_with_their_marker_bits() {
        let mut b = [0x31, 0, 1, 0, 1];
        for v in [0, 1, 90_000, PTS_WRAP - 1, 0x1_2345_6789 & (PTS_WRAP - 1)] {
            write_ts33(&mut b, v);
            assert_eq!(read_ts33(&b), v);
            assert_eq!((b[0] & 0xF1, b[2] & 1, b[4] & 1), (0x31, 1, 1), "prefix and markers kept");
        }
        let mut c = [0u8, 0, 0, 0, 0x7E, 0x55];
        for v in [0, 1, 27_000_000, PTS_WRAP - 1] {
            write_pcr_base(&mut c, v);
            assert_eq!(read_pcr_base(&c), v);
            assert_eq!((c[4] & 0x7F, c[5]), (0x7E, 0x55), "reserved bits and extension kept");
        }
        assert_eq!(wrap_delta(5), 5);
        assert_eq!(wrap_delta(-5 + PTS_WRAP), -5);
        assert_eq!(wrap_delta(PTS_WRAP - 3_600), -3_600);
    }

    /// Sprint 10: one shift per stretch of the source's time, for every stream in it.
    #[test]
    fn the_rebaser_shifts_every_stream_of_a_restarted_clock_alike() {
        let mut r = Rebaser::default();
        let t0 = 1_000_000;
        assert_eq!(r.pes_shift(VIDEO, t0), 0, "the first stretch is not shifted");
        assert_eq!(r.pes_shift(AUDIO, t0 + 1_800), 0);
        // Video runs on for 13 s while audio has a gap: audio's return is not a jump.
        let v_end = t0 + 13 * 25 * 3_600;
        for k in 1..=13 * 25 {
            assert_eq!(r.pes_shift(VIDEO, t0 + k * 3_600), 0);
        }
        assert_eq!(r.pes_shift(AUDIO, v_end + 1_800), 0, "an audio gap is not a jump");
        assert_eq!(r.pcr_shift(v_end - 60_000), 0);

        // The source's clock restarts; audio's PES comes first.
        let t1 = 900_000;
        let s = r.pes_shift(AUDIO, t1 + 1_800);
        assert_ne!(s.rem_euclid(PTS_WRAP), 0);
        assert_eq!(r.pes_shift(VIDEO, t1), s, "video joins the stretch audio started");
        assert!(t1 + s > v_end + 3_600, "it starts after the last frame before it ends");
        assert!(t1 + s <= v_end + 3_600 + 2 * Rebaser::GAP, "and right after");
        assert_eq!(r.pcr_shift(t1 - 60_000), s, "a PCR of the new stretch moves with it");
        assert_eq!(r.pcr_shift(v_end - 30_000), 0, "a late PCR of the old one does not");
        for k in 1..50 {
            assert_eq!(r.pes_shift(VIDEO, t1 + k * 3_600), s);
            assert_eq!(r.pes_shift(AUDIO, t1 + k * 3_600 + 1_800), s);
        }

        // A clock that wraps at 2^33 runs on: no shift beyond the wrap itself.
        let mut w = Rebaser::default();
        assert_eq!(w.pes_shift(VIDEO, PTS_WRAP - 3_600), 0);
        assert_eq!(w.pes_shift(VIDEO, 0).rem_euclid(PTS_WRAP), 0);
        assert_eq!(w.pes_shift(VIDEO, 3_600).rem_euclid(PTS_WRAP), 0);
    }

    /// Sprint 10: where the stream's clock restarts (a looped file), the buffer's time runs on,
    /// so mpv does not stall on lavf passing the reset on; the jump still starts a segment.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_restart_of_the_streams_clock_is_rebased_so_the_buffer_runs_on() {
        let dir = temp_dir();
        let buf = TimeshiftBuffer::with_config(dir.clone(), 2_000, 600_000).unwrap();
        let a = sample_stream_from(150, Some(12), &AV, 600 * 90_000);
        let b = sample_stream_from(150, Some(12), &AV, 90_000);
        feed_in_pieces(&buf, &[a, b].concat()).await;
        buf.append(Bytes::from_static(&[TS_SYNC])).await;
        buf.close().await;
        buf.settle().await;

        let m3u8 = buf.playlist();
        assert_eq!(m3u8.matches("#EXT-X-DISCONTINUITY").count(), 1, "{m3u8}");
        let (video, audio) = written_times(&buf);
        assert_eq!(video.len(), 2 * 144, "both stretches from their first keyframe");
        assert_eq!(video[0], 600 * 90_000 + 6 * 3_600, "before the restart nothing is shifted");
        for w in video.windows(2) {
            assert!(w[1] > w[0] && w[1] - w[0] <= 3_600 + 2 * Rebaser::GAP + 3_600, "video runs on: {w:?}");
        }
        for w in audio.windows(2) {
            assert!(w[1] > w[0] && w[1] - w[0] <= 7_200 + 2 * Rebaser::GAP + 3_600, "audio runs on: {w:?}");
        }
        assert_eq!(audio.last().unwrap() - video.last().unwrap(), -1_800, "audio keeps its place next to video");
        buf.delete();
        let _ = fs::remove_dir_all(&dir);
    }

    /// Sprint 10: DTS and PCR move with the PTS, so their distances stay as they came.
    #[tokio::test(flavor = "multi_thread")]
    async fn dts_and_pcr_are_shifted_with_the_pts() {
        let dir = temp_dir();
        let buf = TimeshiftBuffer::with_config(dir.clone(), 2_000, 600_000).unwrap();
        let mut data = Vec::new();
        for base in [5_000 * 90_000i64, 40 * 90_000] {
            for k in 0..100i64 {
                if k % 10 == 0 {
                    data.extend_from_slice(&tables(&AV));
                }
                let dts = base + k * 3_600;
                data.extend_from_slice(&timed_packet(VIDEO, 0xE0, dts + 7_200, Some(dts), Some(dts - 9_000), k % 12 == 0));
                data.extend_from_slice(&cont_packet(VIDEO, k as u8));
                data.extend_from_slice(&timed_packet(AUDIO, 0xC0, dts + 1_800, None, None, false));
            }
        }
        feed_in_pieces(&buf, &data).await;
        buf.append(Bytes::from_static(&[TS_SYNC])).await;
        buf.close().await;
        buf.settle().await;

        let mut dts_seen = Vec::new();
        for s in buf.segments_now() {
            for (p, pk) in packets_of(&s.file) {
                if pk.pid != VIDEO || !pk.pusi {
                    continue;
                }
                let (pts_at, dts_at) = pes_time_fields(&p, &pk).unwrap();
                let (pts, dts) = (read_ts33(&p[pts_at..]), read_ts33(&p[dts_at.unwrap()..]));
                let pcr = read_pcr_base(&p[pcr_field(&p).unwrap()..]);
                assert_eq!((pts - dts, dts - pcr), (7_200, 9_000), "at DTS {dts}");
                dts_seen.push(dts);
            }
        }
        assert_eq!(dts_seen[0], 5_000 * 90_000, "the first stretch is as it came");
        assert!(dts_seen.len() > 150, "{} frames", dts_seen.len());
        assert!(dts_seen.windows(2).all(|w| w[1] > w[0] && w[1] - w[0] < 30_000), "DTS runs on: {dts_seen:?}");
        buf.delete();
        let _ = fs::remove_dir_all(&dir);
    }

    /// P4-08: a 0x47 at the start of junk, or inside a payload, is not taken for a packet start.
    #[test]
    fn a_sync_byte_counts_only_when_more_follow_188_bytes_on() {
        let mut data = vec![0x47, 0x40, 0x11, 0x30, 0x00, 0x22, 0x33, 0x44, 0x55, 0x66]; // junk that starts like a packet
        let mut want = Vec::new();
        for k in 0..8u8 {
            if k == 4 {
                data.extend_from_slice(&[0x47, 0x01, 0x47, 0x02, 0x03]); // junk between packets
            }
            want.push(data.len());
            data.extend_from_slice(&cont_packet(VIDEO, k));
        }
        // The junk's 0x47 has another 188 bytes on (a payload byte of the first packet), not a third.
        data[188] = TS_SYNC;
        assert_ne!(data[376], TS_SYNC);

        // In pieces, as `plan_append` passes them: what a scan leaves goes in front of the next piece.
        let mut scanner = TsScanner::default();
        let (mut found, mut pending, mut base) = (Vec::new(), Vec::<u8>::new(), 0usize);
        for piece in data.chunks(50) {
            pending.extend_from_slice(piece);
            let mut f = Vec::new();
            let used = scanner.scan(&pending, &mut f);
            found.extend(f.iter().map(|pk| base + pk.off));
            pending.drain(..used);
            base += used;
        }
        // The last packet waits for the sync byte after it.
        assert_eq!(found, want[..7], "packets found at {found:?}, real ones at {want:?}");
        assert_eq!(base, want[7]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_clock_reads_pts_across_pieces_and_unwraps_it() {
        let dir = temp_dir();
        let buf = TimeshiftBuffer::with_config(dir.clone(), 2_000, 60_000).unwrap();
        let mut data = tables(&[(0x02, VIDEO)]);
        for (k, pts) in [PTS_WRAP - 90_000, PTS_WRAP - 45_000, 0, 45_000, 90_000].into_iter().enumerate() {
            data.extend_from_slice(&pes_packet(VIDEO, 0xE0, pts, k == 0));
        }
        data.extend_from_slice(&pes_packet(VIDEO, 0xE0, 135_000, false)); // makes the one before it whole
        feed_in_pieces(&buf, &data).await;
        let g = buf.parse.lock();
        assert_eq!(g.last_pts, PTS_WRAP + 90_000, "the PTS after the wrap continues from before it");
        assert_eq!(g.clock_pid, Some(VIDEO));
        drop(g);
        buf.delete();
        let _ = fs::remove_dir_all(&dir);
    }

    /// P4-08: each segment starts at a keyframe, with the PAT and PMT in front; the frames before
    /// the first keyframe are not kept.
    #[tokio::test(flavor = "multi_thread")]
    async fn segments_start_at_a_keyframe_with_the_tables_in_front() {
        let dir = temp_dir();
        let buf = TimeshiftBuffer::with_config(dir.clone(), 2_000, 600_000).unwrap();
        let streams = [(0x02, VIDEO), (0x03, AUDIO)];
        feed_in_pieces(&buf, &sample_stream(300, Some(12), &streams)).await;
        buf.close().await;
        buf.settle().await;

        let segs = buf.segments_now();
        assert!(segs.len() >= 4, "{} segments", segs.len());
        for (n, s) in segs.iter().enumerate() {
            let pkts = packets_of(&s.file);
            assert_eq!((pkts[0].1.pid, pkts[1].1.pid), (0, PMT_PID), "seg{n} starts with the PAT and PMT");
            let first_video = pkts.iter().find(|(_, pk)| pk.pid == VIDEO && pk.pusi).unwrap();
            assert!(first_video.1.rai, "seg{n}'s first video frame is a keyframe");
            if n + 1 < segs.len() {
                // Keyframes every 480 ms: the first one at least 2 s on.
                assert_eq!(s.duration_ms, 2_400, "seg{n}");
            }
        }
        let pkts = packets_of(&segs[0].file);
        let (p, pk) = pkts.iter().find(|(_, pk)| pk.pid == VIDEO && pk.pusi).unwrap();
        assert_eq!(pes_pts(p, pk), Some(90_000 + 6 * 3_600), "seg0 starts at the first keyframe");
        buf.delete();
        let _ = fs::remove_dir_all(&dir);
    }

    /// Without keyframe marks, segments start once START_WAIT has passed and are cut at any
    /// video PES; an audio-only stream starts at once.
    #[tokio::test(flavor = "multi_thread")]
    async fn streams_without_keyframe_marks_or_video_still_segment() {
        let dir = temp_dir();
        let buf = TimeshiftBuffer::with_config(dir.clone(), 2_000, 600_000).unwrap();
        feed_in_pieces(&buf, &sample_stream(300, None, &[(0x02, VIDEO), (0x03, AUDIO)])).await;
        buf.close().await;
        buf.settle().await;
        let segs = buf.segments_now();
        assert!(segs.len() >= 4, "{} segments", segs.len());
        let pkts = packets_of(&segs[0].file);
        let (p, pk) = pkts.iter().find(|(_, pk)| pk.pid == VIDEO && pk.pusi).unwrap();
        assert_eq!(pes_pts(p, pk), Some(90_000 + 75 * 3_600), "starts 3 s after the first frame");
        assert!(segs[..segs.len() - 1].iter().all(|s| s.duration_ms == 2_000));
        buf.delete();

        let buf = TimeshiftBuffer::with_config(dir.clone(), 2_000, 600_000).unwrap();
        feed_in_pieces(&buf, &sample_stream(300, None, &[(0x03, AUDIO)])).await;
        buf.close().await;
        buf.settle().await;
        let segs = buf.segments_now();
        let pkts = packets_of(&segs[0].file);
        let (p, pk) = pkts.iter().find(|(_, pk)| pk.pid == AUDIO && pk.pusi).unwrap();
        assert_eq!(pes_pts(p, pk), Some(90_000 + 1_800), "an audio-only stream starts at its first PES");
        buf.delete();
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn timeshift_buffer_segments_playlist_and_reconnect() {
        let dir = temp_dir();
        let buf = TimeshiftBuffer::with_config(dir.clone(), 2_000, 6_000).unwrap();
        buf.append(Bytes::from(tables(&[(0x02, VIDEO)]))).await;

        // Keyframes at 0s, 1s, 2s, 3s, 4s (at 2s and 4s should cut segments); each packet is
        // whole once the next one's sync byte arrives.
        for sec in 0..=4 {
            let pkt = pes_packet(VIDEO, 0xE0, sec * 90_000, true);
            buf.append(Bytes::copy_from_slice(&pkt)).await;
        }
        buf.append(Bytes::from_static(&[TS_SYNC])).await;
        buf.settle().await;
        assert_eq!(buf.segments_now().len(), 2);
        assert_eq!(buf.duration_ms(), 4_000);

        // Reconnect with burst overlapping last_pts (3s, 4s, 5s)
        buf.stream_restarted().await;
        buf.append(Bytes::from(tables(&[(0x02, VIDEO)]))).await;
        for sec in 3..=5 {
            let pkt = pes_packet(VIDEO, 0xE0, sec * 90_000, true);
            buf.append(Bytes::copy_from_slice(&pkt)).await;
        }
        buf.append(Bytes::from_static(&[TS_SYNC])).await;

        buf.close().await;
        buf.settle().await;
        let m3u8 = buf.playlist();
        assert!(m3u8.contains("#EXTM3U"));
        assert!(m3u8.contains("#EXT-X-ENDLIST"));
        assert!(m3u8.contains("seg0.ts"));
        assert!(m3u8.contains("seg2.ts"), "the reconnect's keyframe at 5 s starts a segment");
        assert!(!m3u8.contains("#EXT-X-DISCONTINUITY"), "the stream went on where it stopped");
        assert!(buf.segment_file(0).unwrap().exists());

        buf.delete();
        assert!(buf.segments_now().is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    /// P2-19: a listed segment's file is complete, the window drops old files, and `delete`
    /// leaves nothing behind once the writer thread has stopped.
    #[tokio::test(flavor = "multi_thread")]
    async fn listed_segments_are_complete_old_ones_are_removed_and_delete_cleans_up() {
        let dir = temp_dir();
        let buf = TimeshiftBuffer::with_config(dir.clone(), 2_000, 6_000).unwrap();
        buf.append(Bytes::from(tables(&[(0x02, VIDEO)]))).await;
        // One keyframe packet every 0.5 s for 20 s: 2 s segments of 4 packets each, plus the
        // PAT and PMT in front.
        for half in 0..40 {
            let pkt = pes_packet(VIDEO, 0xE0, half * 45_000, true);
            buf.append(Bytes::copy_from_slice(&pkt)).await;
            buf.settle().await;
            for seg in buf.segments_now() {
                assert_eq!(fs::metadata(&seg.file).unwrap().len(), 6 * 188, "seg{} listed before it was complete", seg.index);
            }
        }
        let segs = buf.segments_now();
        assert_eq!(segs.iter().map(|s| s.index).collect::<Vec<_>>(), vec![5, 6, 7, 8], "seg9 is still open; a 6 s window keeps the 4 before it");
        assert!(!segs[0].file.with_file_name("seg4.ts").exists(), "a segment out of the window is deleted");
        let own = segs[0].file.parent().unwrap().to_path_buf();
        assert_eq!(fs::read_dir(&own).unwrap().count(), 5, "4 listed segments and the open one");

        // A second buffer on the same folder clears what the first left.
        buf.delete();
        let t0 = std::time::Instant::now();
        while own.exists() && t0.elapsed() < Duration::from_secs(5) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(!own.exists(), "delete removes the buffer's folder");
        assert!(buf.playlist().contains("#EXT-X-ENDLIST") && buf.is_closed());
        let _ = fs::remove_dir_all(&dir);
    }

    const HLS_TYPE: &str = "application/vnd.apple.mpegurl";
    const AV: [(u8, u16); 2] = [(0x02, VIDEO), (0x03, AUDIO)];

    /// A local HTTP server answering from `routes` (path: content type, body); counts requests.
    fn panel(routes: std::collections::HashMap<String, (&'static str, Vec<u8>)>) -> (u16, Arc<Mutex<std::collections::HashMap<String, usize>>>) {
        use std::io::Read;
        let srv = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = srv.local_addr().unwrap().port();
        let hits = Arc::new(Mutex::new(std::collections::HashMap::new()));
        let seen = Arc::clone(&hits);
        std::thread::spawn(move || {
            for s in srv.incoming() {
                let Ok(mut s) = s else { continue };
                let mut buf = [0u8; 4096];
                let n = s.read(&mut buf).unwrap_or(0);
                let path = String::from_utf8_lossy(&buf[..n]).split(' ').nth(1).unwrap_or("").to_string();
                *seen.lock().entry(path.clone()).or_insert(0) += 1;
                match routes.get(&path) {
                    Some((ct, body)) => {
                        let head = format!("HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                        let _ = s.write_all(head.as_bytes());
                        let _ = s.write_all(body);
                    }
                    None => {
                        let _ = s.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                    }
                }
            }
        });
        (port, hits)
    }

    fn split_packets(data: &[u8], parts: usize) -> Vec<Vec<u8>> {
        let per = (data.len() / 188).div_ceil(parts);
        data.chunks(per * 188).map(|c| c.to_vec()).collect()
    }

    /// The PTS of the first marked keyframe in `data`.
    fn first_keyframe_pts(data: &[u8]) -> i64 {
        data.chunks(188)
            .map(|p| (p, TsPacket::parse(p, 0)))
            .find(|(_, pk)| pk.pid == VIDEO && pk.pusi && pk.rai)
            .and_then(|(p, pk)| pes_pts(p, &pk))
            .unwrap()
    }

    async fn wait_until(what: impl Fn() -> bool, secs: u64) {
        let t0 = std::time::Instant::now();
        while !what() && t0.elapsed() < Duration::from_secs(secs) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// P4-07: an HLS live channel is fed from its best variant, three segments before the end of
    /// the list, segment after segment, and the list is reloaded.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_hls_live_channel_is_fed_from_three_segments_before_its_end() {
        let pieces = split_packets(&sample_stream(300, Some(12), &AV), 6);
        let mut routes = std::collections::HashMap::new();
        routes.insert("/live/master.m3u8".to_string(), (HLS_TYPE, b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=800000\nlow/index.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=2000000\nhigh/index.m3u8\n".to_vec()));
        let mut list = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:100\n".to_string();
        for (i, p) in pieces.iter().enumerate() {
            list += &format!("#EXTINF:2.0,\nseg{}.ts\n", 100 + i);
            routes.insert(format!("/live/high/seg{}.ts", 100 + i), ("video/mp2t", p.clone()));
        }
        routes.insert("/live/high/index.m3u8".to_string(), (HLS_TYPE, list.into_bytes()));
        let (port, hits) = panel(routes);
        let dir = temp_dir();
        let buf = Arc::new(TimeshiftBuffer::with_config(dir.clone(), 2_000, 600_000).unwrap());
        let feeder = TimeshiftFeeder::start(Arc::clone(&buf), format!("http://127.0.0.1:{port}/live/master.m3u8"), String::new(), String::new(), Vec::new(), None);
        wait_until(|| hits.lock().get("/live/high/index.m3u8").copied().unwrap_or(0) >= 2, 5).await;
        feeder.stop();
        buf.settle().await;

        let h = hits.lock().clone();
        for i in 100..103 {
            assert_eq!(h.get(&format!("/live/high/seg{i}.ts")), None, "seg{i} is older than where live starts: {h:?}");
        }
        for i in 103..106 {
            assert_eq!(h.get(&format!("/live/high/seg{i}.ts")), Some(&1), "seg{i}: {h:?}");
        }
        assert!(h.get("/live/high/index.m3u8").copied().unwrap_or(0) >= 2, "the list is reloaded: {h:?}");
        assert_eq!(h.get("/live/low/index.m3u8"), None, "the best variant is used");
        let segs = buf.segments_now();
        assert!(!segs.is_empty(), "nothing buffered");
        let pkts = packets_of(&segs[0].file);
        assert_eq!((pkts[0].1.pid, pkts[1].1.pid), (0, PMT_PID));
        let (p, pk) = pkts.iter().find(|(_, pk)| pk.pid == VIDEO && pk.pusi).unwrap();
        assert!(pk.rai);
        assert_eq!(pes_pts(p, pk), Some(first_keyframe_pts(&pieces[3..].concat())), "it starts at seg103's first keyframe");
        buf.delete();
        let _ = fs::remove_dir_all(&dir);
    }

    /// P4-07: a finished list is fed whole and ends the buffer; an #EXT-X-DISCONTINUITY starts a
    /// segment marked as one even where the clock runs on.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_finished_hls_list_is_fed_whole_and_its_discontinuity_is_kept() {
        let a = sample_stream(150, Some(12), &AV);
        let b = sample_stream_from(150, Some(12), &AV, 90_000 + 150 * 3_600);
        let pieces: Vec<Vec<u8>> = split_packets(&a, 3).into_iter().chain(split_packets(&b, 3)).collect();
        let mut routes = std::collections::HashMap::new();
        let mut list = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:7\n".to_string();
        for (i, p) in pieces.iter().enumerate() {
            if i == 3 {
                list += "#EXT-X-DISCONTINUITY\n";
            }
            list += &format!("#EXTINF:2.0,\ns{i}.ts\n");
            routes.insert(format!("/vod/s{i}.ts"), ("video/mp2t", p.clone()));
        }
        list += "#EXT-X-ENDLIST\n";
        routes.insert("/vod/list.m3u8".to_string(), (HLS_TYPE, list.into_bytes()));
        let (port, hits) = panel(routes);
        let dir = temp_dir();
        let buf = Arc::new(TimeshiftBuffer::with_config(dir.clone(), 2_000, 600_000).unwrap());
        let _feeder = TimeshiftFeeder::start(Arc::clone(&buf), format!("http://127.0.0.1:{port}/vod/list.m3u8"), String::new(), String::new(), Vec::new(), None);
        wait_until(|| buf.playlist().contains("#EXT-X-ENDLIST"), 5).await;

        let m3u8 = buf.playlist();
        assert!(m3u8.contains("#EXT-X-ENDLIST"), "the buffer ends with the list: {m3u8}");
        assert_eq!(m3u8.matches("#EXT-X-DISCONTINUITY").count(), 1, "{m3u8}");
        let h = hits.lock().clone();
        for i in 0..6 {
            assert_eq!(h.get(&format!("/vod/s{i}.ts")), Some(&1), "s{i}: {h:?}");
        }
        assert_eq!(h.get("/vod/list.m3u8"), Some(&1), "a finished list is not fetched again");
        for s in buf.segments_now() {
            let pkts = packets_of(&s.file);
            assert!(pkts.iter().find(|(_, pk)| pk.pid == VIDEO && pk.pusi).unwrap().1.rai, "seg{} starts at a keyframe", s.index);
        }
        let first = packets_of(&buf.segments_now()[0].file);
        let (p, pk) = first.iter().find(|(_, pk)| pk.pid == VIDEO && pk.pusi).unwrap();
        assert_eq!(pes_pts(p, pk), Some(90_000 + 6 * 3_600), "a finished list starts at its first segment");
        buf.delete();
        let _ = fs::remove_dir_all(&dir);
    }

    /// P4-07: an fMP4 HLS stream ends the buffer with a reason instead of buffering nothing.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_fmp4_hls_stream_fails_with_a_reason() {
        let mut routes = std::collections::HashMap::new();
        routes.insert("/f/index.m3u8".to_string(), (HLS_TYPE, b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:2.0,\nseg1.m4s\n".to_vec()));
        let (port, hits) = panel(routes);
        let dir = temp_dir();
        let buf = Arc::new(TimeshiftBuffer::with_config(dir.clone(), 2_000, 600_000).unwrap());
        let _feeder = TimeshiftFeeder::start(Arc::clone(&buf), format!("http://127.0.0.1:{port}/f/index.m3u8"), String::new(), String::new(), Vec::new(), None);
        wait_until(|| buf.is_closed(), 5).await;
        assert!(buf.failure().is_some_and(|w| w.contains("fMP4")), "{:?}", buf.failure());
        assert!(buf.segments_now().is_empty());
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(hits.lock().get("/f/index.m3u8"), Some(&1), "no retry after a stream that cannot be buffered");
        buf.delete();
        let _ = fs::remove_dir_all(&dir);
    }

    /// P4-09: the budget is free space less the 2 GiB floor, at most MAX_BYTES; too little refuses.
    #[test]
    fn the_disk_budget_leaves_the_floor_free_and_refuses_below_it() {
        let floor = TimeshiftBuffer::FREE_FLOOR_BYTES;
        let min = TimeshiftBuffer::MIN_BUDGET_BYTES;
        let err = TimeshiftBuffer::budget_for_free(floor + min - 1).unwrap_err();
        assert!(err.contains("is free") && err.contains("needs"), "{err}");
        assert!(TimeshiftBuffer::budget_for_free(0).is_err());
        assert_eq!(TimeshiftBuffer::budget_for_free(floor + min), Ok(min));
        assert_eq!(TimeshiftBuffer::budget_for_free(floor + (1 << 30)), Ok(1 << 30));
        assert_eq!(TimeshiftBuffer::budget_for_free(500 << 30), Ok(TimeshiftBuffer::MAX_BYTES));
    }

    fn ts_files_under(dir: &Path) -> usize {
        fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .flat_map(|d| fs::read_dir(d).unwrap().flatten())
            .filter(|e| e.path().extension().is_some_and(|x| x == "ts"))
            .count()
    }

    /// P4-09: over its byte budget the buffer drops its oldest segments and their files; the live
    /// edge still counts them, and counts the segment being written.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_byte_budget_drops_the_oldest_segments_and_the_live_edge_keeps_counting() {
        let data = sample_stream(600, Some(12), &AV);
        let received = (599 - 6) * 40; // from the first keyframe (frame 6) to the last frame, in ms
        let dir_all = temp_dir();
        let all = TimeshiftBuffer::with_config(dir_all.clone(), 2_000, 600_000).unwrap();
        feed_in_pieces(&all, &data).await;
        all.settle().await;
        let edge_open = all.live_edge_ms();
        let listed_open = all.duration_ms();
        all.close().await;
        all.settle().await;
        let full = all.segments_now();
        assert!(full.len() >= 8, "{} segments", full.len());
        assert!(edge_open > listed_open && (received - 40..=received).contains(&edge_open), "open {edge_open} ms, listed {listed_open} ms");
        assert_eq!(all.live_edge_ms(), all.duration_ms());
        assert_eq!(all.total_bytes(), full.iter().map(|s| s.bytes).sum::<u64>());
        assert!(full.iter().all(|s| s.bytes == fs::metadata(&s.file).unwrap().len()));

        let last3 = &full[full.len() - 3..];
        let keep: u64 = last3.iter().map(|s| s.bytes).sum();
        let dir = temp_dir();
        let buf = TimeshiftBuffer::with_limits(dir.clone(), 2_000, 600_000, keep).unwrap();
        feed_in_pieces(&buf, &data).await;
        buf.close().await;
        buf.settle().await;
        let segs = buf.segments_now();
        assert_eq!(segs.iter().map(|s| s.index).collect::<Vec<_>>(), last3.iter().map(|s| s.index).collect::<Vec<_>>());
        assert_eq!(buf.total_bytes(), keep);
        assert_eq!(ts_files_under(&dir), 3, "the dropped segments' files are deleted");
        assert_eq!(buf.live_edge_ms(), all.live_edge_ms(), "dropped segments still count toward the live edge");
        assert!(buf.duration_ms() < buf.live_edge_ms() / 2);
        assert!(buf.playlist().contains(&format!("#EXT-X-MEDIA-SEQUENCE:{}", last3[0].index)), "{}", buf.playlist());
        all.delete();
        buf.delete();
        let _ = fs::remove_dir_all(&dir_all);
        let _ = fs::remove_dir_all(&dir);
    }
}
