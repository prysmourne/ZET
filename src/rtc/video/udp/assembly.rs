//! Bounded picture reorder, single-retry gap repair and staggered XOR parity.
//! A complete picture goes straight to the decoder. Only gaps start timers.
use super::{Output, Unit, VideoCodec};
use crate::{
    rtc::payload::annex_b,
    z1::{self, MAX_AU, MAX_NACK, PART, Part},
};
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

// Four frames can overtake one picture during a 16 ms gap at 240 Hz.
const MAX_PENDING: usize = 5;
const MAX_GROUPS: usize = 32;
const NACK_DELAY: Duration = Duration::from_millis(1);
const GAP: Duration = super::super::REORDER;

#[derive(Clone, Copy, PartialEq)]
enum Status {
    Missing,
    Requested,
    Present,
}

struct Parity {
    start: usize,
    end: usize,
    step: usize,
    bytes: Vec<u8>,
}

struct Recovery {
    index: u16,
    parity: bool,
}

struct Picture {
    id: u32,
    stamp: u32,
    first: Instant,
    progress: Instant,
    missing: usize,
    high: usize,
    scanned: usize,
    paced: bool,
    parts: Vec<Status>,
    bytes: Vec<u8>,
    parity: Vec<Parity>,
    nack: Option<Instant>,
    recovered: Vec<Recovery>,
}

impl Picture {
    fn new(info: Part, now: Instant, mut bytes: Vec<u8>) -> Self {
        let size = info.bytes as usize;
        let count = size.div_ceil(PART);
        bytes.resize(size, 0);
        Self {
            id: info.frame,
            stamp: info.timestamp,
            first: now,
            progress: now,
            missing: count,
            high: 0,
            scanned: 0,
            paced: false,
            bytes,
            parts: vec![Status::Missing; count],
            parity: Vec::new(),
            nack: None,
            recovered: Vec::new(),
        }
    }

    fn repair(&mut self, out: &mut impl Output) {
        let mut i = 0;
        while i < self.parity.len() {
            let group = &self.parity[i];
            let mut absent = (group.start..group.end)
                .step_by(group.step)
                .filter(|&p| self.parts[p] != Status::Present);
            let Some(missing) = absent.next() else {
                self.parity.swap_remove(i);
                continue;
            };
            if absent.next().is_some() {
                i += 1;
                continue;
            }
            let mut parity = self.parity.swap_remove(i);
            for p in (parity.start..parity.end).step_by(parity.step) {
                if p != missing {
                    z1::xor(
                        &mut parity.bytes,
                        &self.bytes[p * PART..self.bytes.len().min((p + 1) * PART)],
                    );
                }
            }
            let end = self.bytes.len().min((missing + 1) * PART);
            self.bytes[missing * PART..end].copy_from_slice(&parity.bytes[..end - missing * PART]);
            self.parts[missing] = Status::Present;
            self.missing -= 1;
            self.recovered.push(Recovery {
                index: missing as u16,
                parity: true,
            });
            out.fec_recovered();
        }
    }

    fn paced_tail(&self) -> bool {
        self.paced && self.high == self.parts.len() - self.missing
    }

    fn announce_end(&mut self, now: Instant) {
        if self.missing == 0 || self.high == self.parts.len() {
            return;
        }
        // An END or a newer picture can be the first evidence that a paced
        // tail was sent. Start its reorder window now, never retroactively.
        if self.paced_tail() {
            self.progress = now;
        }
        self.high = self.parts.len();
        self.nack.get_or_insert(now + NACK_DELAY);
    }

