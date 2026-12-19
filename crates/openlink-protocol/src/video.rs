//! Video stream, server -> headset.
//!
//! Each encoded frame is split into datagrams of at most [`MAX_DATAGRAM`] bytes:
//!
//! ```text
//! [VIDEO_MAGIC: 4][PROTOCOL_VERSION: u16][frame: u32][index: u16][data_len: u32][fec_percent: u8][block: u8][payload]
//! ```
//!
//! The frame's data is `[info_len: u16][postcard FrameInfo][Annex B bitstream]`, `data_len`
//! bytes, cut into data shards of [`PAYLOAD_LEN`] (the last one shorter). The shards are
//! grouped into blocks of `block` data shards (the last block may have fewer), and each block
//! of `d` gets [`parity_shards`]`(d, fec_percent)` Reed-Solomon parity shards ([`crate::fec`]).
//! `index` numbers the datagrams block by block, each block's data then its parity, but they go
//! out interleaved ([`send_order`]): all blocks' data first, then all parity, so a burst of
//! lost datagrams is shared between the blocks instead of using up one block's parity. The
//! receiver takes a frame's datagrams in any order. Any `d` of a block's datagrams rebuild it, so the headset only loses a
//! frame when a block loses more than its parity. All integers little-endian.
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
/// Data shards per block. Small enough that rebuilding a block is cheap on the headset, large
/// enough that a burst of a few lost datagrams costs a small share of parity.
pub const BLOCK_SHARDS: usize = 48;
/// Most parity the sender adds, in percent of the data.
pub const MAX_FEC_PERCENT: u8 = 100;

/// Parity shards for a block of `data` shards at `percent` parity (at least one when on).
pub fn parity_shards(data: usize, percent: u8) -> usize {
    if percent == 0 || data == 0 {
        0
    } else {
        (data * percent.min(MAX_FEC_PERCENT) as usize).div_ceil(100).max(1)
    }
}

/// A frame's blocks: index of its first datagram, of its first data shard, its data and
/// parity shard counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Block {
    first: usize,
    first_data: usize,
    data: usize,
    parity: usize,
}

fn blocks(data_len: usize, percent: u8, block: usize) -> Vec<Block> {
    let shards = data_len.div_ceil(PAYLOAD_LEN);
    let block = block.max(1);
    let mut out = Vec::with_capacity(shards.div_ceil(block));
    let (mut first, mut first_data) = (0, 0);
    while first_data < shards {
        let data = block.min(shards - first_data);
        let parity = parity_shards(data, percent);
        out.push(Block { first, first_data, data, parity });
        first += data + parity;
        first_data += data;
    }
    out
}

/// The order a frame's datagrams go out in, as (block, shard within it): the data of all blocks,
/// then their parity, each block's shards spread evenly over its part (a short last block's
/// too, which has the least parity to lose).
fn send_order(layout: &[Block]) -> Vec<(usize, usize)> {
    let mut order = Vec::new();
    for parity in [false, true] {
        let from = order.len();
        for (i, b) in layout.iter().enumerate() {
            let (first, count) = if parity { (b.data, b.parity) } else { (0, b.data) };
            // Where in the part shard k belongs, as a fraction in 1/2^20.
            order.extend((0..count).map(|k| (((2 * k + 1) << 20) / (2 * count), i, first + k)));
        }
        order[from..].sort_unstable();
    }
    order.into_iter().map(|(_, block, shard)| (block, shard)).collect()
}

/// Per-frame metadata, carried in chunk 0.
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

/// Splits frames into datagrams.
#[derive(Default)]
pub struct Packetizer {
    next_frame: u32,
    /// Every block's parity shards, one block after the other (kept for their allocations).
    parity: Vec<Vec<u8>>,
}

