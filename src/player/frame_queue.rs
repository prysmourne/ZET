//! Codec configuration and reference continuity while a decoder is blocked.
use crate::video_codec::{MAX_SPARE, VideoCodec};
use std::collections::VecDeque;

pub(super) const MAX_FRAME: usize = 16 * 1024 * 1024; // Same as the RTP assembler.

/// A blocked decoder can keep at most two access units. Keep codec parameters
/// from a superseded unit alongside the next random-access picture.
pub(super) struct FrameQueue {
    codec: VideoCodec,
    pub(super) frames: VecDeque<(Vec<u8>, u32)>,
    #[cfg(target_os = "macos")]
    pub(super) initial_parameters: Option<Vec<u8>>,
    spare: Vec<u8>,
    need_idr: bool,
    skip_rasl: bool,
    pub(super) dropped: u64,
    pub(super) closed: bool,
}

impl FrameQueue {
    pub(super) fn new(codec: VideoCodec) -> Self {
        Self {
            codec,
            frames: VecDeque::with_capacity(2),
            #[cfg(target_os = "macos")]
            initial_parameters: None,
            spare: Vec::new(),
            need_idr: false,
            skip_rasl: false,
            dropped: 0,
            closed: false,
        }
    }

    // Called under the consumer's next dequeue lock, after submission finishes.
    pub(super) fn recycle(&mut self, mut bytes: Vec<u8>) {
        if bytes.capacity() <= MAX_SPARE && bytes.capacity() > self.spare.capacity() {
            bytes.clear();
            self.spare = bytes;
        }
    }

    #[cfg(test)]
    pub(super) fn push(&mut self, stamp: u32, bytes: &[u8]) -> bool {
        self.enqueue(stamp, &mut bytes.to_vec())
    }

    pub(super) fn full(&self) -> bool {
        self.frames.len() == 2
    }

    pub(super) fn enqueue(&mut self, stamp: u32, bytes: &mut Vec<u8>) -> bool {
        if self.closed {
            return false;
        }
        // The real IDR carries its own parameter sets. A slow decoder
        // must never give up a picture slot to a redundant warmup.
        #[cfg(target_os = "macos")]
        self.initial_parameters.take();
        let full = self.full();
        if !full && !self.need_idr && !self.skip_rasl {
            let mut frame = std::mem::replace(bytes, std::mem::take(&mut self.spare));
            // Geometric growth during RTP assembly can exceed the slot budget.
            if frame.capacity() > MAX_FRAME {
                frame.shrink_to_fit();
            }
            self.frames.push_back((frame, stamp));
            return false;
        }

        let bytes = bytes.as_slice();
        let Some((picture, parameters)) = recovery_parts(self.codec, bytes) else {
            self.need_idr = true;
            return true;
        };
        let intra = picture.is_some_and(|kind| is_intra(self.codec, kind));
        let discard_leading = self.skip_rasl && matches!(picture, Some(8 | 9));
        let next = if discard_leading || picture.is_some() && !intra && (full || self.need_idr) {
            self.need_idr |= !discard_leading;
            self.dropped += 1;
            if parameters.is_empty() {
                return self.need_idr;
            }
            // A later IDR can reference parameter sets sent alongside a dropped slice.
            &parameters[..]
        } else if full && picture.is_none() && parameters.is_empty() {
            // Standalone AUD, SEI or filler must not evict a queued picture.
            return self.need_idr;
        } else {
            bytes
        };

        if full {
            let (tail, previous_stamp) = self.frames.back_mut().unwrap();
            let previous = recovery_parts(self.codec, tail)
                .filter(|(_, headers)| headers.len() + next.len() <= MAX_FRAME);
            let Some((old_picture, mut headers)) = previous else {
                self.dropped += u64::from(intra);
                self.need_idr = true;
                return true;
            };
            // Prepend the superseded AU's parameter sets in their original order.
            headers.extend_from_slice(next);
            *tail = headers;
            *previous_stamp = stamp;
            self.dropped += u64::from(old_picture.is_some());
            self.need_idr |= old_picture.is_some();
        } else {
            self.frames.push_back((next.to_vec(), stamp));
        }
        if intra {
            // HEVC RASL pictures following a recovery CRA may reference pre-gap frames.
            self.skip_rasl = self.codec == VideoCodec::H265
                && (matches!(picture, Some(16..=18)) || picture == Some(21) && self.need_idr);
            self.need_idr = false;
        } else if picture.is_some_and(|kind| !(6..=9).contains(&kind)) {
            self.skip_rasl = false;
        }
        self.need_idr
    }
}

fn nal_type(codec: VideoCodec, nal: &[u8]) -> u8 {
    match codec {
        VideoCodec::H264 => nal[0] & 31,
        VideoCodec::H265 => (nal[0] >> 1) & 63,
    }
}

fn is_intra(codec: VideoCodec, kind: u8) -> bool {
    match codec {
        VideoCodec::H264 => kind == 5,
        VideoCodec::H265 => (16..=21).contains(&kind),
    }
}