    fn insert(
        &mut self,
        kind: u8,
        part: Part,
        data: &[u8],
        now: Instant,
        out: &mut impl Output,
    ) -> bool {
        if self.stamp != part.timestamp || self.bytes.len() != part.bytes as usize {
            return false;
        }
        let index = usize::from(part.index);
        let before = self.missing;
        if kind == z1::END {
            self.announce_end(now);
            return true;
        } else if kind == z1::PARITY {
            let end = index + usize::from(part.group & 0x7f);
            if self.high == self.parts.len() - self.missing && end <= self.high {
                // The whole group is already here. No parity allocation needed.
                return true;
            }
            if self.parity.len() == MAX_GROUPS {
                return false;
            }
            self.parity.push(Parity {
                start: index,
                end,
                step: 1 + usize::from(part.group >> 7),
                bytes: data.to_vec(),
            });
            if self.paced_tail() && end > self.high {
                self.progress = now;
            }
            self.high = self.high.max(end);
        } else {
            if self.parts[index] == Status::Present {
                if kind != z1::RESEND {
                    self.recovered
                        .retain(|part| usize::from(part.index) != index);
                }
                return false;
            }
            if kind == z1::RESEND {
                if self.parts[index] == Status::Requested {
                    out.filled_after_nack();
                }
                self.recovered.push(Recovery {
                    index: part.index,
                    parity: false,
                });
            }
            self.bytes[index * PART..index * PART + data.len()].copy_from_slice(data);
            self.parts[index] = Status::Present;
            // The sender marks only the tail parts in the same paced burst.
            // A size alone does not mean the last packet has been sent yet.
            // Parity can arrive first and advance high past the original.
            self.paced |= part.group == z1::PACED_CONTINUATION;
            let hint = if part.group == z1::PACED_CONTINUATION {
                0
            } else {
                part.group
            };
            self.high = self.high.max(index + 1 + usize::from(hint));
            self.missing -= 1;
        }
        self.repair(out);
        if self.missing < before {
            self.progress = now;
        }
        if self.missing != 0 && self.high > self.parts.len() - self.missing {
            self.nack.get_or_insert(now + NACK_DELAY);
        }
        true
    }

    fn deadline(&self) -> Instant {
        // A 1 Mbit/s budget with stereo and repair can space full packets
        // more than 16 ms apart after parity. Never extend a known gap.
        if self.paced_tail() {
            self.progress + GAP * 3
        } else {
            self.progress + GAP
        }
    }

    fn ask(&mut self, limit: usize, now: Instant, request: &mut impl FnMut(u32, &[u16]) -> bool) {
        self.nack = None;
        let mut indices = [0; MAX_NACK];
        let mut n = 0;
        // Present and requested parts never revert to missing. Scan a large
        // paced IDR once, even when separate gaps are reported over time.
        let mut scanned = self.scanned;
        for (i, &status) in self.parts.iter().enumerate().take(limit).skip(self.scanned) {
            scanned = i + 1;
            if status == Status::Missing {
                indices[n] = i as u16;
                n += 1;
                if n == MAX_NACK {
                    break;
                }
            }
        }
        if n != 0 {
            if request(self.id, &indices[..n]) {
                for &index in &indices[..n] {
                    self.parts[usize::from(index)] = Status::Requested;
                }
            } else {
                self.nack = Some(now + NACK_DELAY);
                return;
            }
        }
        self.scanned = scanned;
    }
}

pub(super) struct Assembly {
    expected: u32,
    pending: VecDeque<Picture>,
    unit: Unit,
    spare: Vec<u8>,
    pub lost: u32,
    pub delivered: u32,
    confirmations: VecDeque<(Instant, u32, Recovery)>,
    requested_frame: Option<u32>,
}

impl Assembly {
    pub fn new(codec: VideoCodec) -> Self {
        Self {
            expected: 1,
            pending: VecDeque::new(),
            spare: Vec::new(),
            unit: Unit {
                codec,
                ..Default::default()
            },
            lost: 0,
            delivered: 0,
            confirmations: VecDeque::new(),
            requested_frame: None,
        }
    }

    fn loss(&mut self, count: u16, out: &mut impl Output) {
        self.lost = self.lost.saturating_add(u32::from(count));
        self.unit.synced = false;
        out.loss(count);
        out.recover();
    }

