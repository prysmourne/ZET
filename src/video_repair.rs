//! Optional video repair messages on a dedicated, unordered, zero-retry data channel.
//! The RTP sequence space contains only media. Losing parity can never damage a picture.
use crate::{rtc::payload::hevc_kind, video_codec::VideoCodec};
use std::time::{Duration, Instant};
use webrtc::rtp::{header::Header, packet::Packet};

pub(crate) const CHANNEL: &str = "zet-video-repair-v1";
const HEADER: usize = 10;
// The host packetizer's 1200-byte RTP MTU minus its 12-byte header. Even full-size
// parity fits in one 1200-byte SCTP DATA chunk in our WebRTC implementation.
pub(crate) const RTP_MTU: usize = 1200;
const MAX_PAYLOAD: usize = RTP_MTU - 12;
pub(crate) const MAX_MESSAGE: usize = HEADER + MAX_PAYLOAD;
const SPAN: usize = 16;
const HISTORY: usize = 256;
const MAX_PENDING: usize = 32;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum Protection {
    #[default]
    Off,
    Reference,
    Strong,
}

impl Protection {
    // A budget estimate, not a substitute for charging the actual encoded size:
    // small frames and short final groups have proportionally larger parity.
    pub(crate) fn nominal_percent(self, z1: bool) -> u32 {
        match self {
            Self::Off => 0,
            Self::Reference => 8,
            // At 8 Mbit/s with stereo, two 1248-byte repair packets per
            // 60 Hz picture require 1.20 Mbit/s. Reserve both lanes when
            // bursts persist. The total including audio remains unchanged.
            Self::Strong if z1 => 20,
            Self::Strong => 16,
        }
    }

    pub(crate) fn groups(
        self,
        packets: &[Packet],
        video_bps: u32,
        codec: VideoCodec,
    ) -> impl Iterator<Item = Group<'_>> {
        let reference = self != Self::Off && packets.iter().any(|p| is_reference(p, codec));
        let protect = reference || self == Self::Strong;
        // A fixed 16-packet group alone takes ~61 ms at 2.5 Mbit/s. Send
        // a parity group after at most ~12 ms of estimated on-wire media,
        // leaving room in the receiver's 16 ms deadline for dispatch/jitter.
        // The sender's byte budget limits how many short groups are protected.
        let span =
            ((u64::from(video_bps) * 12 / (8_000 * (RTP_MTU as u64 + 96))) as usize).clamp(2, SPAN);
        let mut blocks = if protect { packets } else { &[] }.chunks(span).enumerate();
        let mut second = None;
        std::iter::from_fn(move || {
            if let Some(group) = second.take() {
                return Some(group);
            }
            let (block, media) = blocks.next()?;
            let after = block * span + media.len();
            let interleave = self == Self::Strong && reference && media.len() >= 4;
            if interleave {
                second = Some(Group {
                    media: &media[1..],
                    stride: 2,
                    after,
                });
            }
            Some(Group {
                media,
                stride: if interleave { 2 } else { 1 },
                after,
            })
        })
    }
}

fn is_reference(packet: &Packet, codec: VideoCodec) -> bool {
    reference_payload(&packet.payload, codec)
}

pub(crate) fn reference_payload(payload: &[u8], codec: VideoCodec) -> bool {
    if codec == VideoCodec::H265 {
        // *_R VCL types can be references; IRAPs and VPS/SPS/PPS also
        // protect dependent pictures. The original FU type is in byte 2.
        let reference = |ty| matches!(ty, 1 | 3 | 5 | 7 | 9 | 16..=21 | 32..=34);
        return match hevc_kind(payload) {
            Some(49) => payload.get(2).is_some_and(|fu| reference(fu & 0x3f)),
            Some(48) => {
                let mut rest = &payload[2..];
                while let Some((len, body)) = rest.split_first_chunk::<2>() {
                    let Some((nal, next)) =
                        body.split_at_checked(u16::from_be_bytes(*len) as usize)
                    else {
                        return false;
                    };
                    if hevc_kind(nal).is_some_and(reference) {
                        return true;
                    }
                    rest = next;
                }
                false
            }
            Some(ty) => reference(ty),
            None => false,
        };
    }
    let Some(&first) = payload.first() else {
        return false;
    };
    // FU-A preserves the original NRI. A STAP-A from our H.264 payloader
    // holds the SPS/PPS and is required to initialize the decoder.
    match first & 31 {
        1..=4 | 28 => first & 0x60 != 0,
        5 | 7 | 8 | 24 => true,
        _ => false,
    }
}

