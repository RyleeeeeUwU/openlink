//! Video stream, server -> headset.
//!
//! Each encoded frame is split into datagrams of at most [`MAX_DATAGRAM`] bytes:
//!
//! ```text
//! [VIDEO_MAGIC: 4][PROTOCOL_VERSION: u16][frame: u32][index: u16][data_len: u32][fec_percent: u8][block: u8][payload]
//! ```
//!
//! The frame's data is `[info_len: u16][postcard FrameInfo][Annex B bitstream]`, `data_len`
//! bytes, cut into data shards of [`PAYLOAD_LEN`] (the last one shorter), which `index` numbers.
//! They are dealt out in turn to as many blocks as it takes for none to get more than `block`, so
//! a burst of lost datagrams is shared between the blocks instead of using up one block's parity.
//! Each block of `d` gets [`parity_shards`]`(d, fec_percent)` Reed-Solomon parity shards
//! ([`crate::fec`]), which go out after all the data, again one block after the other: the `k`th
//! of block `b` has the index [`PARITY`]` | (k * blocks + b)`. The receiver takes a frame's
//! datagrams in any order. Any `d` of a block's datagrams rebuild it, so the headset only loses a
//! frame when a block loses more than its parity. All integers little-endian.
//!
//! A frame can go out while the encoder is still writing it ([`Packetizer::begin`]). Until its
//! length is known its datagrams say 0 for `data_len`. The last data shard is held back until
//! then, so that it and all the parity do say it, and the receiver sorts the shards into blocks
//! once one of those arrives.
//!
//! Frames are numbered consecutively, so a gap tells the headset a frame was lost. It then
//! drops frames until the next IDR and sends [`crate::HeadsetMessage::VideoLoss`] for every
//! frame it loses or drops meanwhile: the server ignores the requests an IDR already on its
//! way answers, so an IDR lost too is asked for again within a frame.

use crate::{fec, Pose, MAX_DATAGRAM, PROTOCOL_VERSION};
use serde::{Deserialize, Serialize};

pub const VIDEO_MAGIC: [u8; 4] = *b"OLVD";
const HEADER_LEN: usize = 18;
/// Bytes of frame data per datagram.
pub const PAYLOAD_LEN: usize = MAX_DATAGRAM - HEADER_LEN;
/// Data shards per block, at most. Small enough that rebuilding a block is cheap on the headset,
/// large enough that a burst of a few lost datagrams costs a small share of parity.
pub const BLOCK_SHARDS: usize = 48;
/// Most parity the sender adds, in percent of the data.
pub const MAX_FEC_PERCENT: u8 = 100;
/// Set in the index of a parity shard; the other 15 bits number the data or the parity shards.
const PARITY: usize = 0x8000;

/// Parity shards for a block of `data` shards at `percent` parity (at least one when on).
pub fn parity_shards(data: usize, percent: u8) -> usize {
    if percent == 0 || data == 0 {
        0
    } else {
        (data * percent.min(MAX_FEC_PERCENT) as usize).div_ceil(100).max(1)
    }
}

/// The data and parity shard counts of a frame's blocks. Data shard `i` is in block
/// `i % blocks`, so their sizes differ by one at most.
fn blocks(data_len: usize, percent: u8, block: usize) -> Vec<(usize, usize)> {
    let shards = data_len.div_ceil(PAYLOAD_LEN);
    let count = shards.div_ceil(block.max(1));
    (0..count)
        .map(|b| {
            let data = (shards - b).div_ceil(count);
            (data, parity_shards(data, percent))
        })
        .collect()
}

/// Per-frame metadata, at the start of the frame's data.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct FrameInfo {
    /// Independently decodable (IDR, with parameter sets).
    pub idr: bool,
    /// HMD pose the frame was rendered with, in the headset's tracking space. The headset
    /// submits the frame with this pose so its compositor reprojects it to the current one.
    pub render_pose: Pose,
    /// The vsync SteamVR presented the frame for, server clock (`time::monotonic_ns`). SteamVR's
    /// `SecondsFromVsyncToPhotons` counts from here.
    pub present_ns: i64,
    /// How the frame's eyes were squeezed, to be undone on display; `None` if they were not.
    pub foveation: Option<crate::foveation::Foveation>,
}

/// Whether a datagram belongs to the video stream (rather than [`crate::ServerMessage`]).
pub fn is_video(datagram: &[u8]) -> bool {
    datagram.len() >= HEADER_LEN && datagram[..4] == VIDEO_MAGIC
}