fn is_picture(codec: VideoCodec, kind: u8) -> bool {
    match codec {
        VideoCodec::H264 => (1..=5).contains(&kind),
        VideoCodec::H265 => kind <= 31,
    }
}

#[cfg(not(target_os = "macos"))]
pub(super) fn slice_kind(codec: VideoCodec, nal: &[u8]) -> (bool, bool) {
    let kind = nal_type(codec, nal);
    (is_picture(codec, kind), is_intra(codec, kind))
}

// Only inspected under backpressure or while recovering a reference chain.
fn recovery_parts(codec: VideoCodec, bytes: &[u8]) -> Option<(Option<u8>, Vec<u8>)> {
    let mut picture = None;
    let mut parameters = Vec::new();
    visit_nals(bytes, |nal| {
        let kind = nal_type(codec, nal);
        if is_picture(codec, kind) {
            picture.get_or_insert(kind);
        }
        let parameter_set = match codec {
            VideoCodec::H264 => matches!(kind, 7 | 8 | 13 | 15),
            VideoCodec::H265 => matches!(kind, 32..=34),
        };
        if parameter_set {
            parameters.extend_from_slice(&(nal.len() as u32).to_be_bytes());
            parameters.extend_from_slice(nal);
        }
    })
    .then_some((picture, parameters))
}

