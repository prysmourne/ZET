//! H.264 non-interleaved mode (RFC 6184) and single-stream HEVC (RFC 7798).
//! A gap may hold later packets for one video frame at 60 Hz. Only complete
//! access units reach the native decoder. Reference loss requires a random-access picture.
pub(crate) mod udp;

use super::payload::hevc_kind;
use crate::video_codec::VideoCodec;
use crate::video_repair::Decoder;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use webrtc::data_channel::data_channel_message::DataChannelMessage;
use webrtc::rtp::packet::Packet;

pub(super) const REORDER: Duration = Duration::from_millis(16);
// Without a timely retransmission or parity, wait only out ordinary reordering.
const LATE_REORDER: Duration = Duration::from_millis(4);
const REORDER_PACKETS: usize = 128;
// Coalesce packets from a short reorder burst, leaving the rest of the
// 16 ms deadline for one feedback/repair trip. In-order media never waits.
const NACK_DELAY: Duration = Duration::from_millis(1);
// A single damaged or unterminated access unit must not grow without bound.
const MAX_AU: usize = crate::z1::MAX_AU;

pub(super) trait Output {
    fn video_full(&self) -> bool;
    fn unit(
        &mut self,
        bytes: &mut Vec<u8>,
        timestamp: u32,
        assembly: Duration,
        is_picture: bool,
        random_access: bool,
    );
    fn loss(&mut self, packets: u16);
    fn recover(&mut self);
    fn nack(&mut self, missing: &[u16]);
    fn filled_after_nack(&mut self);
    fn fec_recovered(&mut self);
    fn fec_confirmed(&mut self, packets: u16);
}

struct QueuedPacket {
    at: Instant,
    expires: Instant,
    packet: Packet,
}

struct Confirmation {
    seq: u16,
    timestamp: u32,
    expires: Instant,
}

#[derive(Default)]
pub(super) struct Receiver {
    next: Option<u16>,
    stream: Option<(u32, u8)>,
    pending: HashMap<u16, QueuedPacket>,
    expires: Option<Instant>,
    repair_at: Option<Instant>,
    pub(super) tail_id: Option<u8>,
    tail_at: Option<Instant>,
    requested: HashSet<u16>,
    unit: Unit,
    repair: Option<Decoder>,
    confirmations: VecDeque<Confirmation>,
    // The round trip exceeds the reorder window, so a NACK cannot fill a gap in time.
    late_nack: bool,
    // Until the first unit ends, keep its consumed packets. An earlier packet
    // of that unit may still arrive and lead the assembly.
    started: bool,
    warmup: Vec<QueuedPacket>,
}

impl Receiver {
    pub fn new(codec: VideoCodec) -> Self {
        Self {
            unit: Unit {
                codec,
                ..Unit::default()
            },
            ..Self::default()
        }
    }

    pub(super) async fn read_with_repair<T>(
        &mut self,
        read: impl Future<Output = T>,
        parity: &mut mpsc::Receiver<DataChannelMessage>,
        enabled: &AtomicBool,
        output: &mut impl Output,
    ) -> T {
        // TrackRemote::read is not cancellation-safe. Pin one read across
        // timers and parity, also when both streams are continuously ready.
        tokio::pin!(read);
        let active = enabled.load(Ordering::Acquire);
        if active
            && self.next.is_some()
            && let Ok(msg) = parity.try_recv()
        {
            self.set_repair_enabled(true);
            self.repair(&msg.data, Instant::now(), output);
        }
        loop {
            self.set_repair_enabled(enabled.load(Ordering::Acquire));
            let deadline = self.deadline();
            if deadline.is_some_and(|at| Instant::now() >= at) {
                self.tick(Instant::now(), output);
                continue;
            }
            tokio::select! {
                biased;
                _ = async { if let Some(at) = deadline { tokio::time::sleep_until(at.into()).await; } }, if deadline.is_some() => self.tick(Instant::now(), output),
                p = &mut read => return p,
                Some(msg) = parity.recv(), if self.next.is_some() => {
                    // The unordered repair channel can overtake mode changes.
                    enabled.store(true, Ordering::Release);
                    self.set_repair_enabled(true);
                    self.repair(&msg.data, Instant::now(), output);
                }
            }
        }
    }

    pub fn set_repair_enabled(&mut self, enabled: bool) {
        if enabled {
            self.repair.get_or_insert_with(|| Decoder::new(self.stream));
        } else {
            self.repair = None;
        }
    }

    pub fn set_rtt(&mut self, rtt: Option<Duration>) {
        self.late_nack = rtt.is_some_and(|rtt| rtt > REORDER);
        if self.late_nack {
            self.tail_at = None;
            self.repair_at = None;
        }
    }

    pub fn repair(&mut self, message: &[u8], at: Instant, output: &mut impl Output) {
        self.expire_overdue(at, output);
        if let (Some(repair), Some(next)) = (&mut self.repair, self.next)
            && let Some(packet) = repair.parity(message, next, at, REORDER)
        {
            let seq = packet.header.sequence_number;
            self.recovered(packet, at, output);
            self.repair_pending(seq, at, output);
        }
    }

