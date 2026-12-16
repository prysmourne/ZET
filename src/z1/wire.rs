use ring::aead::{Aad, LessSafeKey, Nonce};
use std::io;
use std::sync::atomic::{AtomicU32, Ordering};

pub(crate) const MAGIC: &[u8] = b"Z1\x01";
pub(crate) const HELLO: u8 = 1;
pub(crate) const CHALLENGE: u8 = 2;
pub(crate) const READY: u8 = 3;
pub(crate) const PING: u8 = 4;
pub(crate) const PONG: u8 = 5;
pub(crate) const VIDEO: u8 = 6;
pub(crate) const LAST: u8 = 7;
pub(crate) const RESEND: u8 = 8;
pub(crate) const NACK: u8 = 9;
pub(crate) const PARITY: u8 = 10;
pub(crate) const OPUS: u8 = 11;
pub(crate) const MOTION: u8 = 12;
pub(crate) const FEEDBACK: u8 = 13;
pub(crate) const END: u8 = 14;
pub(crate) const BOUNDARY: u8 = 15;
pub(crate) const PRESSURE: u8 = 16;
// In a VIDEO header only, this replaces the 0..=2 imminent-tail count.
pub(crate) const PACED_CONTINUATION: u8 = 0x40;

pub(crate) const MAX_NACK: usize = 32;
pub(crate) const MAX_AU: usize = 16 * 1024 * 1024;
const _: () = assert!(MAX_AU.div_ceil(PART) <= u16::MAX as usize);
pub(crate) const MTU: usize = 1200;
const HEADER: usize = 8;
const TAG: usize = 16;
pub(crate) const OVERHEAD: usize = HEADER + TAG;
pub(crate) const MAX_DATA: usize = MTU - OVERHEAD;
pub(crate) const PART_HEADER: usize = 19;
pub(crate) const PART: usize = MAX_DATA - PART_HEADER;

pub(crate) struct Seal {
    key: LessSafeKey,
    next: AtomicU32,
}

fn nonce(sequence: u32) -> Nonce {
    let mut bytes = [0; 12];
    bytes[8..].copy_from_slice(&sequence.to_be_bytes());
    Nonce::assume_unique_for_key(bytes)
}

impl Seal {
    pub fn new(key: LessSafeKey) -> Self {
        Self {
            key,
            next: AtomicU32::new(1),
        }
    }

    pub fn seal(&self, kind: u8, data: &[u8], packet: &mut [u8; MTU]) -> io::Result<usize> {
        self.seal_parts(kind, &[], data, packet)
    }

    pub fn seal_parts(
        &self,
        kind: u8,
        meta: &[u8],
        data: &[u8],
        packet: &mut [u8; MTU],
    ) -> io::Result<usize> {
        if data.len().saturating_add(meta.len()) > MAX_DATA {
            return Err(io::Error::other("Z1 packet too large"));
        }
        // All writers share this counter, including retries. Keys are ephemeral
        // and directional. Never wrap or reuse a nonce, even on a failed write.
        let seq = self
            .next
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
            .map_err(|_| io::Error::other("Z1 packet limit reached"))?;
        let (header, buf) = packet.split_at_mut(HEADER);
        header[..3].copy_from_slice(MAGIC);
        header[3] = kind;
        header[4..].copy_from_slice(&seq.to_be_bytes());
        let (plain, tail) = buf.split_at_mut(meta.len() + data.len());
        plain[..meta.len()].copy_from_slice(meta);
        plain[meta.len()..].copy_from_slice(data);
        let tag = self
            .key
            .seal_in_place_separate_tag(nonce(seq), Aad::from(&*header), plain)
            .map_err(|_| io::Error::other("Cannot encrypt Z1 packet"))?;
        tail[..TAG].copy_from_slice(tag.as_ref());
        Ok(OVERHEAD + plain.len())
    }
}

const WINDOW: usize = 2048;