impl Packetizer {
    /// Calls `send` with each datagram of the frame, in sending order, with `fec_percent` parity
    /// (0: none). Returns the frame number.
    pub fn packetize(&mut self, info: &FrameInfo, bitstream: &[u8], fec_percent: u8, mut send: impl FnMut(&[u8])) -> u32 {
        let frame = self.next_frame;
        self.next_frame = self.next_frame.wrapping_add(1);
        let fec_percent = fec_percent.min(MAX_FEC_PERCENT);

        let info = postcard::to_allocvec(info).expect("postcard serialisation into Vec");
        let mut data = Vec::with_capacity(2 + info.len() + bitstream.len());
        data.extend_from_slice(&(info.len() as u16).to_le_bytes());
        data.extend_from_slice(&info);
        data.extend_from_slice(bitstream);

        let layout = blocks(data.len(), fec_percent, BLOCK_SHARDS);
        let datagrams = layout.last().map_or(0, |b| b.first + b.data + b.parity);
        assert!(datagrams <= u16::MAX as usize + 1, "frame of {} bytes is too large", bitstream.len());
        let shards: Vec<&[u8]> = data.chunks(PAYLOAD_LEN).collect();
        let mut dgram = Vec::with_capacity(MAX_DATAGRAM);
        let mut emit = |index: usize, payload: &[u8]| {
            dgram.clear();
            dgram.extend_from_slice(&VIDEO_MAGIC);
            dgram.extend_from_slice(&PROTOCOL_VERSION.to_le_bytes());
            dgram.extend_from_slice(&frame.to_le_bytes());
            dgram.extend_from_slice(&(index as u16).to_le_bytes());
            dgram.extend_from_slice(&(data.len() as u32).to_le_bytes());
            dgram.push(fec_percent);
            dgram.push(BLOCK_SHARDS as u8);
            dgram.extend_from_slice(payload);
            send(&dgram);
        };
        // Where each block's parity starts in `self.parity`. Worked out when its first parity
        // datagram is due, so the data does not wait for it.
        let parity_at: Vec<usize> = layout
            .iter()
            .scan(0, |next, b| Some(std::mem::replace(next, *next + b.parity)))
            .collect();
        let parity_len = layout.iter().map(|b| b.parity).sum();
        if self.parity.len() < parity_len {
            self.parity.resize(parity_len, Vec::new());
        }
        for (i, shard) in send_order(&layout) {
            let b = &layout[i];
            let Some(k) = shard.checked_sub(b.data) else {
                emit(b.first + shard, shards[b.first_data + shard]);
                continue;
            };
            let parity = &mut self.parity[parity_at[i]..parity_at[i] + b.parity];
            if k == 0 {
                fec::encode(&shards[b.first_data..b.first_data + b.data], PAYLOAD_LEN, parity);
            }
            emit(b.first + shard, &parity[k]);
        }
        frame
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
    data_len: usize,
    fec_percent: u8,
    block: usize,
    blocks: Vec<BlockState>,
    /// Blocks with all their data (received or rebuilt).
    done: usize,
}

struct BlockState {
    layout: Block,
    shards: Vec<Option<Vec<u8>>>,
    received: usize,
    /// Data shards received (the rest are rebuilt or missing).
    data_received: usize,
    done: bool,
}

impl Partial {
    fn new(number: u32, data_len: usize, fec_percent: u8, block: usize) -> Self {
        let blocks = blocks(data_len, fec_percent, block)
            .into_iter()
            .map(|b| BlockState { layout: b, shards: vec![None; b.data + b.parity], received: 0, data_received: 0, done: false })
            .collect();
        Self { number, data_len, fec_percent, block, blocks, done: 0 }
    }

    fn data_shards(&self) -> u64 {
        self.blocks.iter().map(|b| b.layout.data as u64).sum()
    }

    /// Data shards short of what the unfinished blocks need.
    fn shortfall(&self) -> u64 {
        self.blocks.iter().filter(|b| !b.done).map(|b| b.layout.data.saturating_sub(b.received) as u64).sum()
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
        if data_len == 0 || block == 0 || fec_percent > MAX_FEC_PERCENT {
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
                    self.stats.shards += p.data_shards();
                    self.stats.shards_lost += p.shortfall();
                }
                self.current = Some(Partial::new(number, data_len, fec_percent, block));
            }
        }
        let report = missed > 0;
        if missed > 0 {
            self.stats.lost_frames += missed;
            self.need_idr = true;
        }
        let r = self.add(index, data_len, fec_percent, block, datagram);
        if report && r.is_err() {
            return Err(Event::Loss { frame: number });
        }
        r
    }

    fn add(&mut self, index: usize, data_len: usize, fec_percent: u8, block: usize, datagram: &[u8]) -> Result<Frame, Event> {
        let p = self.current.as_mut().unwrap();
        if (p.data_len, p.fec_percent, p.block) != (data_len, fec_percent, block) {
            return Err(Event::Pending);
        }
        let Some(b) = p.blocks.iter_mut().find(|b| (b.layout.first..b.layout.first + b.layout.data + b.layout.parity).contains(&index))
        else {
            return Err(Event::Pending);
        };
        let local = index - b.layout.first;
        let payload = &datagram[HEADER_LEN..];
        if b.done || b.shards[local].is_some() || payload.len() > PAYLOAD_LEN {
            return Err(Event::Pending);
        }
        b.shards[local] = Some(payload.to_vec());
        b.received += 1;
        if local < b.layout.data {
            b.data_received += 1;
        }
        if b.received < b.layout.data {
            return Err(Event::Pending);
        }
        // Enough for this block: rebuild what it lost.
        if b.data_received < b.layout.data && !fec::reconstruct(&mut b.shards, b.layout.data, PAYLOAD_LEN) {
            return Err(Event::Pending);
        }
        b.done = true;
        p.done += 1;
        if p.done < p.blocks.len() {
            return Err(Event::Pending);
        }

        let p = self.current.take().unwrap();
        self.last = Some(p.number);
        let rebuilt: u64 = p.blocks.iter().map(|b| (b.layout.data - b.data_received) as u64).sum();
        self.stats.shards += p.data_shards();
        self.stats.shards_lost += rebuilt;
        if rebuilt > 0 {
            self.stats.recovered_frames += 1;
        }
        let mut data = Vec::with_capacity(p.data_len);
        for b in p.blocks {
            for shard in b.shards.into_iter().take(b.layout.data) {
                // Rebuilt shards are full length; the frame's last one is cut below.
                data.extend_from_slice(&shard.expect("block complete"));
            }
        }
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
        // 200 kB: five blocks (48, 48, 48, 4 data shards...) with 10% parity each.
        let mut dg = packets_fec(&mut p, true, 200_000, 10);
        let data_shards = (200_000usize + 2 + 30).div_ceil(PAYLOAD_LEN);
        assert!(dg.len() > data_shards);
        // Lose a burst of 3 in the first block and one datagram in every other block.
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
            let mut indexes: Vec<u16> = dg.iter().map(|d| u16::from_le_bytes([d[10], d[11]])).collect();
            indexes.sort_unstable();
            assert!(indexes.iter().enumerate().all(|(i, n)| i == *n as usize), "{len} bytes, {fec}%");
        }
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