    fn pop(&mut self, out: &mut impl Output, now: Instant) {
        let picture = self.pending.pop_front().unwrap();
        if self.expected < picture.id {
            self.loss(
                (picture.id - self.expected).min(u32::from(u16::MAX)) as u16,
                out,
            );
        }
        self.expected = picture.id.saturating_add(1);
        if picture.missing != 0 {
            self.loss(picture.missing as u16, out);
        } else {
            self.unit.bytes.clear();
            self.unit.picture = None;
            if annex_b(&picture.bytes).is_some_and(|mut nals| nals.all(|nal| self.unit.nal(nal))) {
                if self
                    .unit
                    .emit(picture.stamp, now.duration_since(picture.first), out)
                {
                    self.delivered = picture.id;
                    // A retry or parity can beat a reordered original. Count
                    // a loss only if the original stays missing for one GAP.
                    for repair in picture.recovered {
                        if self.confirmations.len() >= 256 {
                            break;
                        }
                        self.confirmations
                            .push_back((now + GAP, picture.id, repair));
                    }
                }
            } else {
                self.unit.synced = false;
                out.recover();
            }
        }
        self.spare = picture.bytes;
    }

    pub fn push(
        &mut self,
        kind: u8,
        info: Part,
        payload: &[u8],
        now: Instant,
        out: &mut impl Output,
    ) -> bool {
        self.expire(now, out);
        if matches!(kind, z1::VIDEO | z1::LAST) && !self.confirmations.is_empty() {
            self.confirmations
                .retain(|(_, frame, repair)| *frame != info.frame || repair.index != info.index);
        }
        let size = info.bytes as usize;
        let index = usize::from(info.index);
        let count = size.div_ceil(PART);
        if info.frame < self.expected
            || info.frame == u32::MAX
            || size > MAX_AU
            || index >= count
            || (kind != z1::END && payload.len() != (size - index * PART).min(PART))
        {
            return false;
        }
        let span = usize::from(info.group & 0x7f);
        let valid = match kind {
            z1::PARITY => (1..=16).contains(&span) && index + span <= count,
            z1::VIDEO => {
                index + 1 < count
                    && (info.group == z1::PACED_CONTINUATION
                        || (info.group <= 2 && index + usize::from(info.group) < count))
            }
            z1::LAST => info.group == 0 && index + 1 == count,
            z1::END => info.group == 0 && index + 1 == count && payload.is_empty(),
            z1::RESEND => info.group == 0,
            _ => false,
        };
        if !valid {
            return false;
        }
        let at = if let Some(i) = self.pending.iter().position(|p| p.id == info.frame) {
            i
        } else {
            while self.pending.len() >= MAX_PENDING
                || self.pending.iter().map(|p| p.bytes.len()).sum::<usize>() + size > MAX_AU
            {
                self.pop(out, now);
                if info.frame < self.expected {
                    return false;
                }
            }
            let i = self.pending.partition_point(|p| p.id < info.frame);
            if i != 0 {
                self.pending[i - 1].announce_end(now);
            }
            let mut picture = Picture::new(info, now, std::mem::take(&mut self.spare));
            if i < self.pending.len() {
                picture.announce_end(now);
            }
            self.pending.insert(i, picture);
            i
        };
        if !self.pending[at].insert(kind, info, payload, now, out) {
            return false;
        }
        while self
            .pending
            .front()
            .is_some_and(|p| p.id == self.expected && p.missing == 0)
        {
            self.pop(out, now);
        }
        true
    }

    fn expire(&mut self, now: Instant, out: &mut impl Output) {
        let mut confirmed = 0;
        while self
            .confirmations
            .front()
            .is_some_and(|(at, ..)| now >= *at)
        {
            let (_, _, repair) = self.confirmations.pop_front().unwrap();
            self.lost = self.lost.saturating_add(1);
            confirmed += u16::from(repair.parity);
        }
        if confirmed != 0 {
            out.fec_confirmed(confirmed);
        }
        while let Some(first) = self.pending.front() {
            if first.id > self.expected {
                if now < first.first + GAP {
                    break;
                }
                // A missing preceding frame and a paced IDR have independent
                // deadlines. Regular progress must keep the IDR alive.
                let id = first.id;
                self.loss((id - self.expected).min(u32::from(u16::MAX)) as u16, out);
                self.expected = id;
                continue;
            }
            if first.missing != 0 && now < first.deadline() {
                break;
            }
            self.pop(out, now);
        }
    }