pub(crate) struct Group<'a> {
    media: &'a [Packet],
    stride: usize,
    /// Number of originals to send before this parity, within the current picture.
    pub(crate) after: usize,
}

impl Group<'_> {
    pub(crate) fn encoded_len(&self) -> usize {
        HEADER
            + self
                .media
                .iter()
                .step_by(self.stride)
                .map(|p| p.payload.len())
                .max()
                .unwrap()
    }

    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut members = self.media.iter().step_by(self.stride);
        let first = &self.media[0].header;
        let count = members.len();
        let mut out = vec![0; self.encoded_len()];
        out[..4].copy_from_slice(&first.timestamp.to_be_bytes());
        out[4..6].copy_from_slice(&first.sequence_number.to_be_bytes());
        out[6] = count as u8;
        let last_marker = members.next_back().unwrap().header.marker;
        out[7] = u8::from(last_marker) | (((self.stride - 1) as u8) << 1);
        let mut lengths = 0u16;
        for packet in self.media.iter().step_by(self.stride) {
            debug_assert!(
                packet.payload.len() <= MAX_PAYLOAD && packet.header.timestamp == first.timestamp
            );
            lengths ^= packet.payload.len() as u16;
            xor(&mut out[HEADER..], &packet.payload);
        }
        out[8..10].copy_from_slice(&lengths.to_be_bytes());
        out
    }
}

fn xor(parity: &mut [u8], payload: &[u8]) {
    for (dest, byte) in parity.iter_mut().zip(payload) {
        *dest ^= byte;
    }
}

#[derive(Clone, Copy)]
struct Members {
    stamp: u32,
    base: u16,
    count: u8,
    stride: u16,
    last_marker: bool,
    lengths: u16,
}

impl Members {
    fn parse(message: &[u8]) -> Option<(Self, &[u8])> {
        if !(HEADER + 1..=MAX_MESSAGE).contains(&message.len()) {
            return None;
        }
        let (header, parity) = message.split_at(HEADER);
        let count = header[6];
        let flags = header[7];
        let stride = 1 + u16::from((flags >> 1) & 1);
        if count == 0 || usize::from(count) > SPAN / usize::from(stride) || flags & !3 != 0 {
            return None;
        }
        Some((
            Self {
                stamp: u32::from_be_bytes(header[0..4].try_into().unwrap()),
                base: u16::from_be_bytes(header[4..6].try_into().unwrap()),
                count,
                stride,
                last_marker: flags & 1 != 0,
                lengths: u16::from_be_bytes(header[8..10].try_into().unwrap()),
            },
            parity,
        ))
    }

    fn seq(self, member: u8) -> u16 {
        self.base.wrapping_add(u16::from(member) * self.stride)
    }

    fn contains(self, seq: u16) -> bool {
        let distance = seq.wrapping_sub(self.base);
        distance < u16::from(self.count) * self.stride && distance.is_multiple_of(self.stride)
    }

    fn near(self, next: u16) -> bool {
        // The tail must still be useful, and a group far ahead of the H.264
        // reorder window must never move the playhead forward by itself.
        usize::from(self.seq(self.count - 1).wrapping_sub(next)) < HISTORY / 2
    }
}

struct Pending {
    members: Members,
    parity: Vec<u8>,
    at: Instant,
}

enum Recovery {
    Unneeded,
    Waiting,
    Packet(Packet),
}

pub(crate) struct Decoder {
    history: Vec<Option<(Packet, Instant)>>,
    stream: Option<(u32, u8)>,
    pending: Vec<Pending>,
}

impl Decoder {
    pub(crate) fn new(stream: Option<(u32, u8)>) -> Self {
        Self {
            history: (0..HISTORY).map(|_| None).collect(),
            stream,
            pending: Vec::new(),
        }
    }
    pub(crate) fn remember(&mut self, packet: &Packet, at: Instant) {
        let h = &packet.header;
        self.stream = Some((h.ssrc, h.payload_type));
        // Preserve the shared RTP payload; copying CSRCs or negotiated header
        // extensions for each in-order media packet would allocate needlessly.
        let slot = &mut self.history[usize::from(h.sequence_number) % HISTORY];
        *slot = (!packet.payload.is_empty() && packet.payload.len() <= MAX_PAYLOAD).then(|| {
            (
                Packet {
                    header: Header {
                        marker: h.marker,
                        sequence_number: h.sequence_number,
                        timestamp: h.timestamp,
                        ..Default::default()
                    },
                    payload: packet.payload.clone(),
                },
                at,
            )
        });
    }