fn visit_nals(mut input: &[u8], mut visit: impl FnMut(&[u8])) -> bool {
    while !input.is_empty() {
        let Some((len, tail)) = input.split_first_chunk::<4>() else {
            return false;
        };
        let Some((nal, rest)) = tail.split_at_checked(u32::from_be_bytes(*len) as usize) else {
            return false;
        };
        if nal.is_empty() {
            return false;
        }
        visit(nal);
        input = rest;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packets(q: &FrameQueue) -> Vec<&[u8]> {
        q.frames.iter().map(|(bytes, _)| bytes.as_slice()).collect()
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn pending_decoder_warmup_never_displaces_the_first_two_pictures() {
        let mut q = FrameQueue::new(VideoCodec::H264);
        q.initial_parameters = Some(vec![0, 0, 0, 2, 0x67, 1]);
        let idr = [0, 0, 0, 2, 0x65, 1];
        let delta = [0, 0, 0, 2, 0x41, 2];
        assert!(!q.push(0, &idr));
        assert!(q.initial_parameters.is_none());
        assert!(!q.push(1500, &delta));
        assert_eq!(packets(&q), [&idr, &delta]);
        assert_eq!(q.dropped, 0);
    }

    #[test]
    fn normal_delivery_exchanges_buffers_without_copying_or_retaining_large_allocations() {
        let mut q = FrameQueue::new(VideoCodec::H264);
        let mut assembled = Vec::new();
        let mut recycled = None;
        for stamp in 0..8 {
            let packet = [0, 0, 0, 2, 0x41, stamp as u8];
            assembled.extend_from_slice(&packet);
            let original = assembled.as_ptr();
            assert!(!q.enqueue(stamp, &mut assembled));
            let (frame, time) = q.frames.pop_front().unwrap();
            assert_eq!(frame.as_ptr(), original);
            assert_eq!(frame, packet);
            assert_eq!(time, stamp);
            assert!(assembled.is_empty());
            if let Some(previous) = recycled {
                assert_eq!(assembled.as_ptr(), previous);
            }
            recycled = Some(original);
            q.recycle(frame);
        }
        q.recycle(Vec::with_capacity(MAX_SPARE + 1));
        assert_eq!(Some(q.spare.as_ptr()), recycled);
    }

    #[test]
    fn congestion_preserves_queued_references_and_resumes_on_an_idr() {
        let mut q = FrameQueue::new(VideoCodec::H264);
        let idr = [0, 0, 0, 1, 0x65];
        let p = [0, 0, 0, 1, 0x41];
        let pps = [0, 0, 0, 1, 0x68];
        assert!(!q.push(0, &idr));
        assert!(!q.push(0, &p));
        assert!(q.push(0, &p));
        assert_eq!(
            q.frames.pop_front().map(|f| f.0).as_deref(),
            Some(idr.as_slice())
        );
        assert!(q.push(0, &p));
        assert_eq!(
            q.frames.pop_front().map(|f| f.0).as_deref(),
            Some(p.as_slice())
        );
        assert!(q.push(0, &pps));
        assert!(!q.push(0, &idr));
        assert_eq!(q.dropped, 2);
        assert_eq!(packets(&q), [pps.to_vec(), idr.to_vec()]);
    }

    #[test]
    fn an_idr_replaces_queued_pictures_when_the_queue_is_full() {
        let mut q = FrameQueue::new(VideoCodec::H264);
        let idr = [0, 0, 0, 1, 0x65];
        let p = [0, 0, 0, 1, 0x41];
        let pps = [0, 0, 0, 1, 0x68];
        assert!(!q.push(0, &pps));
        assert!(!q.push(0, &p));
        assert!(!q.push(0, &idr));
        assert_eq!(q.dropped, 1);
        assert_eq!(packets(&q), [pps.to_vec(), idr.to_vec()]);
    }

    #[test]
    fn replacing_a_queued_picture_preserves_the_recovery_timestamp() {
        let mut q = FrameQueue::new(VideoCodec::H264);
        let unit = |kind| [0, 0, 0, 1, kind];
        q.push(11, &unit(0x41));
        q.push(12, &[unit(0x68), unit(0x41)].concat());
        assert!(!q.push(14, &unit(0x65)));
        assert_eq!(
            q.frames.back(),
            Some(&([unit(0x68), unit(0x65)].concat(), 14))
        );
    }

    #[test]
    fn hevc_recovery_retains_headers_and_waits_for_an_irap_picture() {
        let mut queue = FrameQueue::new(VideoCodec::H265);
        let packet = |kind: u8| [0, 0, 0, 2, kind << 1, 1];
        assert!(!queue.push(0, &packet(19)));
        assert!(!queue.push(0, &packet(1)));
        assert!(queue.push(0, &packet(1)));
        queue.frames.clear();
        assert!(queue.push(0, &packet(32)));
        assert!(queue.push(0, &packet(1)));
        assert!(!queue.push(0, &packet(20)));
        assert_eq!(packets(&queue), [packet(32).to_vec(), packet(20).to_vec()]);
    }

    #[test]
    fn a_full_queue_keeps_parameter_sets_and_admits_the_recovery_picture() {
        for (codec, config, inter, intra) in [
            (VideoCodec::H264, 0x67, 0x41, 0x65),
            (VideoCodec::H265, 33 << 1, 1 << 1, 19 << 1),
        ] {
            let packet = |kind: u8| [0, 0, 0, 2, kind, 1];
            let mut q = FrameQueue::new(codec);
            let frame = packet(inter);
            let config = packet(config);
            let intra = packet(intra);
            q.push(0, &frame);
            q.push(0, &[config, frame].concat());
            assert!(q.push(0, &frame));
            assert!(!q.push(0, &intra));
            assert_eq!(q.dropped, 2);
            assert_eq!(packets(&q), [frame.to_vec(), [config, intra].concat()]);
        }
    }

    #[test]
    fn consecutive_headers_and_a_keyframe_fit_in_two_slots() {
        let mut q = FrameQueue::new(VideoCodec::H265);
        let packet = |kind: u8| [0, 0, 0, 2, kind << 1, 1];
        let (vps, sps, pps, intra) = (packet(32), packet(33), packet(34), packet(20));
        for bytes in [&vps, &sps, &pps, &intra] {
            assert!(!q.push(0, bytes));
        }
        assert_eq!(packets(&q), [vps.to_vec(), [sps, pps, intra].concat()]);
        assert_eq!(q.dropped, 0);
    }

    #[test]
    fn discarded_pictures_keep_their_new_parameter_sets_on_both_sides_of_a_drain() {
        let mut q = FrameQueue::new(VideoCodec::H264);
        let packet = |kind: u8| [0, 0, 0, 1, kind];
        let (p, sps, pps, idr) = (packet(0x41), packet(0x67), packet(0x68), packet(0x65));
        q.push(0, &p);
        q.push(0, &p);
        assert!(!q.push(0, &packet(9))); // AUD alone preserves both queued pictures.
        assert_eq!(q.dropped, 0);
        assert!(q.push(0, &[sps, p].concat()));
        assert_eq!(q.frames.pop_front().map(|f| f.0), Some(p.to_vec()));
        assert!(q.push(0, &[pps, p].concat()));
        assert!(!q.push(0, &idr));
        assert_eq!(packets(&q), [sps.to_vec(), [pps, idr].concat()]);
        assert_eq!(q.dropped, 3);
    }

    #[test]
    fn local_hevc_cra_recovery_skips_only_undecodable_leading_frames() {
        let mut q = FrameQueue::new(VideoCodec::H265);
        let packet = |kind: u8| [0, 0, 0, 2, kind << 1, 1];
        q.push(0, &packet(1));
        q.push(0, &packet(1));
        assert!(!q.push(0, &packet(21))); // CRA replaces one reference in a full queue.
        q.frames.clear();
        assert!(!q.push(0, &packet(7))); // RADL
        assert!(!q.push(0, &packet(8))); // RASL
        assert!(!q.push(0, &packet(1)));
        assert_eq!(packets(&q), [packet(7).to_vec(), packet(1).to_vec()]);
        assert_eq!(q.dropped, 2);
        assert!(!q.skip_rasl);
    }

    #[test]
    fn headers_cannot_make_the_replacement_exceed_the_pipe_limit() {
        let mut q = FrameQueue::new(VideoCodec::H264);
        let parameter = [0, 0, 0, 1, 0x68];
        q.push(0, &parameter);
        q.push(0, &parameter);
        let mut idr = vec![0; MAX_FRAME];
        idr[..4].copy_from_slice(&((MAX_FRAME - 4) as u32).to_be_bytes());
        idr[4] = 0x65;
        assert!(q.push(0, &idr));
        assert_eq!(packets(&q), [parameter.to_vec(), parameter.to_vec()]);
        assert_eq!(q.dropped, 1);
    }
}