pub(crate) struct Open {
    key: LessSafeKey,
    high: u32,
    seen: Box<[u32; WINDOW]>,
}

impl Open {
    pub fn new(key: LessSafeKey) -> Self {
        Self {
            key,
            high: 0,
            seen: Box::new([0; WINDOW]),
        }
    }

    pub fn open<'a>(&mut self, packet: &'a mut [u8]) -> Option<(u8, &'a [u8])> {
        if !(OVERHEAD..=MTU).contains(&packet.len()) || !packet.starts_with(MAGIC) {
            return None;
        }
        let (header, data) = packet.split_at_mut(HEADER);
        let seq = u32::from_be_bytes(header[4..].try_into().unwrap());
        let slot = &mut self.seen[seq as usize % WINDOW];
        if seq == 0 || self.high.saturating_sub(seq) >= WINDOW as u32 || *slot == seq {
            return None;
        }
        let plain = self
            .key
            .open_in_place(nonce(seq), Aad::from(&*header), data)
            .ok()?;
        // Never allow an unauthenticated datagram to advance the replay window.
        self.high = self.high.max(seq);
        *slot = seq;
        Some((header[3], plain))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Part {
    pub frame: u32,
    pub index: u16,
    pub timestamp: u32,
    pub bytes: u32,
    pub sent_us: u32,
    pub group: u8,
}

impl Part {
    pub fn header(self) -> [u8; PART_HEADER] {
        let mut h = [0; PART_HEADER];
        h[..4].copy_from_slice(&self.frame.to_be_bytes());
        h[4..6].copy_from_slice(&self.index.to_be_bytes());
        h[6..10].copy_from_slice(&self.timestamp.to_be_bytes());
        h[10..14].copy_from_slice(&self.bytes.to_be_bytes());
        h[14..18].copy_from_slice(&self.sent_us.to_be_bytes());
        h[18] = self.group;
        h
    }

    pub fn parse(data: &[u8]) -> Option<(Self, &[u8])> {
        let (h, payload) = data.split_at_checked(PART_HEADER)?;
        let part = Self {
            frame: u32::from_be_bytes(h[..4].try_into().unwrap()),
            index: u16::from_be_bytes(h[4..6].try_into().unwrap()),
            timestamp: u32::from_be_bytes(h[6..10].try_into().unwrap()),
            bytes: u32::from_be_bytes(h[10..14].try_into().unwrap()),
            sent_us: u32::from_be_bytes(h[14..18].try_into().unwrap()),
            group: h[18],
        };
        Some((part, payload))
    }
}

pub(crate) fn xor(dst: &mut [u8], src: &[u8]) {
    for (out, byte) in dst.iter_mut().zip(src) {
        *out ^= byte;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::aead::{CHACHA20_POLY1305, UnboundKey};

    #[test]
    fn short_packets_and_exhausted_sequences_never_produce_a_frame_or_wrap() {
        let key = || LessSafeKey::new(UnboundKey::new(&CHACHA20_POLY1305, &[0; 32]).unwrap());
        let tx = Seal::new(key());
        let mut rx = Open::new(key());
        let mut packet = [0; MTU];
        assert!(tx.seal(VIDEO, &[0; MAX_DATA + 1], &mut packet).is_err());
        tx.next.store(u32::MAX - 1, Ordering::Relaxed);
        let n = tx.seal(VIDEO, &[11; MAX_DATA], &mut packet).unwrap();
        assert_eq!(n, MTU);
        for length in 0..=OVERHEAD {
            assert!(rx.open(&mut packet[..length].to_vec()).is_none());
        }
        assert_eq!(rx.open(&mut packet).unwrap().1, &[11; MAX_DATA]);
        for _ in 0..2 {
            assert!(tx.seal(RESEND, b"x", &mut packet).is_err());
            assert_eq!(tx.next.load(Ordering::Relaxed), u32::MAX);
        }
    }
}