    pub(crate) fn parity(
        &mut self,
        message: &[u8],
        next: u16,
        at: Instant,
        lifetime: Duration,
    ) -> Option<Packet> {
        let (members, parity) = Members::parse(message)?;
        if !members.near(next) {
            return None;
        }
        match self.reconstruct(members, parity, next, at, lifetime) {
            Recovery::Packet(packet) => Some(packet),
            Recovery::Unneeded => None,
            Recovery::Waiting => {
                self.pending
                    .retain(|p| p.members.near(next) && at.duration_since(p.at) < lifetime);
                if self.pending.len() < MAX_PENDING
                    && !self
                        .pending
                        .iter()
                        .any(|p| p.members.base == members.base && p.members.stamp == members.stamp)
                {
                    self.pending.push(Pending {
                        members,
                        parity: parity.to_vec(),
                        at,
                    });
                }
                None
            }
        }
    }

    pub(crate) fn after_media(
        &mut self,
        seq: u16,
        next: u16,
        at: Instant,
        lifetime: Duration,
    ) -> Option<Packet> {
        let mut i = 0;
        while i < self.pending.len() {
            let p = &self.pending[i];
            if !p.members.near(next) || at.duration_since(p.at) >= lifetime {
                self.pending.swap_remove(i);
            } else if !p.members.contains(seq) {
                i += 1;
            } else {
                match self.reconstruct(p.members, &p.parity, next, at, lifetime) {
                    Recovery::Packet(packet) => {
                        self.pending.swap_remove(i);
                        return Some(packet);
                    }
                    Recovery::Unneeded => {
                        self.pending.swap_remove(i);
                    }
                    Recovery::Waiting => i += 1,
                }
            }
        }
        None
    }