/// What a frame's datagrams have in common.
#[derive(Debug, Clone, Copy, Default)]
struct Header {
    frame: u32,
    /// 0 while it is not known.
    data_len: u32,
    fec_percent: u8,
}

impl Header {
    /// Builds a datagram in `out`.
    fn datagram<'a>(&self, out: &'a mut Vec<u8>, index: usize, payload: &[u8]) -> &'a [u8] {
        out.clear();
        out.extend_from_slice(&VIDEO_MAGIC);
        out.extend_from_slice(&PROTOCOL_VERSION.to_le_bytes());
        out.extend_from_slice(&self.frame.to_le_bytes());
        out.extend_from_slice(&(index as u16).to_le_bytes());
        out.extend_from_slice(&self.data_len.to_le_bytes());
        out.push(self.fec_percent);
        out.push(BLOCK_SHARDS as u8);
        out.extend_from_slice(payload);
        out
    }
}

/// Splits frames into datagrams: whole frames with [`Self::packetize`], or, as their bitstream
/// becomes available, with [`Self::begin`], [`Self::write`] and [`Self::finish`].
#[derive(Default)]
pub struct Packetizer {
    next_frame: u32,
    header: Header,
    /// The current frame's data so far.
    data: Vec<u8>,
    /// Data shards of it already sent.
    sent: usize,
    /// Each block's parity shards (kept for their allocations, like `datagram`).
    parity: Vec<Vec<Vec<u8>>>,
    datagram: Vec<u8>,
}

impl Packetizer {
    /// Calls `send` with each datagram of the frame, in sending order, with `fec_percent` parity
    /// (0: none). Returns the frame number.
    pub fn packetize(&mut self, info: &FrameInfo, bitstream: &[u8], fec_percent: u8, mut send: impl FnMut(&[u8])) -> u32 {
        let frame = self.begin(info, fec_percent, Some(bitstream.len()));
        self.write(bitstream, &mut send);
        self.finish(send);
        frame
    }

    /// Starts a frame, dropping one that was not finished (the headset then counts it as lost).
    /// `len` is the length of its bitstream, if that is known already. Returns the frame number.
    pub fn begin(&mut self, info: &FrameInfo, fec_percent: u8, len: Option<usize>) -> u32 {
        let info = postcard::to_allocvec(info).expect("postcard serialisation into Vec");
        self.data.clear();
        self.data.extend_from_slice(&(info.len() as u16).to_le_bytes());
        self.data.extend_from_slice(&info);
        self.sent = 0;
        self.header = Header {
            frame: self.next_frame,
            data_len: len.map_or(0, |len| (self.data.len() + len) as u32),
            fec_percent: fec_percent.min(MAX_FEC_PERCENT),
        };
        self.next_frame = self.next_frame.wrapping_add(1);
        self.header.frame
    }

    /// Adds the next part of the frame's bitstream and calls `send` with the datagrams it
    /// fills, except the last: it may be the frame's last, which has to say the length.
    pub fn write(&mut self, bitstream: &[u8], mut send: impl FnMut(&[u8])) {
        self.data.extend_from_slice(bitstream);
        while (self.sent + 1) * PAYLOAD_LEN < self.data.len() {
            let shard = &self.data[self.sent * PAYLOAD_LEN..(self.sent + 1) * PAYLOAD_LEN];
            send(self.header.datagram(&mut self.datagram, self.sent, shard));
            self.sent += 1;
        }
    }

    /// The bitstream is complete: calls `send` with the rest of its datagrams and the parity.
    pub fn finish(&mut self, mut send: impl FnMut(&[u8])) {
        self.header.data_len = self.data.len() as u32;
        let shards: Vec<&[u8]> = self.data.chunks(PAYLOAD_LEN).collect();
        let layout = blocks(self.data.len(), self.header.fec_percent, BLOCK_SHARDS);
        let most_parity = layout.iter().map(|b| b.1).max().unwrap_or(0);
        assert!(shards.len().max(most_parity * layout.len()) <= PARITY, "frame of {} bytes is too large", self.data.len());
        for (i, shard) in shards.iter().enumerate().skip(self.sent) {
            send(self.header.datagram(&mut self.datagram, i, shard));
        }
        self.sent = shards.len();

        if self.parity.len() < layout.len() {
            self.parity.resize(layout.len(), Vec::new());
        }
        for k in 0..most_parity {
            for (b, &(_, parity)) in layout.iter().enumerate().filter(|(_, l)| k < l.1) {
                // Worked out when a block's first parity datagram is due, so nothing waits for
                // more of it than it needs.
                if k == 0 {
                    let data: Vec<&[u8]> = shards.iter().skip(b).step_by(layout.len()).copied().collect();
                    self.parity[b].resize(parity, Vec::new());
                    fec::encode(&data, PAYLOAD_LEN, &mut self.parity[b]);
                }
                send(self.header.datagram(&mut self.datagram, PARITY | (k * layout.len() + b), &self.parity[b][k]));
            }
        }
    }
}

