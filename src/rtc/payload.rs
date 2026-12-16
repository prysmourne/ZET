//! Annex B to H.264 (RFC 6184) and single-stream HEVC (RFC 7798) RTP payloads.
use crate::video_codec::VideoCodec;
use bytes::{BufMut, Bytes, BytesMut};
use memchr::memchr_iter;
use webrtc::rtp::{Error, packetizer::Payloader};

pub(crate) fn hevc_kind(nal: &[u8]) -> Option<u8> {
    let [first, second, ..] = nal else {
        return None;
    };
    (first & 0x80 == 0 && second & 7 != 0).then_some((first >> 1) & 0x3f)
}

fn prefixes(frame: &[u8]) -> impl Iterator<Item = usize> + '_ {
    // Search for the uncommon terminator in bulk, then check its two
    // preceding zeros. Emulation-prevention bytes must remain untouched.
    memchr_iter(1, frame)
        .filter(|&i| i >= 2 && frame[i - 2] == 0 && frame[i - 1] == 0)
        .map(|i| i - 2)
}

fn nals(
    frame: &[u8],
    start: usize,
    prefixes: impl Iterator<Item = usize>,
) -> impl Iterator<Item = &[u8]> {
    let mut start = start;
    prefixes
        .chain(std::iter::once(frame.len()))
        .map(move |next| {
            // GStreamer can mix three- and four-byte prefixes. Keep zeros at
            // the end of the last NAL, including any CABAC padding.
            let mut end = next;
            if next != frame.len() {
                while end > start && frame[end - 1] == 0 {
                    end -= 1;
                }
            }
            let nal = &frame[start..end];
            start = next + 3;
            nal
        })
}

pub(crate) fn annex_b(frame: &[u8]) -> Option<impl Iterator<Item = &[u8]>> {
    let mut prefixes = prefixes(frame);
    let first = prefixes.next()?;
    if frame[..first].iter().any(|&b| b != 0) {
        return None;
    }
    Some(nals(frame, first + 3, prefixes))
}

#[derive(Clone, Debug)]
pub(crate) struct VideoPayloader(pub VideoCodec);

impl Payloader for VideoPayloader {
    fn payload(&mut self, mtu: usize, frame: &Bytes) -> Result<Vec<Bytes>, Error> {
        if frame.is_empty() {
            return Ok(Vec::new());
        }
        let mut prefixes = prefixes(frame);
        let first = prefixes.next();
        let start = match (self.0, first) {
            (VideoCodec::H264, _) if mtu <= 2 => return Err(Error::ErrBufferTooSmall),
            (VideoCodec::H264, None) => 0, // A single raw NAL is also valid.
            (VideoCodec::H265, Some(i)) if mtu > 3 && frame[..i].iter().all(|&b| b == 0) => i + 3,
            (VideoCodec::H265, _) => return Err(Error::ErrH265CorruptedPacket),
            (_, Some(i)) => i + 3,
        };
        let mut packets = Vec::with_capacity(frame.len().div_ceil(mtu));
        let mut nals = nals(frame, start, prefixes).peekable();

        while let Some(nal) = nals.next() {
            match self.0 {
                VideoCodec::H264 => {
                    let Some(&head) = nal.first() else { continue };
                    let ty = head & 31;
                    if matches!(ty, 9 | 12) {
                        // AUD and filler
                        continue;
                    }
                    // Pair adjacent SPS/PPS as STAP-A only if both fit. An
                    // isolated update or a larger pair must still be sent.
                    if ty == 7
                        && let Some(&pps) = nals.peek()
                        && pps.first().is_some_and(|b| b & 31 == 8)
                        && nal.len() + pps.len() + 5 <= mtu
                        && let (Ok(s), Ok(p)) = (u16::try_from(nal.len()), u16::try_from(pps.len()))
                    {
                        let mut pair = BytesMut::with_capacity(nal.len() + pps.len() + 5);
                        pair.put_u8(0x78);
                        pair.put_u16(s);
                        pair.extend_from_slice(nal);
                        pair.put_u16(p);
                        pair.extend_from_slice(pps);
                        packets.push(pair.freeze());
                        nals.next();
                    } else if nal.len() <= mtu {
                        packets.push(frame.slice_ref(nal));
                    } else {
                        fragment(&mut packets, mtu, &nal[1..], [(head & 0x60) | 28, ty]);
                    }
                }
                VideoCodec::H265 => {
                    let ty = hevc_kind(nal)
                        .filter(|&ty| ty < 48 && nal.len() > 2)
                        .ok_or(Error::ErrH265CorruptedPacket)?;
                    if nal.len() <= mtu {
                        packets.push(frame.slice_ref(nal));
                    } else {
                        // Keep both layer and temporal IDs, including on IDR_N_LP and CRA.
                        fragment(
                            &mut packets,
                            mtu,
                            &nal[2..],
                            [(nal[0] & 0x81) | (49 << 1), nal[1], ty],
                        );
                    }
                }
            }
        }
        Ok(packets)
    }

    fn clone_to(&self) -> Box<dyn Payloader + Send + Sync> {
        Box::new(self.clone())
    }
}

// Both codecs put the start/end bits in the last byte of the FU header.
fn fragment<const N: usize>(
    packets: &mut Vec<Bytes>,
    mtu: usize,
    data: &[u8],
    mut header: [u8; N],
) {
    let chunks = data.chunks(mtu - N);
    let last = chunks.len() - 1;
    let ty = header[N - 1];
    for (i, chunk) in chunks.enumerate() {
        header[N - 1] = ty
            | if i == 0 {
                0x80
            } else if i == last {
                0x40
            } else {
                0
            };
        let mut packet = BytesMut::with_capacity(chunk.len() + N);
        packet.extend_from_slice(&header);
        packet.extend_from_slice(chunk);
        packets.push(packet.freeze());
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
        let packets = VideoPayloader(VideoCodec::H265).payload(8, &au).unwrap();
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
                VideoPayloader(VideoCodec::H265)
                    .payload(1200, &Bytes::copy_from_slice(data))
                    .is_err()
            );
        }
    }
}