    fn reconstruct(
        &self,
        m: Members,
        parity: &[u8],
        next: u16,
        at: Instant,
        lifetime: Duration,
    ) -> Recovery {
        let Some((ssrc, payload_type)) = self.stream else {
            return Recovery::Unneeded;
        };
        let mut missing = None;
        let mut more_missing = false;
        let mut length = m.lengths;
        let mut latest = None;
        let saved = |seq| {
            self.history[usize::from(seq) % HISTORY]
                .as_ref()
                .filter(|(p, _)| p.header.sequence_number == seq)
        };
        for member in 0..m.count {
            let seq = m.seq(member);
            if let Some((p, seen)) = saved(seq) {
                if p.header.timestamp != m.stamp
                    || p.payload.len() > parity.len()
                    || p.header.marker != (m.last_marker && member + 1 == m.count)
                {
                    return Recovery::Unneeded;
                }
                length ^= p.payload.len() as u16;
                latest = Some(latest.map_or(*seen, |old: Instant| old.max(*seen)));
            } else {
                if usize::from(seq.wrapping_sub(next)) >= HISTORY / 2 {
                    return Recovery::Unneeded;
                }
                more_missing |= missing.replace(member).is_some();
            }
        }
        // A missing final marker may have no subsequent RTP packet to start
        // the normal gap timer (for instance, the desktop then stays idle).
        if latest.is_some_and(|seen| at.duration_since(seen) >= lifetime) {
            return Recovery::Unneeded;
        }
        if more_missing {
            return Recovery::Waiting;
        }
        let Some(missing) = missing else {
            return Recovery::Unneeded;
        };
        let length = usize::from(length);
        if length == 0 || length > parity.len() {
            return Recovery::Unneeded;
        }
        let mut payload = parity.to_vec();
        for member in 0..m.count {
            if member != missing {
                xor(&mut payload, &saved(m.seq(member)).unwrap().0.payload);
            }
        }
        // Shorter payloads are zero-padded for XOR. Inconsistent lengths or
        // membership must not feed an unverified truncated NAL to the decoder.
        if payload[length..].iter().any(|b| *b != 0) {
            return Recovery::Unneeded;
        }
        payload.truncate(length);
        Recovery::Packet(Packet {
            header: Header {
                version: 2,
                sequence_number: m.seq(missing),
                timestamp: m.stamp,
                ssrc,
                payload_type,
                marker: m.last_marker && missing + 1 == m.count,
                ..Default::default()
            },
            payload: payload.into(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(first: u16, count: u16, nal: u8) -> Vec<Packet> {
        (0..count)
            .map(|i| Packet {
                header: Header {
                    timestamp: 100,
                    sequence_number: first.wrapping_add(i),
                    marker: i + 1 == count,
                    payload_type: 98,
                    ssrc: 123,
                    ..Default::default()
                },
                payload: vec![nal; 10 + usize::from(i % 4)].into(),
            })
            .collect()
    }

    #[test]
    fn protects_reference_pictures_first_and_emits_repair_between_groups_of_originals() {
        let references = frame(65530, 40, 0x61);
        let disposable = frame(1, 20, 0x01);
        assert_eq!(
            Protection::Off
                .groups(&references, 50_000_000, VideoCodec::H264)
                .count(),
            0
        );
        assert_eq!(
            Protection::Reference
                .groups(&disposable, 50_000_000, VideoCodec::H264)
                .count(),
            0
        );
        assert_eq!(
            Protection::Strong
                .groups(&disposable, 50_000_000, VideoCodec::H264)
                .count(),
            2
        );
        assert_eq!(
            Protection::Reference
                .groups(&references, 50_000_000, VideoCodec::H264)
                .map(|g| g.after)
                .collect::<Vec<_>>(),
            [16, 32, 40]
        );
        assert_eq!(
            Protection::Strong
                .groups(&references, 50_000_000, VideoCodec::H264)
                .map(|g| g.after)
                .collect::<Vec<_>>(),
            [16, 16, 32, 32, 40, 40]
        );
        let first = Protection::Reference
            .groups(&references, 2_500_000, VideoCodec::H264)
            .next()
            .unwrap();
        assert_eq!(first.after, 2);
    }

    #[test]
    fn malformed_oversized_and_cross_picture_parity_is_discarded() {
        let mut rx = Decoder::new(None);
        let at = Instant::now();
        let lifetime = Duration::from_millis(16);
        let media = frame(65535, 2, 0x65);
        let parity = Protection::Reference
            .groups(&media, 50_000_000, VideoCodec::H264)
            .next()
            .unwrap()
            .encode();
        rx.remember(&media[0], at);
        for message in [vec![0; HEADER], vec![0; MAX_MESSAGE + 1]] {
            assert!(rx.parity(&message, 0, at, lifetime).is_none());
        }
        for (index, value) in [(3, 101), (6, 0), (6, 17), (7, 0xff), (8, 0xff)] {
            let mut corrupt = parity.clone();
            corrupt[index] = value;
            assert!(rx.parity(&corrupt, 0, at, lifetime).is_none());
        }
        let repaired = rx.parity(&parity, 0, at, lifetime).unwrap();
        assert_eq!(repaired.payload, media[1].payload);
        assert_eq!(
            (
                repaired.header.sequence_number,
                repaired.header.timestamp,
                repaired.header.marker
            ),
            (0, 100, true)
        );
        assert_eq!(
            (repaired.header.ssrc, repaired.header.payload_type),
            (123, 98)
        );
    }

    #[test]
    fn pending_parity_expires_and_far_future_or_stale_groups_cannot_move_the_receiver() {
        let mut rx = Decoder::new(None);
        let at = Instant::now();
        let lifetime = Duration::from_millis(16);
        let media = frame(10, 3, 0x65);
        rx.remember(&media[0], at);
        let parity = Protection::Reference
            .groups(&media, 50_000_000, VideoCodec::H264)
            .next()
            .unwrap()
            .encode();
        assert!(rx.parity(&parity, 11, at, lifetime).is_none());
        assert_eq!(rx.pending.len(), 1);
        rx.remember(&media[1], at + lifetime);
        assert!(rx.after_media(11, 12, at + lifetime, lifetime).is_none());
        assert!(rx.pending.is_empty());
        assert!(rx.parity(&parity, 13, at + lifetime, lifetime).is_none());
        let far = frame(11 + HISTORY as u16, 1, 0x65);
        let message = Protection::Strong
            .groups(&far, 50_000_000, VideoCodec::H264)
            .next()
            .unwrap()
            .encode();
        assert!(rx.parity(&message, 11, at, lifetime).is_none());
        assert!(rx.pending.is_empty());
    }
}