/// A complete frame, ready for the decoder.
#[derive(Debug, Clone, PartialEq)]
pub struct Frame {
    pub number: u32,
    pub info: FrameInfo,
    pub bitstream: Vec<u8>,
    /// When the last datagram arrived ([`crate::time::monotonic_ns`]).
    pub received_ns: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    /// Nothing complete yet.
    Pending,
    /// The stream needs an IDR (frames were lost, or none has arrived yet); frames are
    /// dropped until one comes. Repeated for every frame lost or dropped meanwhile, with the
    /// newest frame number seen: the headset should pass each to the server, which asks the
    /// encoder again only once that frame is newer than the last IDR it sent. Asking only
    /// every 30 dropped frames froze the picture for a third of a second each time the IDR,
    /// several times a normal frame and so the likeliest to lose a datagram, was lost too.
    Loss { frame: u32 },
}
/// Frames further behind the last one than this are a restarted count, not reordering.
const RESTART_DISTANCE: i32 = 300;

/// Rebuilds frames from datagrams that may arrive lost or reordered (within a frame).
///
/// Only one frame is assembled at a time: datagrams of an older frame are ignored, and the
/// first datagram of a newer one abandons the current frame (counted as a loss).
pub struct Reassembler {
    current: Option<Partial>,
    /// Number of the last frame handed out or abandoned.
    last: Option<u32>,
    /// After a loss, P frames reference something the decoder never saw.
    need_idr: bool,
    pub stats: ReassemblyStats,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReassemblyStats {
    pub frames: u64,
    pub lost_frames: u64,
    /// Complete frames dropped while waiting for an IDR.
    pub dropped_frames: u64,
    /// Data shards of the frames that arrived or were given up, and how many of them were
    /// missing: rebuilt from parity in frames that completed, short of what a block needed in
    /// frames given up. Their ratio is the loss the sender's parity has to cover.
    pub shards: u64,
    pub shards_lost: u64,
    /// Frames that completed only thanks to parity.
    pub recovered_frames: u64,
}

struct Partial {
    number: u32,
    fec_percent: u8,
    block: usize,
    /// 0 until a datagram says it.
    data_len: usize,
    /// The data shards: all of them once the length is known, until then as far as any have
    /// arrived.
    data: Vec<Option<Vec<u8>>>,
    /// How many of them arrived (the rest are rebuilt or missing).
    received: usize,
    /// Empty until the length is known.
    blocks: Vec<BlockState>,
    /// Blocks with all their data (received or rebuilt).
    done: usize,
}

struct BlockState {
    /// Data shards it has.
    data: usize,
    parity: Vec<Option<Vec<u8>>>,
    /// Shards received, of either kind.
    received: usize,
    done: bool,
}

impl Partial {
    fn new(number: u32, fec_percent: u8, block: usize) -> Self {
        Self { number, fec_percent, block, data_len: 0, data: Vec::new(), received: 0, blocks: Vec::new(), done: 0 }
    }

    /// Data shards the frame has. While its length is not known, one more than the last that
    /// arrived, because the frame's last one says the length.
    fn data_shards(&self) -> usize {
        self.data.len() + (self.data_len == 0) as usize
    }

    /// Data shards short of what the unfinished blocks need.
    fn shortfall(&self) -> usize {
        if self.data_len == 0 {
            return self.data_shards() - self.received;
        }
        self.blocks.iter().filter(|b| !b.done).map(|b| b.data.saturating_sub(b.received)).sum()
    }

    /// The length is known: sorts the shards that arrived before it into blocks. False if a
    /// frame of this length does not have all of them.
    fn set_len(&mut self, data_len: usize) -> bool {
        let shards = data_len.div_ceil(PAYLOAD_LEN);
        if self.data.len() > shards {
            return false;
        }
        self.data_len = data_len;
        self.data.resize(shards, None);
        let layout = blocks(data_len, self.fec_percent, self.block);
        let count = layout.len();
        for (b, (data, parity)) in layout.into_iter().enumerate() {
            let received = self.data.iter().skip(b).step_by(count).flatten().count();
            self.done += (received == data) as usize;
            self.blocks.push(BlockState { data, parity: vec![None; parity], received, done: received == data });
        }
        true
    }

