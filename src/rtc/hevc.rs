//! RFC 7798 in single-stream transmission mode without decoding-order fields.
use bytes::{Bytes, BytesMut};
use memchr::memmem;
use webrtc::rtp::{Error, packetizer::Payloader};

pub(crate) fn kind(nal: &[u8]) -> Option<u8> {
    let [first, second, ..] = nal else {
        return None;
    };
    (first & 0x80 == 0 && second & 7 != 0).then_some((first >> 1) & 0x3f)
}

#[derive(Clone, Debug)]
pub(crate) struct HevcPayloader;

impl Payloader for HevcPayloader {
    fn payload(&mut self, mtu: usize, frame: &Bytes) -> Result<Vec<Bytes>, Error> {
        if frame.is_empty() {
            return Ok(Vec::new());
        }
        let mut prefixes = memmem::find_iter(frame, &[0, 0, 1]);
        let first = prefixes.next().ok_or(Error::ErrH265CorruptedPacket)?;
        if frame[..first].iter().any(|&b| b != 0) || mtu <= 3 {
            return Err(Error::ErrH265CorruptedPacket);
        }
        let mut packets = Vec::new();
        let mut start = first + 3;
        for next in prefixes.chain(std::iter::once(frame.len())) {
            // A four-byte start code's zero_byte precedes the three-byte
            // prefix. GStreamer can mix both forms in a single access unit.
            let mut end = next;
            if next != frame.len() {
                while end > start && frame[end - 1] == 0 {
                    end -= 1;
                }
            }
            let nal = frame.slice(start..end);
            let ty = kind(&nal)
                .filter(|&ty| ty < 48 && nal.len() > 2)
                .ok_or(Error::ErrH265CorruptedPacket)?;
            if nal.len() <= mtu {
                packets.push(nal);
            } else {
                // Preserve F, layer_id, temporal_id and the full original NAL
                // type, including IDR_N_LP (20) and CRA (21). rtp 0.14's
                // HEVC payloader drops type 20 and misses E on exact multiples.
                let mut fragments = nal[2..].chunks(mtu - 3).peekable();
                let mut flags = ty | 0x80;
                while let Some(fragment) = fragments.next() {
                    if fragments.peek().is_none() {
                        flags |= 0x40;
                    }
                    let mut packet = BytesMut::with_capacity(fragment.len() + 3);
                    packet.extend_from_slice(&[(nal[0] & 0x81) | (49 << 1), nal[1], flags]);
                    packet.extend_from_slice(fragment);
                    packets.push(packet.freeze());
                    flags = ty;
                }
            }
            start = next + 3;
        }
        Ok(packets)
    }

    fn clone_to(&self) -> Box<dyn Payloader + Send + Sync> {
        Box::new(self.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mixed_annex_b_preserves_all_types_and_marks_an_exact_final_fragment() {
        let au = Bytes::from_static(&[
            0, 0, 0, 1, 64, 1, 3, 0, 0, 1, 66, 1, 4, 0, 0, 0, 1, 68, 1, 5, 0, 0, 1, 41, 10, 1, 2,
            3, 4, 5, 6, 7, 8, 9, 10, 0, 0, 0, 1, 80, 1, 6,
        ]);
        let packets = HevcPayloader.payload(8, &au).unwrap();
        assert_eq!(packets.len(), 6);
        assert_eq!(packets[0].as_ref(), &[64, 1, 3]);
        assert_eq!(packets[1].as_ref(), &[66, 1, 4]);
        assert_eq!(packets[2].as_ref(), &[68, 1, 5]);
        assert_eq!(packets[3].as_ref(), &[99, 10, 0x94, 1, 2, 3, 4, 5]);
        assert_eq!(packets[4].as_ref(), &[99, 10, 0x54, 6, 7, 8, 9, 10]);
        assert_eq!(packets[5].as_ref(), &[80, 1, 6]);
        for data in [
            &[0, 0, 1, 40][..],
            &[0, 0, 1, 40, 0, 7],
            &[0, 0, 1, 98, 1, 7],
            &[40, 1, 9],
        ] {
            assert!(
                HevcPayloader
                    .payload(1200, &Bytes::copy_from_slice(data))
                    .is_err()
            );
        }
    }
}
