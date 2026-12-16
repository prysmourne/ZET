//! Ten-millisecond CBR Opus. A consecutive block carries the preceding block
//! as well. This repairs one lost datagram within the existing playout window,
//! without adding a timer, a retransmission round trip or another decoder.
use super::{Link, OPUS};
use crate::{
    audio::{FRAMES, PACKET_BYTES},
    rtc::opus,
};
use bytes::Bytes;
use webrtc::rtp::{header::Header, packet::Packet};

const HEADER: usize = 7;

#[derive(Default)]
pub(crate) struct Sender {
    previous: Bytes,
}

impl Sender {
    pub async fn send(&mut self, link: &Link, packet: &Packet) -> std::io::Result<()> {
        let p = &packet.header;
        let mut buf = [0; HEADER + PACKET_BYTES * 2];
        buf[..2].copy_from_slice(&p.sequence_number.to_be_bytes());
        buf[2..6].copy_from_slice(&p.timestamp.to_be_bytes());
        buf[6] = u8::from(p.marker);
        if packet.payload.len() != PACKET_BYTES {
            return Err(std::io::Error::other("Unexpected Opus block size"));
        }
        let mut len = HEADER + PACKET_BYTES;
        buf[HEADER..len].copy_from_slice(&packet.payload);
        if !p.marker && !self.previous.is_empty() {
            buf[len..].copy_from_slice(&self.previous);
            len += PACKET_BYTES;
        }
        // A blocked write is not a network loss. Waiting for the *next*
        // redundant packet would lose this block at a discontinuity or during
        // fallback. Retry on this independent task, then pass it to RTP.
        let mut wire = [0; super::MTU];
        let n = link.tx.seal(OPUS, &buf[..len], &mut wire)?;
        match link.socket.try_send_to(&wire[..n], link.peer) {
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                tokio::time::timeout(
                    std::time::Duration::from_millis(5),
                    link.socket.send_to(&wire[..n], link.peer),
                )
                .await??;
            }
            result => {
                result?;
            }
        }
        self.previous = packet.payload.clone();
        Ok(())
    }
}

#[derive(Default)]
pub(crate) struct Receiver {
    newest: Option<u16>,
    mask: u64,
}

impl Receiver {
    // Primary, redundant and reordered packets share one short history. Never
    // enqueue the same timestamp twice, including across a sequence wrap.
    fn admit(&mut self, seq: u16) -> bool {
        let newest = self.newest.get_or_insert(seq);
        let advance = seq.wrapping_sub(*newest) as i16;
        if advance > 0 {
            self.mask = self.mask.checked_shl(advance as u32).unwrap_or(0);
            *newest = seq;
        }
        let distance = newest.wrapping_sub(seq);
        if distance >= 64 {
            return false;
        }
        let bit = 1u64 << distance;
        if self.mask & bit != 0 {
            return false;
        }
        self.mask |= bit;
        true
    }

    pub fn push(&mut self, data: &[u8], mut play: impl FnMut(Packet)) -> bool {
        let Some((head, body)) = data.split_first_chunk::<HEADER>() else {
            return false;
        };
        if !(body.len() == PACKET_BYTES || body.len() == 2 * PACKET_BYTES && head[6] == 0)
            || head[6] > 1
        {
            return false;
        }
        let seq = u16::from_be_bytes(head[..2].try_into().unwrap());
        let timestamp = u32::from_be_bytes(head[2..6].try_into().unwrap());
        let packet = |sequence_number, timestamp, payload: &[u8], marker| Packet {
            header: Header {
                version: 2,
                payload_type: opus::PAYLOAD_TYPE,
                sequence_number,
                timestamp,
                marker,
                ..Default::default()
            },
            payload: Bytes::copy_from_slice(payload),
        };
        let (current, previous) = body.split_at(PACKET_BYTES);
        let repaired = !previous.is_empty() && self.admit(seq.wrapping_sub(1));
        if repaired {
            play(packet(
                seq.wrapping_sub(1),
                timestamp.wrapping_sub(FRAMES as u32),
                previous,
                false,
            ));
        }
        if self.admit(seq) {
            play(packet(seq, timestamp, current, head[6] == 1));
        }
        repaired
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn one_gap_repairs_before_playout_without_duplicates_across_both_wraps() {
        let mut receiver = Receiver::default();
        let mut played = Vec::new();
        let mut send = |seq: u16, stamp: u32, prev| {
            let mut buf = vec![0; HEADER + if prev { 2 } else { 1 } * PACKET_BYTES];
            buf[..2].copy_from_slice(&seq.to_be_bytes());
            buf[2..6].copy_from_slice(&stamp.to_be_bytes());
            receiver.push(&buf, |p| {
                played.push((p.header.sequence_number, p.header.timestamp))
            })
        };
        assert!(!send(65534, u32::MAX - 959, false));
        assert!(send(0, 0, true));
        assert!(!send(65535, u32::MAX - 479, true));
        assert!(!send(1, 480, true));
        assert_eq!(
            played,
            vec![
                (65534, u32::MAX - 959),
                (65535, u32::MAX - 479),
                (0, 0),
                (1, 480)
            ]
        );
    }
}