    /// Takes a datagram's shard, unless it contradicts what arrived before. Whether that
    /// completes the frame.
    fn add(&mut self, index: usize, data_len: usize, payload: &[u8]) -> bool {
        if data_len > 0 && data_len != self.data_len && (self.data_len > 0 || !self.set_len(data_len)) {
            return false;
        }
        let i = index & !PARITY;
        if self.data_len == 0 {
            // Not the frame's last one, so a full one.
            if payload.len() == PAYLOAD_LEN {
                self.data.resize(self.data.len().max(i + 1), None);
                self.received += self.data[i].is_none() as usize;
                self.data[i] = Some(payload.to_vec());
            }
            return false;
        }
        let count = self.blocks.len();
        let block = &mut self.blocks[i % count];
        let (place, len) = if index & PARITY != 0 {
            (block.parity.get_mut(i / count), PAYLOAD_LEN)
        } else {
            (self.data.get_mut(i), self.data_len.saturating_sub(i * PAYLOAD_LEN).min(PAYLOAD_LEN))
        };
        match place {
            Some(place) if place.is_none() && payload.len() == len && !block.done => *place = Some(payload.to_vec()),
            _ => return false,
        }
        self.received += (index & PARITY == 0) as usize;
        block.received += 1;
        if block.received < block.data {
            return false;
        }
        // Enough for this block: rebuild what it lost.
        let places = (i % count..self.data.len()).step_by(count);
        let mut shards: Vec<_> = places.clone().map(|i| self.data[i].take()).collect();
        shards.append(&mut block.parity);
        let complete = fec::reconstruct(&mut shards, block.data, PAYLOAD_LEN);
        for (i, shard) in places.zip(shards) {
            self.data[i] = shard;
        }
        block.done = complete;
        self.done += complete as usize;
        self.done == count
    }
}

impl Default for Reassembler {
    fn default() -> Self {
        Self { current: None, last: None, need_idr: true, stats: ReassemblyStats::default() }
    }
}

impl Reassembler {
    /// Drops frames until the next IDR (e.g. the decoder could not keep up).
    pub fn require_idr(&mut self) {
        self.need_idr = true;
    }

    /// Forgets the stream so far (a new session): the next IDR starts it again. Keeps stats.
    pub fn restart(&mut self) {
        let stats = self.stats;
        *self = Self { stats, ..Self::default() };
    }

    /// Feeds one datagram. Returns a complete, decodable frame, or what happened instead.
    pub fn push(&mut self, datagram: &[u8]) -> Result<Frame, Event> {
        if !is_video(datagram) || u16::from_le_bytes([datagram[4], datagram[5]]) != PROTOCOL_VERSION {
            return Err(Event::Pending);
        }
        let number = u32::from_le_bytes(datagram[6..10].try_into().unwrap());
        let index = u16::from_le_bytes([datagram[10], datagram[11]]) as usize;
        let data_len = u32::from_le_bytes(datagram[12..16].try_into().unwrap()) as usize;
        let (fec_percent, block) = (datagram[16], datagram[17] as usize);
        if block == 0
            || fec_percent > MAX_FEC_PERCENT
            || block + parity_shards(block, fec_percent) > fec::MAX_SHARDS
            || data_len.div_ceil(PAYLOAD_LEN) > PARITY
            || (index & PARITY != 0 && data_len == 0)
        {
            return Err(Event::Pending);
        }
        // A frame number far behind the last one means the sender restarted its count (new
        // server): start over rather than treat every new frame as stale.
        if self.last.is_some_and(|l| (number.wrapping_sub(l) as i32) < -RESTART_DISTANCE) {
            self.restart();
        }
        // Ignore anything not newer than the last finished frame (wrapping compare): also the
        // parity still arriving for a frame that completed without it.
        if self.last.is_some_and(|l| (number.wrapping_sub(l) as i32) <= 0) {
            return Err(Event::Pending);
        }

        let mut missed = 0u64;
        match &self.current {
            Some(p) if p.number == number => {}
            Some(p) if (number.wrapping_sub(p.number) as i32) < 0 => return Err(Event::Pending),
            current => {
                // A newer frame: the one in progress and any skipped entirely are lost.
                missed = match (current, self.last) {
                    (Some(p), _) => number.wrapping_sub(p.number) as u64,
                    (None, Some(l)) => number.wrapping_sub(l) as u64 - 1,
                    (None, None) => 0,
                };
                if let Some(p) = &self.current {
                    self.stats.shards += p.data_shards() as u64;
                    self.stats.shards_lost += p.shortfall() as u64;
                }
                self.current = Some(Partial::new(number, fec_percent, block));
            }
        }
        let report = missed > 0;
        if missed > 0 {
            self.stats.lost_frames += missed;
            self.need_idr = true;
        }
        let r = self.add(index, data_len, fec_percent, block, &datagram[HEADER_LEN..]);
        if report && r.is_err() {
            return Err(Event::Loss { frame: number });
        }
        r
    }