    pub fn deadline(&self) -> Option<Instant> {
        [
            self.expires,
            self.repair_at,
            self.tail_at,
            self.confirmations.front().map(|p| p.expires),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    pub fn tick(&mut self, now: Instant, output: &mut impl Output) {
        self.confirm_due(now, output);
        if self.tail_at.is_some_and(|at| now >= at) {
            self.tail_at = None;
            if let Some(seq) = self.next
                && self.pending.is_empty()
                && self.requested.insert(seq)
            {
                output.nack(&[seq]);
            }
        }
        if self.expires.is_some_and(|end| now >= end) {
            self.expire(output);
        } else if self.repair_at.is_some_and(|at| now >= at) {
            self.repair_at = None;
            let next = self.next.unwrap();
            let furthest = self
                .pending
                .keys()
                .map(|seq| seq.wrapping_sub(next))
                .max()
                .unwrap();
            // A large sequence jump represents an outage. Let the IDR path
            // recover it without requesting an unbounded retransmission burst.
            if furthest <= REORDER_PACKETS as u16 {
                let missing: Vec<_> = (0..furthest)
                    .map(|i| next.wrapping_add(i))
                    .filter(|seq| !self.pending.contains_key(seq) && self.requested.insert(*seq))
                    .collect();
                if !missing.is_empty() {
                    output.nack(&missing);
                }
            }
        }
    }

    pub fn push(&mut self, packet: Packet, at: Instant, output: &mut impl Output) {
        self.expire_overdue(at, output);
        self.align_first_fragment(&packet);
        let seq = packet.header.sequence_number;
        // A direct RTP packet (including a retransmission) can lose its race
        // against parity while still arriving before the actual deadline.
        if !self.confirmations.is_empty()
            && self.next.is_some_and(|next| {
                seq.wrapping_sub(next) > i16::MAX as u16 || self.pending.contains_key(&seq)
            })
            && let Some(pos) = self
                .confirmations
                .iter()
                .position(|p| p.seq == seq && p.timestamp == packet.header.timestamp)
        {
            self.confirmations.remove(pos);
        }
        if let Some(repair) = &mut self.repair
            && self
                .next
                .is_none_or(|next| usize::from(seq.wrapping_sub(next)) < REORDER_PACKETS)
        {
            repair.remember(&packet, at);
        }
        self.insert(packet, at, output);
        self.repair_pending(seq, at, output);
    }

    fn repair_pending(&mut self, mut seq: u16, at: Instant, output: &mut impl Output) {
        while let (Some(repair), Some(next)) = (&mut self.repair, self.next)
            && let Some(packet) = repair.after_media(seq, next, at, REORDER)
        {
            seq = packet.header.sequence_number;
            self.recovered(packet, at, output);
        }
    }

    fn recovered(&mut self, packet: Packet, at: Instant, output: &mut impl Output) {
        self.align_first_fragment(&packet);
        let seq = packet.header.sequence_number;
        self.repair.as_mut().unwrap().remember(&packet, at);
        // FEC and a retransmission can race. Count only the first usable
        // arrival, and distinguish an XOR recovery from a NACK response.
        if !self.pending.contains_key(&seq) {
            self.requested.remove(&seq);
            if self.confirmations.len() < REORDER_PACKETS * 2 {
                // Respect an already-open gap's deadline. When parity arrives
                // before any visible gap, allow a full window before reporting
                // the recovery as evidence that the network needs protection.
                let gap_deadline = self.expires.filter(|_| self.next == Some(seq));
                let expires = gap_deadline.unwrap_or(at + REORDER);
                let pos = self.confirmations.partition_point(|p| p.expires <= expires);
                self.confirmations.insert(
                    pos,
                    Confirmation {
                        seq,
                        timestamp: packet.header.timestamp,
                        expires,
                    },
                );
            }
            output.fec_recovered();
            self.insert(packet, at, output);
        }
    }

    fn expire_overdue(&mut self, at: Instant, output: &mut impl Output) {
        self.confirm_due(at, output);
        // Datagram and timer can wake in the same scheduler turn.
        while self.expires.is_some_and(|end| at >= end) {
            self.expire(output);
        }
    }

    fn confirm_due(&mut self, at: Instant, output: &mut impl Output) {
        let mut count = 0;
        while self.confirmations.front().is_some_and(|p| p.expires <= at) {
            self.confirmations.pop_front();
            count += 1;
        }
        if count != 0 {
            output.fec_confirmed(count);
        }
    }

    fn align_first_fragment(&mut self, packet: &Packet) {
        let seq = packet.header.sequence_number;
        if self.stream.is_some()
            || self
                .next
                .is_some_and(|next| next.wrapping_sub(seq) >= REORDER_PACKETS as u16)
        {
            return;
        }
        // A continuation proves startup was reordered. Keep the queue open for
        // the in-band SPS (or VPS in HEVC) that Zet sends ahead of the first
        // picture, even if the whole fragmented slice is already here.
        let payload = packet.payload.as_ref();
        let wait = match (self.next.is_some(), self.unit.codec) {
            (false, VideoCodec::H264) => matches!(payload, [header, flags, ..]
                if header & 0x9f == 28 && flags & 0xa0 == 0),
            (false, VideoCodec::H265) => {
                hevc_kind(payload) == Some(49)
                    && matches!(payload, [_, _, flags, _, ..] if flags & 0x80 == 0)
            }
            (true, VideoCodec::H264) => {
                !matches!(payload, [header, ..] if header & 0x9f == 7)
                    && !matches!(payload, [header, 0x87, ..] if header & 0x9f == 28)
                    && !matches!(payload, [header, _, _, first, ..] if header & 0x9f == 24 && first & 0x9f == 7)
            }
            (true, VideoCodec::H265) => {
                !matches!(hevc_kind(payload), Some(32))
                    && !(hevc_kind(payload) == Some(49) && payload.get(2) == Some(&0xa0))
                    && !(hevc_kind(payload) == Some(48)
                        && payload.get(4..).and_then(hevc_kind) == Some(32))
            }
        };
        self.next = Some(if wait { seq.wrapping_sub(1) } else { seq });
    }

    fn reorder_window(&self) -> Duration {
        if self.stream.is_some() && self.late_nack && self.repair.is_none() {
            LATE_REORDER
        } else {
            REORDER
        }
    }

    fn insert(&mut self, packet: Packet, at: Instant, output: &mut impl Output) {
        let seq = packet.header.sequence_number;
        if !self.started
            && let Some(first) = self.warmup.first()
            && first.packet.header.timestamp == packet.header.timestamp
            && at < first.expires
            && (1..=REORDER_PACKETS as u16)
                .contains(&first.packet.header.sequence_number.wrapping_sub(seq))
        {
            // Nothing has been delivered yet. Replay the unit from this packet.
            for kept in self.warmup.drain(..) {
                self.pending
                    .insert(kept.packet.header.sequence_number, kept);
            }
            // Rewinding can reveal a missing packet before the retained prefix.
            // drain() cancels this timer immediately if the prefix is contiguous.
            if !self.late_nack {
                self.repair_at.get_or_insert(at + NACK_DELAY);
            }
            self.unit = Unit {
                codec: self.unit.codec,
                ..Unit::default()
            };
            self.next = Some(seq);
        }
        let next = *self.next.get_or_insert(seq);
        let distance = seq.wrapping_sub(next);
        if distance == 0 {
            self.consume(packet, at, output);
            if !self.pending.is_empty() {
                self.drain(output);
            }
        } else if distance <= i16::MAX as u16 {
            if self.pending.is_empty() {
                // A speculative request may have raced the sender's cache.
                // Keep one normal retry when a later packet proves the gap.
                self.tail_at = None;
                self.requested.remove(&next);
            }
            let expires = at + self.reorder_window();
            if let std::collections::hash_map::Entry::Vacant(entry) = self.pending.entry(seq) {
                entry.insert(QueuedPacket {
                    at,
                    expires,
                    packet,
                });
                self.expires = Some(self.expires.map_or(expires, |old| old.min(expires)));
                // Parity and reordered originals can still arrive without a round trip.
                if !self.late_nack {
                    self.repair_at.get_or_insert(at + NACK_DELAY);
                }
            }
            if self.pending.len() >= REORDER_PACKETS {
                self.expire(output);
            }
        }
    }

    pub fn expire(&mut self, output: &mut impl Output) {
        let next = self.next.expect("only an active gap can expire");
        let Some(seq) = self
            .pending
            .keys()
            .min_by_key(|&&v| v.wrapping_sub(next))
            .copied()
        else {
            return;
        };
        // A late join has no confirmed sequence baseline yet.
        if self.stream.is_some() {
            output.loss(seq.wrapping_sub(next));
        }
        self.started = true;
        self.warmup.clear();
        self.unit.lost();
        output.recover();
        self.requested
            .retain(|v| v.wrapping_sub(seq) <= i16::MAX as u16);
        self.next = Some(seq);
        self.drain(output);
    }

    fn drain(&mut self, output: &mut impl Output) {
        while let Some(kept) = self.pending.remove(&self.next.unwrap()) {
            self.consume(kept.packet, kept.at, output);
        }
        self.expires = self.pending.values().map(|kept| kept.expires).min();
        if self.expires.is_none() {
            self.repair_at = None;
            self.requested.clear();
        }
    }

    fn consume(&mut self, packet: Packet, at: Instant, output: &mut impl Output) {
        let seq = packet.header.sequence_number;
        // Keep the admitted RTP stream identity across changes of protection.
        // The very first protected frame on an idle desktop may lose its
        // only primary. Its parity intentionally carries no SSRC or PT.
        self.stream = Some((packet.header.ssrc, packet.header.payload_type));
        if !self.requested.is_empty() && self.requested.remove(&seq) {
            output.filled_after_nack();
        }
        self.next = Some(seq.wrapping_add(1));
        // Request a missing marker even if the desktop goes idle. Never
        // declare a loss on a hint alone. Ordinary gap expiry still owns it.
        self.tail_at = (!self.late_nack
            && !packet.header.marker
            && self
                .tail_id
                .and_then(|id| packet.header.get_extension(id))
                .as_deref()
                == Some(&[1][..]))
        .then_some(at + NACK_DELAY * 2);
        if !self.started {
            self.warmup.push(QueuedPacket {
                at,
                expires: at + self.reorder_window(),
                packet: packet.clone(),
            });
            if packet.header.marker || self.warmup.len() >= REORDER_PACKETS {
                self.started = true;
                self.warmup = Vec::new();
            }
        }
        if packet.payload.is_empty() && packet.header.padding {
            return;
        }
        self.unit.packet(packet, at, output);
    }
}

#[derive(Default)]
struct Unit {
    codec: VideoCodec,
    bytes: Vec<u8>,
    stamp: Option<u32>,
    first: Option<Instant>,
    // Offset of the length prefix finalized when the last fragment arrives.
    fragment: Option<usize>,
    // First VCL NAL type. A parameter-set-only unit has no picture.
    picture: Option<u8>,
    damaged: bool,
    skip_next: bool,
    synced: bool,
    skip_rasl: bool,
}

impl Unit {
    fn lost(&mut self) {
        // A missing packet may have contained the marker and the beginning
        // of the following picture. Discard through the next marker.
        self.skip_next = true;
        self.synced = false;
    }

    fn packet(&mut self, packet: Packet, at: Instant, output: &mut impl Output) {
        let timestamp = packet.header.timestamp;
        if self.stamp != Some(timestamp) {
            if self.stamp.is_some() {
                self.synced = false;
                output.recover();
            }
            self.bytes.clear();
            self.fragment = None;
            self.picture = None;
            self.damaged = false;
            self.stamp = Some(timestamp);
            self.first = Some(at);
        }
        self.first = self.first.map(|first| first.min(at));
        if self.skip_next {
            self.damaged = true;
            self.skip_next = false;
        }
        if !self.damaged && !self.append(&packet.payload) {
            self.damaged = true;
        }
        if packet.header.marker {
            if self.damaged || self.fragment.is_some() {
                self.synced = false;
                output.recover();
            } else {
                self.emit(timestamp, self.first.unwrap().elapsed(), output);
            }
            self.stamp = None;
        }
    }

    fn emit(&mut self, timestamp: u32, elapsed: Duration, output: &mut impl Output) -> bool {
        let random_access = match (self.codec, self.picture) {
            (VideoCodec::H264, Some(5)) => {
                self.synced = true;
                true
            }
            (VideoCodec::H265, Some(irap @ 16..=21)) => {
                // An open-GOP leading RASL can reference pictures
                // preceding a newly joined CRA or any broken link.
                self.skip_rasl = !self.synced || irap <= 18;
                self.synced = true;
                true
            }
            _ => false,
        };
        if self.picture.is_some() && !self.synced {
            output.recover();
        } else if !(self.skip_rasl && matches!(self.picture, Some(8 | 9))) {
            output.unit(
                &mut self.bytes,
                timestamp,
                elapsed,
                self.picture.is_some(),
                random_access,
            );
            return self.picture.is_some();
        }
        false
    }

    fn record_nal(&mut self, nal: &[u8]) -> bool {
        let picture = match self.codec {
            VideoCodec::H264 => {
                let Some(&header) = nal.first() else {
                    return false;
                };
                let kind = header & 31;
                if header & 0x80 != 0 || !(1..=23).contains(&kind) {
                    return false;
                }
                (1..=5).contains(&kind).then_some(kind)
            }
            VideoCodec::H265 => {
                let Some(kind) = hevc_kind(nal).filter(|&kind| kind < 48) else {
                    return false;
                };
                (kind <= 31).then_some(kind)
            }
        };
        self.picture = self.picture.or(picture);
        true
    }

    fn nal(&mut self, nal: &[u8]) -> bool {
        if self.bytes.len() + nal.len() + 4 > MAX_AU || !self.record_nal(nal) {
            return false;
        }
        self.bytes
            .extend_from_slice(&(nal.len() as u32).to_be_bytes());
        self.bytes.extend_from_slice(nal);
        true
    }

    fn append(&mut self, payload: &[u8]) -> bool {
        if self.codec == VideoCodec::H265 {
            return match hevc_kind(payload) {
                Some(0..=47) => self.fragment.is_none() && payload.len() > 2 && self.nal(payload),
                Some(48) => self.aggregate(&payload[2..], 2),
                Some(49) if payload.len() > 3 => {
                    let flags = payload[2];
                    let header = [(payload[0] & 0x81) | ((flags & 0x3f) << 1), payload[1]];
                    self.fragment(&header, flags, &payload[3..])
                }
                _ => false,
            };
        }
        let Some(&header) = payload.first() else {
            return false;
        };
        if header & 0x80 != 0 {
            return false;
        }
        match header & 31 {
            1..=23 => self.fragment.is_none() && self.nal(payload),
            24 => self.aggregate(&payload[1..], 1),
            28 if payload.len() >= 2 => {
                let flags = payload[1];
                let nal_header = (header & 0x60) | (flags & 31);
                flags & 0x20 == 0 && self.fragment(&[nal_header], flags, &payload[2..])
            }
            _ => false,
        }
    }

    fn aggregate(&mut self, mut rest: &[u8], minimum: usize) -> bool {
        if self.fragment.is_some() {
            return false;
        }
        let mut count = 0;
        while let Some((len, body)) = rest.split_first_chunk::<2>() {
            let Some((nal, next)) = body.split_at_checked(u16::from_be_bytes(*len) as usize) else {
                return false;
            };
            if (self.codec == VideoCodec::H265 && nal.len() <= 2) || !self.nal(nal) {
                return false;
            }
            count += 1;
            rest = next;
        }
        rest.is_empty() && count >= minimum
    }

    fn fragment(&mut self, header: &[u8], flags: u8, body: &[u8]) -> bool {
        let start = flags & 0x80 != 0;
        let end = flags & 0x40 != 0;
        if start {
            let offset = self.bytes.len();
            if end || self.fragment.is_some() || !self.nal(header) {
                return false;
            }
            self.fragment = Some(offset);
        } else if self
            .fragment
            .is_none_or(|pos| &self.bytes[pos + 4..pos + 4 + header.len()] != header)
        {
            return false;
        }
        if self.bytes.len() + body.len() > MAX_AU {
            return false;
        }
        self.bytes.extend_from_slice(body);
        if end {
            let offset = self.fragment.take().unwrap();
            let size = (self.bytes.len() - offset - 4) as u32;
            self.bytes[offset..offset + 4].copy_from_slice(&size.to_be_bytes());
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use webrtc::rtp::header::Header;

    #[derive(Default)]
    pub(super) struct Frames {
        pub(super) frames: Vec<Vec<u8>>,
        pub(super) capacity: Option<usize>,
        pub(super) lost: u16,
        pub(super) repairs: usize,
        nacks: Vec<u16>,
        filled: usize,
        fec: usize,
        confirmed: usize,
    }
    impl Output for Frames {
        fn video_full(&self) -> bool {
            self.capacity
                .is_some_and(|limit| self.frames.len() >= limit)
        }
        fn unit(&mut self, bytes: &mut Vec<u8>, _: u32, _: Duration, _: bool, _: bool) {
            self.frames.push(std::mem::take(bytes));
        }
        fn loss(&mut self, n: u16) {
            self.lost += n;
        }
        fn recover(&mut self) {
            self.repairs += 1;
        }
        fn nack(&mut self, missing: &[u16]) {
            self.nacks.extend(missing);
        }
        fn filled_after_nack(&mut self) {
            self.filled += 1;
        }
        fn fec_recovered(&mut self) {
            self.fec += 1;
        }
        fn fec_confirmed(&mut self, packets: u16) {
            self.confirmed += usize::from(packets);
        }
    }
    fn packet(seq: u16, ts: u32, marker: bool, data: &[u8]) -> Packet {
        Packet {
            header: Header {
                sequence_number: seq,
                timestamp: ts,
                marker,
                ..Default::default()
            },
            payload: data.to_vec().into(),
        }
    }

    #[test]
    fn missing_marker_can_be_requested_before_the_next_picture() {
        let now = Instant::now();
        for (arrives, slow, expected) in [(false, false, 1), (true, false, 0), (false, true, 0)] {
            let mut rx = Receiver {
                tail_id: Some(5),
                ..Default::default()
            };
            let mut out = Frames::default();
            if slow {
                rx.set_rtt(Some(REORDER * 2));
            }
            let mut prefix = packet(u16::MAX, 1, false, &[0x67, 1]);
            prefix.header.set_extension(5, vec![1].into()).unwrap();
            rx.push(prefix, now, &mut out);
            if arrives {
                rx.push(packet(0, 1, true, &[0x65, 2]), now + NACK_DELAY, &mut out);
            }
            rx.tick(now + NACK_DELAY * 2, &mut out);
            rx.tick(now + NACK_DELAY * 3, &mut out);
            assert_eq!(out.nacks.len(), expected);
            if expected != 0 {
                assert_eq!(out.nacks, [0]);
                rx.push(
                    packet(0, 1, true, &[0x65, 2]),
                    now + NACK_DELAY * 4,
                    &mut out,
                );
                assert_eq!(out.frames.len(), 1);
            }
        }
    }

    #[test]
    fn lost_early_request_does_not_suppress_a_confirmed_gap_retry() {
        let now = Instant::now();
        let mut rx = Receiver {
            tail_id: Some(5),
            ..Default::default()
        };
        let mut out = Frames::default();
        let mut packet_one = packet(1, 1, false, &[0x67, 1]);
        packet_one.header.set_extension(5, vec![1].into()).unwrap();
        rx.push(packet_one, now, &mut out);
        rx.tick(now + NACK_DELAY * 2, &mut out);
        rx.push(packet(3, 2, true, &[0x65, 3]), now + REORDER, &mut out);
        rx.tick(now + REORDER + NACK_DELAY, &mut out);
        assert_eq!(out.nacks, [2, 2]);
    }

    #[test]
    fn a_reordered_fragmented_parameter_set_starts_the_first_picture() {
        use crate::rtc::payload::VideoPayloader;
        use webrtc::rtp::packetizer::Payloader;
        for (codec, first, picture) in [(VideoCodec::H264, 0x67, 0x65), (VideoCodec::H265, 64, 40)]
        {
            let frame = vec![0, 0, 1, first, 1, 2, 3, 4, 0, 0, 1, picture, 1, 5, 6, 7].into();
            let parts = VideoPayloader(codec).payload(4, &frame).unwrap();
            let (mut rx, mut out) = (Receiver::new(codec), Frames::default());
            let now = Instant::now();
            for (i, part) in parts.iter().enumerate().rev() {
                rx.push(
                    packet(i as u16, 1, i + 1 == parts.len(), part),
                    now,
                    &mut out,
                );
            }
            assert_eq!(
                out.frames,
                [vec![
                    0, 0, 0, 5, first, 1, 2, 3, 4, 0, 0, 0, 5, picture, 1, 5, 6, 7
                ]]
            );
            assert_eq!(rx.deadline(), None);
        }
    }

    #[test]
    fn avc_round_trip_keeps_parameter_sets_that_cannot_share_a_packet() {
        use crate::rtc::payload::VideoPayloader;
        use webrtc::rtp::packetizer::Payloader;
        let sps: &[u8] = &[0x67, 1, 2, 0, 0, 3, 1, 4, 5];
        let pps: &[u8] = &[0x68, 6];
        let idr: &[u8] = &[0x65, 7, 8, 9, 10, 11, 12, 13, 14, 0, 0];
        for sets in [vec![sps, pps], vec![sps], vec![pps]] {
            let mut data = vec![0, 0, 1, 9, 0xf0]; // AUD
            let mut expected = Vec::new();
            for nal in sets.iter().copied().chain([idr]) {
                data.extend_from_slice(&[0, 0, 0, 1]);
                data.extend_from_slice(nal);
                expected.extend_from_slice(&(nal.len() as u32).to_be_bytes());
                expected.extend_from_slice(nal);
            }
            let frame = data.into();
            for mtu in [4, 7, 10, 15, 16, 1188] {
                let packets = VideoPayloader(VideoCodec::H264)
                    .payload(mtu, &frame)
                    .unwrap();
                if sets.len() == 2 && mtu >= 16 {
                    assert_eq!(packets[0][0], 0x78);
                }
                let (mut rx, mut out) = (Receiver::default(), Frames::default());
                let now = Instant::now();
                for (i, part) in packets.iter().enumerate() {
                    assert!(part.len() <= mtu);
                    rx.push(
                        packet(i as u16, 1, i + 1 == packets.len(), part),
                        now,
                        &mut out,
                    );
                }
                assert_eq!(out.frames, std::slice::from_ref(&expected));
                assert_eq!(out.repairs, 0);
            }
        }
    }

    #[tokio::test]
    async fn ready_rtp_and_parity_each_get_a_turn_before_the_next_read() {
        use crate::video_repair::Protection;
        let mut rx = Receiver::default();
        let mut out = Frames::default();
        let active = AtomicBool::new(true);
        let media = [
            packet(12, 7, false, &[0x7c, 0x85, 3]),
            packet(13, 7, true, &[0x7c, 0x45, 4]),
        ];
        let bytes = Protection::Reference
            .groups(&media, 50_000_000, VideoCodec::H264)
            .next()
            .unwrap()
            .encode();
        let (tx, mut parity) = mpsc::channel(2);
        for _ in 0..2 {
            tx.try_send(DataChannelMessage {
                is_string: false,
                data: bytes.clone().into(),
            })
            .unwrap();
        }
        let arrival = Instant::now();
        rx.set_repair_enabled(true);
        rx.push(
            packet(11, 7, false, &[24, 0, 2, 0x67, 1, 0, 2, 0x68, 2]),
            arrival,
            &mut out,
        );
        // Both inputs are already readable. One parity message must be serviced
        // before this RTP result returns; the duplicate must not delay the RTP.
        let marker = rx
            .read_with_repair(
                std::future::ready(media[1].clone()),
                &mut parity,
                &active,
                &mut out,
            )
            .await;
        assert_eq!(parity.len(), 1);
        rx.push(marker, arrival, &mut out);
        assert_eq!(
            out.frames,
            [vec![
                0, 0, 0, 2, 0x67, 1, 0, 0, 0, 2, 0x68, 2, 0, 0, 0, 3, 0x65, 3, 4
            ]]
        );
        assert_eq!((out.fec, out.repairs), (1, 0));
        let closed = rx
            .read_with_repair(
                std::future::ready(Err::<(), _>("closed")),
                &mut parity,
                &active,
                &mut out,
            )
            .await;
        assert_eq!(closed, Err("closed"));
    }

    #[test]
    fn hevc_aggregates_and_recovered_fragments_preserve_decoder_bytes() {
        use crate::video_repair::Protection;
        let mut rx = Receiver::new(VideoCodec::H265);
        rx.set_repair_enabled(true);
        let mut out = Frames::default();
        let now = Instant::now();
        // An external RTP peer may aggregate its VPS/SPS/PPS before a picture.
        rx.push(
            packet(
                65534,
                10,
                false,
                &[96, 1, 0, 3, 64, 1, 8, 0, 3, 66, 1, 7, 0, 3, 68, 1, 6],
            ),
            now,
            &mut out,
        );
        let fragments = [
            packet(65535, 10, false, &[99, 10, 0x94, 5, 4]),
            packet(0, 10, true, &[99, 10, 0x54, 3]),
        ];
        let repair = Protection::Reference
            .groups(&fragments, 50_000_000, VideoCodec::H265)
            .next()
            .unwrap()
            .encode();
        rx.push(fragments[0].clone(), now, &mut out);
        rx.repair(&repair, now, &mut out);
        assert_eq!(
            out.frames,
            [vec![
                0, 0, 0, 3, 64, 1, 8, 0, 0, 0, 3, 66, 1, 7, 0, 0, 0, 3, 68, 1, 6, 0, 0, 0, 5, 41,
                10, 5, 4, 3,
            ]]
        );
        assert_eq!((out.fec, out.repairs, out.lost), (1, 0, 0));
        let disposable = [packet(1, 11, true, &[0, 1, 9])];
        assert_eq!(
            Protection::Reference
                .groups(&disposable, 50_000_000, VideoCodec::H265)
                .count(),
            0
        );
        rx.push(disposable[0].clone(), now, &mut out);
        assert_eq!(out.frames[1], [0, 0, 0, 3, 0, 1, 9]);
    }

    #[test]
    fn hevc_open_gop_skips_only_undecodable_leading_pictures() {
        let mut rx = Receiver::new(VideoCodec::H265);
        let mut out = Frames::default();
        let now = Instant::now();
        // Join at CRA: drop RASL, keep RADL. Continuous CRA can decode
        // preceding references. A BLA always breaks that link.
        let kinds = [21, 8, 6, 1, 21, 9, 1, 16, 9, 6, 1];
        for (seq, kind) in kinds.into_iter().enumerate() {
            rx.push(
                packet(seq as u16, seq as u32, true, &[kind << 1, 1, 1]),
                now,
                &mut out,
            );
        }
        let delivered: Vec<_> = out.frames.iter().map(|unit| unit[4] >> 1).collect();
        assert_eq!(delivered, [21, 6, 1, 21, 9, 1, 16, 6, 1]);
        assert_eq!(out.repairs, 0);
    }

    #[test]
    fn hevc_discards_malformed_pictures_until_an_irap() {
        let bad: &[&[&[u8]]] = &[
            &[&[40]],
            &[&[40, 0, 1]],
            &[&[0xa8, 1, 8]],
            &[&[100, 1, 2]],
            &[&[96, 1, 0, 5, 40, 1, 2]],
            &[&[96, 1, 0, 3, 40, 1, 2]],
            &[&[96, 1, 0, 3, 96, 1, 2, 0, 3, 40, 1, 2]],
            &[&[98, 1, 0xd4, 1]],
            &[&[98, 1, 0x94]],
            &[&[98, 1, 0x94, 1], &[98, 2, 0x54, 2]],
            &[&[98, 1, 0x94, 1], &[98, 1, 0x53, 2]],
            &[&[98, 1, 0x94, 1], &[2, 1, 2]],
        ];
        for &packets in bad {
            let mut rx = Receiver::new(VideoCodec::H265);
            let mut out = Frames::default();
            let now = Instant::now();
            for (n, p) in packets.iter().enumerate() {
                rx.push(
                    packet(n as u16, 0, n + 1 == packets.len(), p),
                    now,
                    &mut out,
                );
            }
            let seq = packets.len() as u16;
            rx.push(packet(seq, 1, true, &[2, 1, 1]), now, &mut out);
            assert!(out.frames.is_empty() && out.repairs >= 1, "{packets:?}");
            rx.push(packet(seq + 1, 2, true, &[42, 1, 3]), now, &mut out);
            assert_eq!(out.frames, [vec![0, 0, 0, 3, 42, 1, 3]]);
        }
    }

    #[test]
    fn first_fragmented_keyframe_survives_reversed_packets_across_wrap() {
        let avc: [&[u8]; 3] = [&[0x7c, 0x85, 1], &[0x7c, 5, 2], &[0x7c, 0x45, 3]];
        let hevc: [&[u8]; 3] = [&[98, 1, 0x94, 1], &[98, 1, 20, 2], &[98, 1, 0x54, 3]];
        let cases = [
            (VideoCodec::H264, avc, &[0, 0, 0, 4, 0x65, 1, 2, 3][..]),
            (VideoCodec::H265, hevc, &[0, 0, 0, 5, 40, 1, 1, 2, 3]),
        ];
        let at = Instant::now();
        for (codec, parts, expected) in cases {
            let mut rx = Receiver::new(codec);
            let mut out = Frames::default();
            rx.push(packet(0, 10, true, parts[2]), at, &mut out);
            rx.push(packet(65535, 10, false, parts[1]), at, &mut out);
            assert!(out.frames.is_empty());
            rx.push(packet(65534, 10, false, parts[0]), at, &mut out);
            assert!(out.frames.is_empty());
            let headers: Vec<u8> = if codec == VideoCodec::H264 {
                rx.push(
                    packet(65533, 10, false, &[24, 0, 2, 0x67, 1, 0, 2, 0x68, 2]),
                    at,
                    &mut out,
                );
                vec![0, 0, 0, 2, 0x67, 1, 0, 0, 0, 2, 0x68, 2]
            } else {
                for (seq, kind) in [(65533, 34), (65532, 33), (65531, 32)] {
                    rx.push(packet(seq, 10, false, &[kind << 1, 1, 7]), at, &mut out);
                }
                vec![
                    0, 0, 0, 3, 64, 1, 7, 0, 0, 0, 3, 66, 1, 7, 0, 0, 0, 3, 68, 1, 7,
                ]
            };
            assert_eq!(out.frames, [[headers.as_slice(), expected].concat()]);
            assert_eq!((out.repairs, out.lost), (0, 0));
            assert!(rx.deadline().is_none());
        }
    }

    #[test]
    fn an_orphan_first_fragment_expires_without_delivering_a_partial_picture() {
        let mut rx = Receiver::new(VideoCodec::H265);
        let mut out = Frames::default();
        let at = Instant::now();
        rx.push(packet(10, 10, true, &[98, 1, 0x54, 2]), at, &mut out);
        assert_eq!(out.repairs, 0);
        rx.tick(at + REORDER, &mut out);
        assert!(out.repairs > 0 && rx.deadline().is_none());
        rx.push(
            packet(9, 10, false, &[98, 1, 0x94, 1]),
            at + REORDER,
            &mut out,
        );
        rx.push(packet(11, 11, true, &[2, 1, 3]), at + REORDER, &mut out);
        assert!(out.frames.is_empty());
        rx.push(packet(12, 12, true, &[40, 1, 4]), at + REORDER, &mut out);
        assert_eq!(out.frames, [vec![0, 0, 0, 3, 40, 1, 4]]);
    }

    #[test]
    fn marker_emits_without_waiting_for_following_frame_and_reordering_crosses_wrap() {
        let (mut rx, mut out) = (Receiver::default(), Frames::default());
        let now = Instant::now();
        rx.push(
            packet(65534, 10, false, &[24, 0, 2, 0x67, 1, 0, 2, 0x68, 2]),
            now,
            &mut out,
        );
        rx.push(packet(0, 10, true, &[0x7c, 0x45, 5]), now, &mut out);
        assert!(out.frames.is_empty() && rx.deadline().is_some());
        rx.push(packet(65535, 10, false, &[0x7c, 0x85, 3, 4]), now, &mut out);
        assert_eq!(
            out.frames,
            [vec![
                0, 0, 0, 2, 0x67, 1, 0, 0, 0, 2, 0x68, 2, 0, 0, 0, 4, 0x65, 3, 4, 5
            ]]
        );
        assert!(rx.deadline().is_none());
        assert_eq!(out.lost, 0);
    }

    #[test]
    fn first_unit_accepts_its_earlier_packets_arriving_late() {
        let (mut rx, mut out) = (Receiver::default(), Frames::default());
        let now = Instant::now();
        // A standalone PPS is valid, but the preceding SPS can still be in flight.
        rx.push(packet(11, 1, false, &[0x68, 2]), now, &mut out);
        rx.push(packet(10, 1, false, &[0x67, 1]), now, &mut out);
        rx.push(packet(12, 1, true, &[0x65, 3]), now, &mut out);
        assert_eq!(
            out.frames,
            [vec![
                0, 0, 0, 2, 0x67, 1, 0, 0, 0, 2, 0x68, 2, 0, 0, 0, 2, 0x65, 3
            ]]
        );
        assert_eq!((out.repairs, out.lost), (0, 0));
        rx.push(packet(9, 0, true, &[0x65, 9]), now, &mut out);
        assert_eq!(out.frames.len(), 1);
    }

    #[test]
    fn rewinding_the_first_unit_requests_a_gap_before_the_original_prefix() {
        let (mut rx, mut out) = (Receiver::default(), Frames::default());
        let now = Instant::now();
        rx.push(packet(12, 1, false, &[0x68, 2]), now, &mut out);
        rx.push(packet(10, 1, false, &[0x67, 1]), now, &mut out);
        rx.tick(now + NACK_DELAY, &mut out);
        assert_eq!(out.nacks, [11]);
        rx.push(packet(11, 1, false, &[0x67, 9]), now + NACK_DELAY, &mut out);
        rx.push(packet(13, 1, true, &[0x65, 3]), now + NACK_DELAY, &mut out);
        assert_eq!(
            out.frames,
            [vec![
                0, 0, 0, 2, 0x67, 1, 0, 0, 0, 2, 0x67, 9, 0, 0, 0, 2, 0x68, 2, 0, 0, 0, 2, 0x65, 3
            ]]
        );
        assert!(rx.deadline().is_none());
    }

    #[test]
    fn gap_waits_only_out_reordering_when_nothing_can_repair_it() {
        let slow = Some(Duration::from_millis(40));
        for (rtt, repair, wait) in [
            (slow, false, LATE_REORDER),
            (slow, true, REORDER),
            (Some(Duration::from_millis(8)), false, REORDER),
            (None, false, REORDER),
        ] {
            let (mut rx, mut out) = (Receiver::default(), Frames::default());
            let now = Instant::now();
            rx.set_rtt(rtt);
            rx.set_repair_enabled(repair);
            rx.push(packet(1, 1, true, &[0x65, 1]), now, &mut out);
            rx.push(packet(3, 3, true, &[0x61, 3]), now, &mut out);
            rx.push(packet(4, 4, true, &[0x61, 4]), now, &mut out);
            // A packet reordered within the wait still completes its frame.
            assert_eq!(out.repairs, 0);
            assert_eq!(rx.expires, Some(now + wait));
            if rtt == slow {
                assert_eq!(rx.deadline(), rx.expires);
            }
            rx.tick(now + NACK_DELAY, &mut out);
            assert_eq!(out.nacks.len(), usize::from(rtt != slow));
            rx.push(packet(2, 2, true, &[0x61, 2]), now + NACK_DELAY, &mut out);
            assert_eq!(out.frames.len(), 4);
            assert_eq!(out.lost, 0);
        }
    }

    #[test]
    fn a_slow_rtt_cancels_only_the_retry_for_an_open_gap() {
        let (mut rx, mut out) = (Receiver::default(), Frames::default());
        let now = Instant::now();
        rx.push(packet(1, 1, true, &[0x65, 1]), now, &mut out);
        rx.push(packet(3, 3, true, &[0x61, 3]), now, &mut out);
        assert_eq!(rx.deadline(), Some(now + NACK_DELAY));
        rx.set_rtt(Some(REORDER * 2));
        assert_eq!(rx.deadline(), Some(now + REORDER));
        rx.tick(now + REORDER, &mut out);
        assert_eq!(out.lost, 1);
        assert!(out.nacks.is_empty());
        rx.set_rtt(Some(REORDER / 2));
        rx.push(packet(5, 5, true, &[0x65, 5]), now + REORDER, &mut out);
        rx.tick(now + REORDER + NACK_DELAY, &mut out);
        assert_eq!(out.nacks, [4]);
    }

    #[test]
    fn draining_a_gap_keeps_each_remaining_packets_original_deadline() {
        let (mut rx, mut out) = (Receiver::default(), Frames::default());
        let now = Instant::now();
        rx.push(packet(1, 1, true, &[0x65, 1]), now, &mut out);
        rx.set_rtt(Some(REORDER * 2));
        rx.push(packet(3, 3, true, &[0x61, 3]), now, &mut out);
        let later = now + NACK_DELAY;
        rx.push(packet(5, 5, true, &[0x61, 5]), later, &mut out);
        rx.set_repair_enabled(true);
        rx.push(packet(2, 2, true, &[0x61, 2]), later, &mut out);
        assert_eq!(rx.expires, Some(later + LATE_REORDER));
        rx.tick(later + LATE_REORDER, &mut out);
        assert_eq!(out.lost, 1);
    }

    #[test]
    fn fragmented_slices_keep_their_own_lengths_and_payload_bytes() {
        let (mut rx, mut out) = (Receiver::default(), Frames::default());
        let now = Instant::now();
        for (seq, payload) in [
            (1, &[0x7c, 0x85, 7, 0][..]),
            (2, &[0x7c, 0x45, 0, 3, 0, 0]),
            (3, &[0x7c, 0x85, 8]),
            (4, &[0x7c, 0x45, 9, 0]),
        ] {
            rx.push(packet(seq, 1, seq == 4, payload), now, &mut out);
        }
        assert_eq!(
            out.frames,
            [vec![
                0, 0, 0, 7, 0x65, 7, 0, 0, 3, 0, 0, 0, 0, 0, 4, 0x65, 8, 9, 0
            ]]
        );
    }

    #[test]
    fn expired_gap_or_malformed_stap_never_delivers_corrupt_deltas() {
        let (mut rx, mut out) = (Receiver::default(), Frames::default());
        let now = Instant::now();
        for (seq, ts, payload) in [
            (10, 0, &[0x65, 1][..]),
            (12, 1, &[0x61, 2]),
            (13, 2, &[0x61, 3]),
        ] {
            rx.push(packet(seq, ts, true, payload), now, &mut out);
        }
        rx.expire(&mut out);
        rx.push(packet(14, 3, true, &[24, 0]), now, &mut out);
        rx.push(packet(15, 4, true, &[0x65, 4]), now, &mut out);
        assert_eq!(out.lost, 1);
        assert_eq!(
            out.frames,
            [vec![0, 0, 0, 2, 0x65, 1], vec![0, 0, 0, 2, 0x65, 4]]
        );
        assert!(out.repairs > 0);
    }
    #[test]
    fn repair_feedback_can_complete_a_picture_within_one_frame_deadline() {
        let (mut rx, mut out) = (Receiver::default(), Frames::default());
        let now = Instant::now();
        rx.push(packet(65533, 10, true, &[0x65, 1]), now, &mut out);
        rx.push(packet(65534, 20, false, &[0x7c, 0x81, 1]), now, &mut out);
        rx.push(packet(1, 20, true, &[0x7c, 0x41, 4]), now, &mut out);
        rx.tick(now + NACK_DELAY, &mut out);
        assert_eq!(out.nacks, [65535, 0]);
        // A normal 8 ms round-trip on the recorded route. A 100 ms NACK
        // ticker cannot repair this gap before a 16 ms assembly deadline.
        let arrival = now + NACK_DELAY + Duration::from_millis(8);
        rx.push(packet(0, 20, false, &[0x7c, 1, 3]), arrival, &mut out);
        rx.tick(arrival + NACK_DELAY, &mut out);
        assert_eq!(out.nacks, [65535, 0]); // no repeat while the same gap is open
        rx.push(
            packet(65535, 20, false, &[0x7c, 1, 2]),
            arrival + NACK_DELAY,
            &mut out,
        );
        rx.push(
            packet(2, 30, true, &[0x61, 5]),
            arrival + NACK_DELAY,
            &mut out,
        );
        assert_eq!(out.frames[1], [0, 0, 0, 5, 0x61, 1, 2, 3, 4]);
        assert_eq!(
            (out.frames.len(), out.filled, out.lost, out.repairs),
            (3, 2, 0, 0)
        );
        assert!(rx.deadline().is_none());
    }

    #[test]
    fn timely_reorder_needs_no_feedback_and_a_late_repair_cannot_restore_sync() {
        let (mut rx, mut out) = (Receiver::default(), Frames::default());
        let now = Instant::now();
        rx.push(packet(1, 10, true, &[0x65, 1]), now, &mut out);
        rx.push(packet(3, 30, true, &[0x61, 3]), now, &mut out);
        rx.push(packet(2, 20, true, &[0x61, 2]), now, &mut out);
        rx.tick(now + NACK_DELAY, &mut out);
        assert!(out.nacks.is_empty());
        rx.push(packet(5, 50, true, &[0x61, 5]), now, &mut out);
        rx.tick(now + NACK_DELAY, &mut out);
        rx.tick(now + REORDER, &mut out);
        rx.push(packet(4, 40, true, &[0x61, 4]), now + REORDER, &mut out);
        assert_eq!(
            (out.nacks, out.lost, out.filled, out.frames.len()),
            (vec![4], 1, 0, 3)
        );
    }

    #[test]
    fn interleaved_repair_restores_two_adjacent_losses_across_wrap_before_slow_retransmission() {
        use crate::video_repair::Protection;
        let (mut rx, mut out) = (Receiver::default(), Frames::default());
        rx.set_repair_enabled(true);
        let at = Instant::now();
        rx.push(packet(65532, 1, true, &[0x65, 0]), at, &mut out);
        let media: Vec<_> = (0..6u16)
            .map(|i| {
                let flags = match i {
                    0 => 0x81,
                    5 => 0x41,
                    _ => 1,
                };
                packet(
                    65533u16.wrapping_add(i),
                    2,
                    i == 5,
                    &[0x7c, flags, i as u8 + 1],
                )
            })
            .collect();
        let mut parity = Protection::Strong
            .groups(&media, 50_000_000, VideoCodec::H264)
            .map(|g| g.encode());
        let (even, odd) = (parity.next().unwrap(), parity.next().unwrap());
        assert!(parity.next().is_none());
        // One parity arrives before its originals. The other races a NACK.
        rx.repair(&odd, at, &mut out);
        for p in &media[2..] {
            rx.push(p.clone(), at, &mut out);
        }
        rx.tick(at + NACK_DELAY, &mut out);
        assert_eq!(out.nacks, [65533]); // the odd lane has already filled 65534
        rx.repair(&even, at + 2 * NACK_DELAY, &mut out);
        assert_eq!(out.frames[1], [0, 0, 0, 7, 0x61, 1, 2, 3, 4, 5, 6]);
        assert_eq!((out.fec, out.lost, out.filled, out.repairs), (2, 0, 0, 0));
        assert_eq!(rx.deadline(), Some(at + REORDER));
        // A retransmission after the media deadline cannot deliver the frame
        // twice or erase the evidence that these repairs really helped.
        rx.push(media[0].clone(), at + 2 * REORDER, &mut out);
        rx.repair(&even, at + 2 * REORDER, &mut out);
        assert_eq!(
            (out.frames.len(), out.fec, out.confirmed, out.filled),
            (2, 2, 2, 0)
        );
        assert!(rx.deadline().is_none());
    }

    #[test]
    fn missing_marker_is_recoverable_without_waiting_for_another_frame_but_expires_when_idle() {
        use crate::video_repair::Protection;
        let at = Instant::now();
        let media = [
            packet(2, 2, false, &[0x7c, 0x81, 5, 6, 7]),
            packet(3, 2, true, &[0x7c, 0x41, 8]),
        ];
        let parity = Protection::Reference
            .groups(&media, 50_000_000, VideoCodec::H264)
            .next()
            .unwrap()
            .encode();
        for (enabled, delay, repaired) in [
            (true, NACK_DELAY, 1),
            (false, NACK_DELAY, 0),
            (true, REORDER, 0),
        ] {
            let (mut rx, mut out) = (Receiver::default(), Frames::default());
            rx.set_repair_enabled(enabled);
            rx.push(packet(1, 1, true, &[0x65, 1]), at, &mut out);
            rx.push(media[0].clone(), at, &mut out);
            rx.repair(&parity, at + delay, &mut out);
            assert_eq!((out.fec, out.frames.len()), (repaired, repaired + 1));
            if repaired == 1 {
                assert_eq!(out.frames[1], [0, 0, 0, 5, 0x61, 5, 6, 7, 8]);
            }
        }
    }

    #[test]
    fn parity_that_beats_timely_rtp_renders_once_without_reporting_a_network_loss() {
        use crate::video_repair::Protection;
        let (mut rx, mut out) = (Receiver::default(), Frames::default());
        rx.set_repair_enabled(true);
        let at = Instant::now();
        rx.push(packet(65535, 1, true, &[0x65, 1]), at, &mut out);
        let media = [packet(0, 2, true, &[0x61, 2])];
        let parity = Protection::Reference
            .groups(&media, 50_000_000, VideoCodec::H264)
            .next()
            .unwrap()
            .encode();
        rx.repair(&parity, at + NACK_DELAY, &mut out);
        assert_eq!((out.frames.len(), out.fec, out.confirmed), (2, 1, 0));
        rx.set_repair_enabled(false);
        rx.push(media[0].clone(), at + NACK_DELAY * 5, &mut out);
        assert!(rx.deadline().is_none());
        rx.tick(at + REORDER * 2, &mut out);
        assert_eq!((out.frames.len(), out.fec, out.confirmed), (2, 1, 0));
    }

    #[test]
    fn enabling_protection_after_idle_recovers_first_missing_singleton_without_another_rtp() {
        use crate::video_repair::Protection;
        let (mut rx, mut out) = (Receiver::default(), Frames::default());
        let at = Instant::now();
        let mut origin = packet(65535, 1, true, &[0x65, 1]);
        origin.header.ssrc = 1234;
        origin.header.payload_type = 99;
        rx.push(origin, at, &mut out);
        rx.set_repair_enabled(true);
        let media = [packet(0, 90_001, true, &[0x61, 7])];
        let parity = Protection::Reference
            .groups(&media, 50_000_000, VideoCodec::H264)
            .next()
            .unwrap()
            .encode();
        let arrival = at + Duration::from_secs(1);
        rx.repair(&parity, arrival, &mut out);
        assert_eq!(
            out.frames,
            [vec![0, 0, 0, 2, 0x65, 1], vec![0, 0, 0, 2, 0x61, 7]]
        );
        assert_eq!(rx.stream, Some((1234, 99)));
        rx.tick(arrival + REORDER, &mut out);
        assert_eq!((out.fec, out.confirmed), (1, 1));
    }
}