    pub fn poll(
        &mut self,
        now: Instant,
        out: &mut impl Output,
        can_retry: bool,
        mut request: impl FnMut(u32, &[u16]) -> bool,
    ) -> Option<Instant> {
        self.expire(now, out);
        let confirm = self.confirmations.front().map(|&(at, ..)| at);
        let Some(first) = self.pending.front() else {
            return confirm;
        };
        let late = first.id > self.expected;
        let mut next = if late {
            first.first + GAP
        } else {
            first.deadline()
        };
        if late && can_retry && self.requested_frame != Some(self.expected) {
            if now >= first.first + NACK_DELAY {
                if request(self.expected, &[0]) {
                    self.requested_frame = Some(self.expected);
                } else {
                    next = next.min(now + NACK_DELAY);
                }
            } else {
                next = next.min(first.first + NACK_DELAY);
            }
        }
        for frame in &mut self.pending {
            if can_retry && frame.nack.is_some_and(|at| at <= now) {
                frame.ask(frame.high, now, &mut request);
            }
            if can_retry && let Some(at) = frame.nack {
                next = next.min(at);
            }
        }
        Some(confirm.map_or(next, |t| t.min(next)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rtc::video::tests::Frames;

    const IDR: &[u8] = &[0, 0, 0, 1, 0x65, 12];
    const DELTA: &[u8] = &[0, 0, 0, 1, 0x41, 12];

    fn part(frame: u32, index: u16, size: usize) -> Part {
        Part {
            frame,
            index,
            timestamp: frame * 1500,
            bytes: size as u32,
            sent_us: 0,
            group: 0,
        }
    }

    fn picture(n: usize) -> Vec<u8> {
        let mut bytes = IDR.to_vec();
        bytes.resize(n, 42);
        bytes
    }

    fn expected(mut bytes: Vec<u8>) -> Vec<u8> {
        let size = (bytes.len() - 4) as u32;
        bytes[..4].copy_from_slice(&size.to_be_bytes());
        bytes
    }

    #[test]
    fn reorder_duplicates_invalid_lengths_and_a_complete_missing_picture() {
        let now = Instant::now();
        let mut out = Frames::default();
        let mut a = Assembly::new(VideoCodec::H264);
        let bytes = picture(PART * 2 + 5);
        let push = |a: &mut Assembly, out: &mut Frames, n: usize| {
            let payload = &bytes[n * PART..((n + 1) * PART).min(bytes.len())];
            a.push(
                if n == 2 { z1::LAST } else { z1::VIDEO },
                part(1, n as u16, bytes.len()),
                payload,
                now,
                out,
            )
        };
        assert!(!a.push(z1::LAST, part(1, 1, 1), IDR, now, &mut out));
        assert!(!a.push(z1::LAST, part(1, 0, MAX_AU + 1), IDR, now, &mut out));
        assert!(!a.push(z1::VIDEO, part(1, 0, bytes.len()), IDR, now, &mut out));
        assert!(push(&mut a, &mut out, 2));
        assert!(push(&mut a, &mut out, 1));
        assert!(!push(&mut a, &mut out, 1));
        assert!(out.frames.is_empty());
        assert!(push(&mut a, &mut out, 0));
        assert!(!push(&mut a, &mut out, 0));
        assert_eq!(out.frames, [expected(bytes)]);
        // Missing frame 2 must break the reference chain.
        a.push(z1::LAST, part(3, 0, DELTA.len()), DELTA, now, &mut out);
        a.poll(now + GAP, &mut out, false, |_, _| unreachable!());
        assert_eq!(out.lost, 1);
        assert_eq!(out.frames.len(), 1);
        a.push(z1::LAST, part(4, 0, IDR.len()), IDR, now + GAP, &mut out);
        assert_eq!(out.frames.len(), 2);
    }

    #[test]
    fn late_tail_cannot_extend_an_expired_gap() {
        let now = Instant::now();
        let mut out = Frames::default();
        let mut a = Assembly::new(VideoCodec::H264);
        let bytes = picture(PART + 1);
        a.push(
            z1::VIDEO,
            part(1, 0, bytes.len()),
            &bytes[..PART],
            now,
            &mut out,
        );
        assert!(!a.push(
            z1::LAST,
            part(1, 1, bytes.len()),
            &bytes[PART..],
            now + GAP,
            &mut out
        ));
        assert_eq!(out.lost, 1);
        assert!(out.frames.is_empty());
        assert_ne!(out.repairs, 0);
    }

    #[test]
    fn parity_pacing_does_not_expire_an_unannounced_part_or_extend_a_known_gap() {
        let now = Instant::now();
        let mut out = Frames::default();
        let mut a = Assembly::new(VideoCodec::H264);
        let bytes = picture(PART * 2 + 1);
        for n in 0..2 {
            a.push(
                z1::VIDEO,
                Part {
                    group: z1::PACED_CONTINUATION,
                    ..part(1, n as u16, bytes.len())
                },
                &bytes[n * PART..(n + 1) * PART],
                now,
                &mut out,
            );
        }
        let parity = Part {
            group: 2,
            ..part(1, 0, bytes.len())
        };
        a.push(z1::PARITY, parity, &[0; PART], now, &mut out);
        assert_eq!(
            a.poll(now + GAP, &mut out, true, |_, _| unreachable!()),
            Some(now + GAP * 3)
        );
        let end = now + Duration::from_millis(25);
        assert!(a.push(
            z1::LAST,
            part(1, 2, bytes.len()),
            &bytes[2 * PART..],
            end,
            &mut out
        ));
        assert_eq!(out.frames, [expected(bytes)]);
        assert_eq!(out.lost, 0);
    }

    #[test]
    fn idle_notice_recovers_a_completely_lost_update_without_a_following_frame() {
        let start = Instant::now();
        let mut out = Frames::default();
        let mut a = Assembly::new(VideoCodec::H264);
        let bytes = picture(PART + 1);
        let end = part(1, 1, bytes.len());
        assert!(a.push(z1::END, end, &[], start, &mut out));
        let mut asked = vec![];
        a.poll(start + NACK_DELAY, &mut out, true, |frame, parts| {
            assert_eq!(frame, 1);
            asked.extend_from_slice(parts);
            true
        });
        assert_eq!(asked, [0, 1]);
        for index in asked {
            let from = usize::from(index) * PART;
            a.push(
                z1::RESEND,
                part(1, index, bytes.len()),
                &bytes[from..(from + PART).min(bytes.len())],
                start + Duration::from_millis(10),
                &mut out,
            );
        }
        assert_eq!(out.frames, [expected(bytes)]);
        assert_eq!(a.delivered, 1);
        assert_eq!(out.repairs, 0);
    }

    #[test]
    fn late_evidence_of_a_paced_tail_gets_one_real_reorder_window() {
        let start = Instant::now();
        let end = start + Duration::from_millis(25);
        let bytes = picture(PART + 1);
        for overtake in [false, true] {
            let mut out = Frames::default();
            let mut a = Assembly::new(VideoCodec::H264);
            let first = Part {
                group: z1::PACED_CONTINUATION,
                ..part(1, 0, bytes.len())
            };
            let last = part(1, 1, bytes.len());
            assert!(a.push(z1::VIDEO, first, &bytes[..PART], start, &mut out));
            if overtake {
                assert!(a.push(z1::LAST, part(2, 0, DELTA.len()), DELTA, end, &mut out));
            } else {
                assert!(a.push(z1::END, last, &[], end, &mut out));
            }
            let mut asked = vec![];
            let next = a.poll(end + NACK_DELAY, &mut out, true, |id, missing| {
                assert_eq!(id, 1);
                asked.extend_from_slice(missing);
                true
            });
            assert_eq!(asked, [1]);
            assert_eq!(next, Some(end + GAP));
            a.push(z1::END, last, &[], end + NACK_DELAY * 2, &mut out);
            assert_eq!(
                a.poll(end + NACK_DELAY * 3, &mut out, true, |_, _| unreachable!()),
                Some(end + GAP)
            );
            assert!(a.push(
                z1::LAST,
                last,
                &bytes[PART..],
                end + NACK_DELAY * 4,
                &mut out
            ));
            assert_eq!(out.frames[0], expected(bytes.clone()));
            assert_eq!(out.lost, 0);
        }
    }

    #[test]
    fn parity_arriving_before_data_preserves_the_paced_continuation() {
        let start = Instant::now();
        let mut out = Frames::default();
        let mut a = Assembly::new(VideoCodec::H264);
        let bytes = picture(2 * PART + 1);
        let mut parity = bytes[..PART].to_vec();
        z1::xor(&mut parity, &bytes[PART..2 * PART]);
        let repair = Part {
            group: 2,
            ..part(1, 0, bytes.len())
        };
        let second = Part {
            group: z1::PACED_CONTINUATION,
            ..part(1, 1, bytes.len())
        };
        assert!(a.push(z1::PARITY, repair, &parity, start, &mut out));
        assert!(a.push(z1::VIDEO, second, &bytes[PART..2 * PART], start, &mut out));
        assert!(a.push(
            z1::LAST,
            part(1, 2, bytes.len()),
            &bytes[2 * PART..],
            start + Duration::from_millis(25),
            &mut out
        ));
        assert_eq!(out.frames, [expected(bytes)]);
        assert_eq!(out.lost, 0);
    }

    #[test]
    fn a_retry_that_overtakes_its_original_does_not_report_loss() {
        let now = Instant::now();
        for reordered in [true, false] {
            let mut out = Frames::default();
            let mut a = Assembly::new(VideoCodec::H264);
            let bytes = picture(PART + 1);
            let first = part(1, 0, bytes.len());
            let last = part(1, 1, bytes.len());
            a.push(z1::LAST, last, &bytes[PART..], now, &mut out);
            a.poll(now + NACK_DELAY, &mut out, true, |_, missing| {
                missing == [0]
            });
            a.push(
                z1::RESEND,
                first,
                &bytes[..PART],
                now + NACK_DELAY * 4,
                &mut out,
            );
            if reordered {
                a.push(
                    z1::VIDEO,
                    first,
                    &bytes[..PART],
                    now + NACK_DELAY * 5,
                    &mut out,
                );
            }
            a.poll(now + GAP * 2, &mut out, false, |_, _| unreachable!());
            assert_eq!(out.frames, [expected(bytes)]);
            assert_eq!(a.lost, u32::from(!reordered));
            assert_eq!(out.lost, 0);
        }
    }

    #[test]
    fn paced_continuation_does_not_extend_a_known_gap() {
        let now = Instant::now();
        let mut out = Frames::default();
        let mut a = Assembly::new(VideoCodec::H264);
        a.push(
            z1::VIDEO,
            Part {
                group: z1::PACED_CONTINUATION,
                ..part(1, 1, 3 * PART)
            },
            &[0; PART],
            now,
            &mut out,
        );
        a.poll(now + GAP, &mut out, false, |_, _| unreachable!());
        assert_eq!(out.lost, 2);
        assert!(out.frames.is_empty());
    }

    #[test]
    fn preceding_loss_does_not_expire_a_progressing_paced_idr() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut out = Frames::default();
        let mut a = Assembly::new(VideoCodec::H264);
        let bytes = picture(2 * PART + 1);
        a.push(
            z1::VIDEO,
            part(2, 0, bytes.len()),
            &bytes[..PART],
            at(0),
            &mut out,
        );
        a.push(
            z1::VIDEO,
            part(2, 1, bytes.len()),
            &bytes[PART..PART * 2],
            at(12),
            &mut out,
        );
        a.poll(at(16), &mut out, false, |_, _| unreachable!());
        a.push(
            z1::LAST,
            part(2, 2, bytes.len()),
            &bytes[2 * PART..],
            at(20),
            &mut out,
        );
        assert_eq!(out.lost, 1);
        assert_eq!(out.frames, [expected(bytes)]);
    }

    #[test]
    fn missing_tail_is_requested_only_after_a_burst_hint_or_next_picture() {
        let now = Instant::now();
        for hint in [0, 1] {
            let mut out = Frames::default();
            let mut a = Assembly::new(VideoCodec::H264);
            let bytes = picture(PART + 3);
            let first = Part {
                group: hint,
                ..part(1, 0, bytes.len())
            };
            a.push(z1::VIDEO, first, &bytes[..PART], now, &mut out);
            let mut sent = 0;
            a.poll(now + NACK_DELAY, &mut out, true, |_, _| {
                sent += 1;
                false
            });
            assert_eq!(sent, hint);
            a.push(
                z1::LAST,
                part(2, 0, DELTA.len()),
                DELTA,
                now + NACK_DELAY,
                &mut out,
            );
            let mut asked = vec![];
            for tick in 2..6 {
                a.poll(now + NACK_DELAY * tick, &mut out, true, |id, missing| {
                    assert_eq!(id, 1);
                    asked.extend_from_slice(missing);
                    true
                });
            }
            assert_eq!(asked, [1]);
            assert!(a.push(
                z1::RESEND,
                part(1, 1, bytes.len()),
                &bytes[PART..],
                now + NACK_DELAY * 6,
                &mut out
            ));
            assert_eq!(out.frames, [expected(bytes), expected(DELTA.to_vec())]);
        }
    }

    #[test]
    fn two_interleaved_recoveries_preserve_every_byte_and_ignore_late_originals() {
        let now = Instant::now();
        let mut out = Frames::default();
        let mut a = Assembly::new(VideoCodec::H264);
        let mut bytes = picture(PART * 5 + 13);
        for (i, b) in bytes.iter_mut().enumerate().skip(6) {
            *b = (i % 250 + 2) as u8;
        }
        for i in [0, 1, 4, 5] {
            a.push(
                if i == 5 { z1::LAST } else { z1::VIDEO },
                part(1, i as u16, bytes.len()),
                &bytes[i * PART..((i + 1) * PART).min(bytes.len())],
                now,
                &mut out,
            );
        }
        for start in 0..2 {
            let mut group = [0; PART];
            for payload in bytes.chunks(PART).skip(start).step_by(2) {
                z1::xor(&mut group, payload);
            }
            let info = Part {
                group: 0x80 | (6 - start) as u8,
                ..part(1, start as u16, bytes.len())
            };
            a.push(z1::PARITY, info, &group, now, &mut out);
        }
        assert_eq!(a.delivered, 1);
        assert_eq!(a.confirmations.len(), 2);
        // Only one original really disappeared. The other was reordered.
        assert!(!a.push(
            z1::VIDEO,
            part(1, 2, bytes.len()),
            &bytes[2 * PART..3 * PART],
            now + NACK_DELAY,
            &mut out
        ));
        assert_eq!(out.frames, [expected(bytes)]);
        a.poll(now + GAP, &mut out, false, |_, _| unreachable!());
        assert_eq!(a.lost, 1);
        assert_eq!(out.lost, 0);
    }

    #[test]
    fn mixed_hevc_prefix_widths_and_four_overtaking_pictures_keep_decode_order() {
        let mut out = Frames::default();
        let mut a = Assembly::new(VideoCodec::H265);
        let now = Instant::now();
        let hevc = [0, 0, 0, 1, 64, 1, 42, 0, 0, 1, 38, 1, 10];
        for i in [2, 3, 4, 5, 1] {
            a.push(z1::LAST, part(i, 0, hevc.len()), &hevc, now, &mut out);
        }
        assert_eq!(
            out.frames,
            vec![vec![0, 0, 0, 3, 64, 1, 42, 0, 0, 0, 3, 38, 1, 10]; 5]
        );
        assert_eq!(a.delivered, 5);
        assert_eq!(out.lost, 0);
    }
}