    fn add(&mut self, index: usize, data_len: usize, fec_percent: u8, block: usize, payload: &[u8]) -> Result<Frame, Event> {
        let p = self.current.as_mut().unwrap();
        if (p.fec_percent, p.block) != (fec_percent, block) || !p.add(index, data_len, payload) {
            return Err(Event::Pending);
        }

        let p = self.current.take().unwrap();
        self.last = Some(p.number);
        let rebuilt = (p.data.len() - p.received) as u64;
        self.stats.shards += p.data.len() as u64;
        self.stats.shards_lost += rebuilt;
        if rebuilt > 0 {
            self.stats.recovered_frames += 1;
        }
        let mut data = Vec::with_capacity(p.data.len() * PAYLOAD_LEN);
        for shard in p.data {
            data.extend_from_slice(&shard.expect("block complete"));
        }
        // The frame's last shard is full length if it was rebuilt.
        data.truncate(p.data_len);
        let parsed = (|| {
            let len = u16::from_le_bytes(data.get(..2)?.try_into().ok()?) as usize;
            let info: FrameInfo = postcard::from_bytes(data.get(2..2 + len)?).ok()?;
            Some((info, 2 + len))
        })();
        let Some((info, start)) = parsed else { return Err(Event::Pending) };
        if self.need_idr && !info.idr {
            self.stats.dropped_frames += 1;
            return Err(Event::Loss { frame: p.number });
        }
        self.need_idr = false;
        self.stats.frames += 1;
        Ok(Frame { number: p.number, info, bitstream: data[start..].to_vec(), received_ns: crate::time::monotonic_ns() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(idr: bool) -> FrameInfo {
        FrameInfo { idr, render_pose: Pose::IDENTITY, present_ns: 5, foveation: None }
    }

    fn packets(p: &mut Packetizer, idr: bool, len: usize) -> Vec<Vec<u8>> {
        packets_fec(p, idr, len, 0)
    }

    fn packets_fec(p: &mut Packetizer, idr: bool, len: usize, fec: u8) -> Vec<Vec<u8>> {
        let bitstream: Vec<u8> = (0..len).map(|i| i as u8).collect();
        let mut out = Vec::new();
        p.packetize(&info(idr), &bitstream, fec, |d| {
            assert!(d.len() <= MAX_DATAGRAM);
            out.push(d.to_vec())
        });
        out
    }

    #[test]
    fn roundtrip_with_reordering() {
        let mut p = Packetizer::default();
        let mut r = Reassembler::default();
        let mut dg = packets(&mut p, true, 100_000);
        dg.reverse();
        let mut got = None;
        for d in &dg {
            if let Ok(f) = r.push(d) {
                got = Some(f);
            }
        }
        let f = got.expect("frame");
        assert_eq!(f.bitstream.len(), 100_000);
        assert_eq!(f.bitstream[1234], (1234 % 256) as u8);
        assert!(f.info.idr);
    }

    #[test]
    fn waits_for_idr_and_reports_loss() {
        let mut p = Packetizer::default();
        let mut r = Reassembler::default();
        // A P frame before any IDR is dropped.
        for d in packets(&mut p, false, 3000) {
            assert!(r.push(&d).is_err());
        }
        let idr = packets(&mut p, true, 3000);
        assert!(idr.iter().map(|d| r.push(d)).any(|x| x.is_ok()));
        // Frame 2 loses a chunk; frame 3 reveals the loss.
        let mut f2 = packets(&mut p, false, 3000);
        f2.remove(1);
        for d in &f2 {
            assert_eq!(r.push(d), Err(Event::Pending));
        }
        let f3 = packets(&mut p, false, 3000);
        let events: Vec<_> = f3.iter().map(|d| r.push(d)).collect();
        assert_eq!(events[0], Err(Event::Loss { frame: 3 }));
        assert_eq!(events.last(), Some(&Err(Event::Loss { frame: 3 })), "dropped: asks again");
        assert!(events.iter().all(|e| e.is_err()), "P frames are dropped until an IDR");
        assert_eq!(r.stats.lost_frames, 1);
        // The P frame before the first IDR, and frame 3.
        assert_eq!(r.stats.dropped_frames, 2);
        // Recovers on the next IDR.
        let f4 = packets(&mut p, true, 3000);
        assert!(f4.iter().map(|d| r.push(d)).any(|x| x.is_ok()));
        assert_eq!(r.stats.frames, 2);
    }

    #[test]
    fn keeps_asking_for_an_idr_while_waiting() {
        // The first IDR never arrives: the headset must not wait silently forever.
        let mut p = Packetizer::default();
        let mut r = Reassembler::default();
        let _lost_idr = packets(&mut p, true, 10);
        let mut requests = 0;
        for _ in 0..100 {
            for d in packets(&mut p, false, 10) {
                if matches!(r.push(&d), Err(Event::Loss { .. })) {
                    requests += 1;
                }
            }
        }
        assert_eq!(requests, 100, "one IDR request per dropped frame");
        assert!(packets(&mut p, true, 10).iter().map(|d| r.push(d)).any(|x| x.is_ok()));
    }

    #[test]
    fn follows_a_restarted_sender() {
        let mut old = Packetizer::default();
        let mut r = Reassembler::default();
        for i in 0..1000 {
            for d in packets(&mut old, i == 0, 10) {
                let _ = r.push(&d);
            }
        }
        // A new server counts from 0 again.
        let mut new = Packetizer::default();
        assert!(packets(&mut new, true, 10).iter().map(|d| r.push(d)).any(|x| x.is_ok()));
    }

    #[test]
    fn whole_frame_gap_is_a_loss() {
        let mut p = Packetizer::default();
        let mut r = Reassembler::default();
        assert!(packets(&mut p, true, 10).iter().map(|d| r.push(d)).any(|x| x.is_ok()));
        let _lost = packets(&mut p, false, 10);
        assert_eq!(r.push(&packets(&mut p, false, 10)[0]), Err(Event::Loss { frame: 2 }));
        assert_eq!(r.stats.lost_frames, 1);
    }

    #[test]
    fn parity_rebuilds_lost_datagrams() {
        let mut p = Packetizer::default();
        let mut r = Reassembler::default();
        // 200 kB: four blocks of 36 or 37 data shards with 10% parity each.
        let mut dg = packets_fec(&mut p, true, 200_000, 10);
        let data_shards = (200_000usize + 2 + 30).div_ceil(PAYLOAD_LEN);
        assert!(dg.len() > data_shards);
        // Lose a burst of 3 and a datagram here and there.
        for i in [2, 3, 4] {
            dg[i].clear();
        }
        for i in (60..dg.len()).step_by(53) {
            dg[i].clear();
        }
        let mut got = None;
        for d in dg.iter().filter(|d| !d.is_empty()) {
            if let Ok(f) = r.push(d) {
                got = Some(f);
            }
        }
        let f = got.expect("frame rebuilt from parity");
        assert_eq!(f.bitstream.len(), 200_000);
        assert!(f.bitstream.iter().enumerate().all(|(i, &b)| b == i as u8));
        assert_eq!(r.stats.recovered_frames, 1);
        assert!(r.stats.shards_lost >= 4, "{:?}", r.stats);
    }

    #[test]
    fn every_datagram_goes_out_once() {
        for (len, fec) in [(10, 0), (3000, 5), (217_000, 5), (217_000, 0), (450_000, 25)] {
            let dg = packets_fec(&mut Packetizer::default(), true, len, fec);
            let mut indexes: Vec<usize> = dg.iter().map(|d| u16::from_le_bytes([d[10], d[11]]) as usize).collect();
            let shards = indexes.iter().filter(|&&i| i & PARITY == 0).count();
            assert!(indexes.iter().take(shards).enumerate().all(|(i, n)| i == *n), "data first, in order");
            let layout = blocks(shards * PAYLOAD_LEN, fec, BLOCK_SHARDS);
            assert_eq!(layout.iter().map(|b| b.0).sum::<usize>(), shards, "{len} bytes, {fec}%");
            assert!(layout.iter().all(|b| b.0 <= BLOCK_SHARDS && b.0 + 1 >= layout[0].0), "{len} bytes, {fec}%");
            let parity: usize = layout.iter().map(|b| b.1).sum();
            assert_eq!(indexes.len(), shards + parity, "{len} bytes, {fec}%");
            assert!(parity * 100 >= shards * fec as usize, "{len} bytes, {fec}%: {parity} for {shards}");
            indexes.sort_unstable();
            indexes.dedup();
            assert_eq!(indexes.len(), dg.len(), "{len} bytes, {fec}%");
        }
    }

    /// A frame sent before its length is known, its bitstream arriving in parts of `part` bytes.
    fn packets_in_parts(p: &mut Packetizer, idr: bool, bitstream: &[u8], part: usize, fec: u8) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        p.begin(&info(idr), fec, None);
        for b in bitstream.chunks(part) {
            p.write(b, |d| out.push(d.to_vec()));
        }
        p.finish(|d| out.push(d.to_vec()));
        assert!(out.iter().all(|d| d.len() <= MAX_DATAGRAM));
        out
    }

    fn noise(len: usize) -> Vec<u8> {
        (0..len as u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8).collect()
    }

    #[test]
    fn frames_can_go_out_before_their_length_is_known() {
        let (mut p, mut r) = (Packetizer::default(), Reassembler::default());
        let overhead = 2 + postcard::to_allocvec(&info(true)).unwrap().len();
        // Also lengths at which the last datagram is exactly full, or holds a single byte.
        let full = 20 * PAYLOAD_LEN - overhead;
        for len in [0, 1, 900, PAYLOAD_LEN - overhead, full - 1, full, full + 1, 217_000, 1_100_000] {
            for (part, fec) in [(1000, 0), (17_000, 10), (usize::MAX, 10), (PAYLOAD_LEN, 25)] {
                let bitstream = noise(len);
                let dg = packets_in_parts(&mut p, true, &bitstream, part, fec);
                // Whatever has to be waited for says the length.
                let data = dg.iter().filter(|d| d[11] & 0x80 == 0).count();
                assert!(dg[data - 1..].iter().all(|d| d[12..16] != [0; 4]), "{len} bytes in parts of {part}");
                let out: Vec<_> = dg.iter().map(|d| r.push(d)).collect();
                let at = out.iter().position(|x| x.is_ok()).expect("frame");
                assert_eq!(at, data - 1, "complete with the last of the data");
                assert_eq!(out[at].as_ref().unwrap().bitstream, bitstream);
                // And whatever the order.
                let mut dg = packets_in_parts(&mut p, true, &bitstream, part, fec);
                dg.reverse();
                let got = dg.iter().find_map(|d| r.push(d).ok()).expect("frame");
                assert_eq!(got.bitstream, bitstream);
            }
        }
        assert_eq!((r.stats.lost_frames, r.stats.dropped_frames), (0, 0));
    }

    #[test]
    fn frames_of_unknown_length_survive_a_burst_anywhere() {
        let (mut p, mut r) = (Packetizer::default(), Reassembler::default());
        let bitstream = noise(217_000);
        assert!(packets_fec(&mut p, true, 217_000, 10).iter().map(|d| r.push(d)).any(|x| x.is_ok()));
        let count = packets_in_parts(&mut p, true, &bitstream, 9000, 10).len();
        r.restart();
        for start in 0..=count - 12 {
            // The burst can take the only data shard that says the length.
            let dg = packets_in_parts(&mut p, true, &bitstream, 9000, 10);
            let got: Vec<_> = dg[..start].iter().chain(&dg[start + 12..]).filter_map(|d| r.push(d).ok()).collect();
            assert_eq!(got.len(), 1, "burst at {start} of {count}");
            assert_eq!(got[0].bitstream, bitstream, "burst at {start} of {count}");
        }
        assert_eq!(r.stats.lost_frames, 0);
    }

    #[test]
    fn a_frame_is_as_well_protected_without_its_length() {
        // If the blocks were chosen before the length is known, a small frame could end up in too
        // many: 53 kB in four blocks with two parity shards each lost one frame in 130 at 2% loss.
        for len in [10, 900, 53_000, 217_000, 1_100_000] {
            let mut whole = Vec::new();
            Packetizer::default().packetize(&info(true), &noise(len), 16, |d| whole.push(d.to_vec()));
            let mut parts = packets_in_parts(&mut Packetizer::default(), true, &noise(len), 9000, 16);
            for d in parts.iter_mut().filter(|d| d[12..16] == [0; 4]) {
                d[12..16].copy_from_slice(&whole[0][12..16]);
            }
            assert!(parts == whole, "{len} bytes: the same datagrams but for the length");
        }
    }

    #[test]
    fn an_unfinished_frame_is_a_loss() {
        let (mut p, mut r) = (Packetizer::default(), Reassembler::default());
        assert!(packets(&mut p, true, 10).iter().map(|d| r.push(d)).any(|x| x.is_ok()));
        // The encode failed half way: the rest never comes.
        p.begin(&info(false), 10, None);
        p.write(&noise(50_000), |d| assert_eq!(r.push(d), Err(Event::Pending)));
        let next = packets(&mut p, true, 3000);
        assert_eq!(r.push(&next[0]), Err(Event::Loss { frame: 2 }));
        assert!(next[1..].iter().map(|d| r.push(d)).any(|x| x.is_ok()));
        assert_eq!(r.stats.lost_frames, 1);
        assert_eq!(r.stats.shards_lost, 1, "all that was sent arrived: {:?}", r.stats);
    }

    #[test]
    fn nonsense_does_not_panic() {
        // Headers whose fields contradict each other or the datagrams before them.
        let mut x = 1u64;
        let mut random = move |n: usize| {
            x = x.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            (x >> 33) as usize % n
        };
        let (mut p, mut r) = (Packetizer::default(), Reassembler::default());
        for i in 0..3000 {
            let len = random(40_000);
            let mut dg = match i % 2 {
                0 => packets_fec(&mut p, true, len, random(40) as u8),
                _ => packets_in_parts(&mut p, true, &noise(len), 5000, random(40) as u8),
            };
            for _ in 0..random(6) {
                let (d, at) = (random(dg.len()), 10 + random(8));
                dg[d][at] = random(256) as u8;
                let cut = HEADER_LEN + random(dg[d].len() - HEADER_LEN + 1);
                if random(3) == 0 {
                    dg[d].truncate(cut);
                }
            }
            for d in &dg {
                let _ = r.push(d);
            }
        }
        // And the next intact frame arrives.
        assert!(packets_fec(&mut p, true, 50_000, 10).iter().map(|d| r.push(d)).any(|x| x.is_ok()));
    }

    #[test]
    fn parity_rebuilds_a_burst_anywhere() {
        // A Quest 3 frame at 160 Mbit/s and 90 Hz, losing 12 datagrams in a row: sent block by
        // block, 10% parity (5 for 48) rebuilt at most 5 of them.
        let mut p = Packetizer::default();
        let mut r = Reassembler::default();
        assert!(packets_fec(&mut p, true, 10, 10).iter().map(|d| r.push(d)).any(|x| x.is_ok()));
        let count = packets_fec(&mut Packetizer::default(), false, 217_000, 10).len();
        for start in 0..=count - 12 {
            let dg = packets_fec(&mut p, false, 217_000, 10);
            let kept = dg[..start].iter().chain(&dg[start + 12..]);
            assert_eq!(kept.map(|d| r.push(d)).filter(Result::is_ok).count(), 1, "burst at {start} of {count}");
        }
    }

    #[test]
    fn too_much_loss_is_still_a_loss() {
        let mut p = Packetizer::default();
        let mut r = Reassembler::default();
        assert!(packets_fec(&mut p, true, 5000, 10).iter().map(|d| r.push(d)).any(|x| x.is_ok()));
        // 4 data shards + 1 parity: losing 2 is beyond repair.
        let mut f2 = packets_fec(&mut p, false, 5000, 10);
        f2.drain(0..2);
        assert!(f2.iter().all(|d| r.push(d).is_err()));
        let f3 = packets_fec(&mut p, false, 5000, 10);
        assert_eq!(r.push(&f3[0]), Err(Event::Loss { frame: 2 }));
        assert_eq!(r.stats.lost_frames, 1);
        assert_eq!(r.stats.shards_lost, 1, "one shard short of decoding: {:?}", r.stats);
    }

    #[test]
    fn completes_before_the_parity_arrives() {
        let mut p = Packetizer::default();
        let mut r = Reassembler::default();
        // 3 data shards and 2 parity, in that order: the frame is out with the last data one.
        let dg = packets_fec(&mut p, true, 3000, 50);
        assert_eq!(dg.len(), 5);
        let results: Vec<bool> = dg.iter().map(|d| r.push(d).is_ok()).collect();
        assert_eq!(results, [false, false, true, false, false]);
        assert_eq!(r.stats.recovered_frames, 0);
    }
}
