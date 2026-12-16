//! Direct authenticated viewer. The connected socket accepts packets only from
//! the endpoint approved in signaling. Only a verified challenge enables motion.
mod assembly;
#[cfg(all(feature = "qa", target_os = "macos"))]
mod trial;
#[cfg(all(feature = "qa", target_os = "macos"))]
pub(crate) use trial::{assembled, audio_captured, audio_played, encoded, report, setup};

use super::{Output, Unit, VideoCodec};
use crate::{
    rtc::Video,
    z1::{self, Link, MTU, Part, Viewer},
};
use assembly::Assembly;
use std::{
    sync::atomic::Ordering,
    time::{Duration, Instant},
};
use tokio::time;

const STARTUP_REPORT: Duration = Duration::from_millis(5);
const REPORT: Duration = Duration::from_millis(25);
const PROBE: Duration = Duration::from_millis(60);

// A 25 ms report period can be longer than the time it takes a newly
// constrained uplink to fill a router queue. Measure only consecutive
// full-size datagrams from the same burst. A single delayed read, a gap
// between pictures or an intentional pacing interval cannot trigger a cut.
#[derive(Default)]
struct Train {
    count: u32,
    elapsed_us: u32,
    growth_us: u32,
    longest_us: u32,
    second_us: u32,
    reported: Option<(Instant, u32)>,
}

impl Train {
    fn observe(&mut self, now: Instant, delta: u32, elapsed: Duration) -> Option<u32> {
        let us = elapsed.as_micros().min(u128::from(u32::MAX)) as u32;
        if delta > 1_000 || us > 40_000 {
            self.reset();
            return None;
        }
        // A single scheduling stall followed by an immediate read is not
        // a bottleneck. Otherwise count coalesced reads in the same burst:
        // resetting on every short gap hid a 12 Mbit/s link behind batching.
        if self.count == 1 && self.growth_us == 3_000 && us < delta + 750 {
            self.reset();
            return None;
        }
        self.count += 1;
        self.elapsed_us += us;
        self.second_us = self.second_us.max(self.longest_us.min(us));
        self.longest_us = self.longest_us.max(us);
        // Require independent evidence regardless of a single gap's size.
        self.growth_us = (self.growth_us + us.min(delta + 3_000)).saturating_sub(delta);
        if self.growth_us < 6_000 {
            return None;
        }
        // Even a long fast train can cross the threshold on one late
        // read. Require a second comparable gap. Batched reads can
        // still alternate long and short gaps.
        if self.longest_us > 2 * self.second_us {
            self.reset();
            return None;
        }
        let rate = u64::from(self.count) * MTU as u64 * 8_000_000 / u64::from(self.elapsed_us);
        self.reset();
        if self.reported.is_some_and(|(at, previous)| {
            now.duration_since(at) < Duration::from_millis(100) && rate * 2 >= u64::from(previous)
        }) {
            return None;
        }
        let rate = u32::try_from(rate).ok()?;
        self.reported = Some((now, rate));
        Some(rate)
    }

    fn reset(&mut self) {
        self.count = 0;
        self.elapsed_us = 0;
        self.growth_us = 0;
        self.longest_us = 0;
        self.second_us = 0;
    }
}

#[derive(Default)]
struct Delivery {
    train: Train,
    received: u32,
    lost: u32,
    last: Option<(Part, Instant)>,
    pairs: [Option<(Instant, u32)>; 3],
    new_pair: bool,
    interrupted: bool,
    growth_us: Option<i64>,
    interval_bytes: u64,
    interval_us: u64,
    run: u16,
    prefix_us: u64,
    burst_bytes: u64,
    burst_us: u64,
}

impl Delivery {
    fn packet(&mut self, part: Part, size: usize, now: Instant) -> Option<u32> {
        self.received += 1;
        let mut pressure = None;
        if let Some((previous, at)) = self.last {
            if (part.frame, part.index) <= (previous.frame, previous.index) {
                self.interrupted = true;
                return None;
            }
            let delta = part.sent_us.wrapping_sub(previous.sent_us);
            let elapsed = now.duration_since(at);
            let elapsed_us = elapsed.as_micros();
            // Subtract elapsed intervals only. Peer clocks need no synchronization.
            if delta < 300_000 && elapsed < Duration::from_millis(300) {
                *self.growth_us.get_or_insert(0) += elapsed_us as i64 - i64::from(delta);
                self.interval_bytes += size as u64;
                self.interval_us += elapsed_us as u64;
            }
            // Reading a batch from the kernel is not evidence that the path
            // exceeds the sender's own rate. Ignore paced gaps and reordering.
            let adjacent = !self.interrupted
                && previous.frame == part.frame
                && previous.index + 1 == part.index
                && delta <= 1_000;
            let consecutive = adjacent && size == z1::PART;
            if consecutive {
                pressure = self.train.observe(now, delta, elapsed);
            } else {
                self.train.reset();
            }
            // A tail hint on the first packet confirms the two or three
            // fragments were sent together. Take one gap per short picture.
            // Reject batched reads and bound even a full packet to 37 Mbit/s.
            let short = adjacent && part.index == 1 && matches!(previous.group, 1..=2);
            if short || (consecutive && previous.group == z1::PACED_CONTINUATION) {
                let rate = if short && elapsed_us < 100 {
                    0
                } else {
                    let floor = if short { 250 } else { 1_000 };
                    let micros = elapsed_us.max(u128::from(delta)).max(floor);
                    (size as u128 * 8_000_000 / micros) as u32
                };
                self.pairs.rotate_right(1);
                self.pairs[0] = Some((now, rate));
                self.new_pair = true;
            }
            // Wait for three consecutive full intervals in this report.
            // Separate short reads can reflect kernel batching at high FPS.
            if consecutive && previous.group != z1::PACED_CONTINUATION {
                let us = (elapsed_us as u64).max(u64::from(delta));
                self.run += 1;
                match self.run {
                    1 | 2 => self.prefix_us += us,
                    3 => {
                        self.burst_bytes += 3 * z1::PART as u64;
                        self.burst_us += self.prefix_us + us;
                    }
                    _ => {
                        self.burst_bytes += size as u64;
                        self.burst_us += us;
                    }
                }
            } else {
                self.run = 0;
                self.prefix_us = 0;
            }
        }
        self.interrupted = false;
        self.last = Some((part, now));
        if pressure.is_some() {
            // The alert precedes the next periodic report. Do not send an
            // estimate collected before the slowdown as new evidence.
            self.pairs = [None; 3];
            self.run = 0;
            self.prefix_us = 0;
            self.burst_bytes = 0;
            self.burst_us = 0;
            self.interval_bytes = 0;
            self.interval_us = 0;
        }
        pressure
    }

    fn growing_interval(&self) -> bool {
        self.burst_bytes == 0
            && self.growth_us.is_some_and(|us| us > z1::QUEUE_GROWTH_US)
            && self.interval_bytes >= 3 * z1::PART as u64
            && self.interval_us >= z1::QUEUE_GROWTH_US as u64
    }

    fn early_report(&self, part: Part) -> bool {
        // Check at a picture boundary so ordinary serialization inside
        // a picture does not shorten the report period.
        part.index == 0
            && part.bytes <= 4 * z1::PART as u32
            && self.interval_us >= 10_000
            && self.growing_interval()
    }

    fn capacity(&self) -> u32 {
        let rate =
            |bytes: u64, us: u64| (bytes * 8_000_000 / us.max(100)).min(1_000_000_000) as u32;
        if self.burst_bytes == 0 {
            // Short high-FPS pictures may never produce a full burst.
            // Count gaps between them only when the queue is growing.
            // The sender uses this rate to drain after two rising reports.
            if self.growing_interval() {
                return rate(self.interval_bytes, self.interval_us);
            }
            // At low rates the three samples span multiple 25 ms reports.
            // Trust only their slowest result, and expire it promptly.
            return match (self.last, self.pairs) {
                (Some((_, now)), [Some((_, a)), Some((_, b)), Some((oldest, c))])
                    if self.new_pair && now.duration_since(oldest) < Duration::from_millis(250) =>
                {
                    a.min(b).min(c)
                }
                _ => 0,
            };
        }
        rate(self.burst_bytes, self.burst_us)
    }

    fn send(&mut self, link: &Link, lost: u32) {
        self.lost = self.lost.saturating_add(lost);
        if self.received == 0 && self.lost == 0 {
            return;
        }
        let mut data = [0; 16];
        data[..4].copy_from_slice(&self.received.to_be_bytes());
        data[4..8].copy_from_slice(&self.lost.to_be_bytes());
        let growth = self
            .growth_us
            .and_then(|n| i32::try_from(n).ok())
            .unwrap_or(i32::MIN);
        data[8..12].copy_from_slice(&growth.to_be_bytes());
        data[12..].copy_from_slice(&self.capacity().to_be_bytes());
        if link.try_send(z1::FEEDBACK, &data).is_ok() {
            *self = Self {
                last: self.last,
                pairs: if self.lost == 0 {
                    self.pairs
                } else {
                    [None; 3]
                },
                interrupted: self.interrupted,
                train: std::mem::take(&mut self.train),
                ..Default::default()
            };
        }
    }
}

// A hardware decoder can open while the rest of the initial IDR is still
// in flight. Never send a partial parameter set or a slice to the player.
// The original picture keeps all its headers and follows the ordinary path.
#[cfg(any(test, target_os = "macos"))]
fn initial_parameters(codec: VideoCodec, first: &[u8]) -> Option<Vec<u8>> {
    let mut required: &[u8] = match codec {
        VideoCodec::H264 => &[7, 8],
        VideoCodec::H265 => &[32, 33, 34],
    };
    let mut sets = Unit {
        codec,
        ..Default::default()
    };
    let mut nals = crate::rtc::payload::annex_b(first)?.peekable();
    while let Some(nal) = nals.next() {
        // A later start code proves that the previous NAL is complete.
        nals.peek()?;
        let kind = match codec {
            VideoCodec::H264 => nal.first()? & 31,
            VideoCodec::H265 => crate::rtc::payload::hevc_kind(nal)?,
        };
        if kind == required[0] {
            if !sets.nal(nal) {
                return None;
            }
            required = &required[1..];
            if required.is_empty() {
                return Some(sets.bytes);
            }
        }
    }
    None
}

pub(in crate::rtc) async fn run(mut viewer: Viewer, codec: VideoCodec, out: &mut Video) {
    let path = &viewer.link;
    let state = out.0.clone();
    let mut assembly = Assembly::new(codec);
    let mut delivery = Delivery::default();
    let mut audio = z1::sound::Receiver::default();
    let mut buf = [0; MTU + 1];
    let mut next = Instant::now();
    let mut connected = false;
    let mut can_retry = true;
    while !state.ended.load(Ordering::Acquire) && !state.z1_fallback.load(Ordering::Acquire) {
        // A busy socket can keep try_recv ready for an entire IDR. Cooperate
        // with the runtime so input and playout still run under sustained load.
        tokio::task::consume_budget().await;
        let now = Instant::now();
        if now >= next {
            if connected {
                let stats = state.stats.lock().unwrap();
                can_retry = stats.z1_rtt_ms.or(stats.rtt_ms).is_none_or(|ms| ms < 15.);
                drop(stats);
                delivery.send(path, std::mem::take(&mut assembly.lost));
                next = now
                    + if assembly.delivered == 0
                        && delivery.last.is_some_and(|(part, _)| part.frame == 1)
                    {
                        STARTUP_REPORT
                    } else {
                        REPORT
                    };
            } else {
                let _ = path.try_send(z1::HELLO, &[0; 16]);
                next = now + PROBE;
            }
        }
        let due = assembly.poll(now, out, can_retry, |frame, missing| {
            let mut nack = [0; 4 + z1::MAX_NACK * 2];
            nack[..4].copy_from_slice(&frame.to_be_bytes());
            for (p, index) in nack[4..].as_chunks_mut::<2>().0.iter_mut().zip(missing) {
                p.copy_from_slice(&index.to_be_bytes());
            }
            if path
                .try_send(z1::NACK, &nack[..4 + missing.len() * 2])
                .is_ok()
            {
                state.stats.lock().unwrap().nack_requested_packets += missing.len() as u64;
                true
            } else {
                false
            }
        });
        let deadline = due.map_or(next, |t| t.min(next));
        let n = match path.socket.try_recv(&mut buf) {
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                match time::timeout_at(deadline.into(), path.socket.recv(&mut buf)).await {
                    Ok(Ok(n)) => n,
                    Ok(Err(_)) => break,
                    Err(_) => continue,
                }
            }
            Err(_) => break,
        };
        let Some((kind, data)) = viewer.rx.open(&mut buf[..n]) else {
            continue;
        };
        if state.z1_fallback.load(Ordering::Acquire) {
            break;
        }
        if kind == z1::CHALLENGE {
            viewer.respond(data);
            continue;
        }
        if !path.active() {
            continue;
        }
        if !connected {
            connected = true;
            let mut stats = state.stats.lock().unwrap();
            stats.codec = Some(codec);
            stats.z1_active = true;
        }
        // A parity, audio or retry packet consumes wire time of its own.
        // Keep elapsed queue growth, but do not attribute its serialization
        // delay to two adjacent original video fragments.
        if !matches!(kind, z1::VIDEO | z1::LAST) {
            delivery.interrupted = true;
        }
        match kind {
            z1::PING if data.len() == 8 => {
                let mut pong = [0; 8];
                pong[..4].copy_from_slice(&data[..4]);
                pong[4..].copy_from_slice(&assembly.delivered.to_be_bytes());
                let _ = path.try_send(z1::PONG, &pong);
                let us = u32::from_be_bytes(data[4..].try_into().unwrap());
                if us > 0 {
                    state.stats.lock().unwrap().z1_rtt_ms = Some(f64::from(us) / 1000.);
                }
            }
            z1::OPUS => {
                let recovered = audio.push(data, |packet| {
                    if state.ensure_audio()
                        && let Some(speaker) = state.playback.lock().unwrap().as_ref()
                    {
                        speaker.push(packet);
                    }
                });
                if recovered {
                    state.stats.lock().unwrap().z1_audio_recovered += 1;
                }
            }
            z1::VIDEO | z1::LAST | z1::RESEND | z1::PARITY | z1::END => {
                let Some((part, payload)) = Part::parse(data) else {
                    continue;
                };
                let now = Instant::now();
                if assembly.push(kind, part, payload, now, out)
                    && !matches!(kind, z1::PARITY | z1::END)
                {
                    #[cfg(target_os = "macos")]
                    if part.frame == 1
                        && part.index == 0
                        && kind == z1::VIDEO
                        && assembly.delivered == 0
                        && let Some(parameters) = initial_parameters(codec, payload)
                    {
                        state.events.prepare_decoder(parameters);
                    }
                    state.stats.lock().unwrap().received_bytes += payload.len() as u64;
                    if delivery.last.is_none() && part.frame == 1 && assembly.delivered == 0 {
                        // Do not wait for the HELLO retry timer to report the
                        // first large picture. No extra probes or padding.
                        next = next.min(now + STARTUP_REPORT);
                    }
                    if kind != z1::RESEND {
                        if let Some(rate) = delivery.packet(part, payload.len(), now) {
                            let _ = path.try_send(z1::PRESSURE, &rate.to_be_bytes());
                        } else if delivery.early_report(part) {
                            next = now;
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decoder_warmup_needs_complete_sets_and_never_forwards_a_slice() {
        let avc = [0, 0, 1, 0x67, 2, 0, 0, 0, 1, 0x68, 3, 0, 0, 1, 0x65, 4];
        assert_eq!(
            initial_parameters(VideoCodec::H264, &avc).unwrap(),
            [0, 0, 0, 2, 0x67, 2, 0, 0, 0, 2, 0x68, 3]
        );
        for len in 0..14 {
            assert!(initial_parameters(VideoCodec::H264, &avc[..len]).is_none());
        }
        let hevc = [
            0, 0, 1, 64, 1, 0, 0, 1, 66, 1, 0, 0, 1, 68, 1, 0, 0, 1, 38, 1,
        ];
        assert_eq!(
            initial_parameters(VideoCodec::H265, &hevc).unwrap(),
            [0, 0, 0, 2, 64, 1, 0, 0, 0, 2, 66, 1, 0, 0, 0, 2, 68, 1]
        );
        assert!(initial_parameters(VideoCodec::H265, &hevc[5..]).is_none());
        let mut invalid = hevc;
        invalid[9] = 0;
        assert!(initial_parameters(VideoCodec::H265, &invalid).is_none());
    }

    #[test]
    fn coalesced_reads_still_measure_the_full_packet_train() {
        let mut train = Train::default();
        let mut now = Instant::now();
        let mut rate = None;
        for i in 0..8 {
            let gap = Duration::from_micros(if i % 2 == 0 { 80 } else { 1520 });
            now += gap;
            rate = train.observe(now, 10, gap);
            assert!(i == 7 || rate.is_none());
        }
        assert_eq!(rate, Some(12_000_000));
    }

    #[test]
    fn a_stalled_read_after_several_packets_is_not_a_slow_path() {
        // The last two traces came from a 12 Mbit/s path. One delayed
        // read used to cut the budget from 11 to 4-5 Mbit/s for seconds.
        for intervals in [
            [800, 800, 800, 800, 20_000],
            [1005, 635, 763, 844, 5249],
            [764, 821, 744, 756, 4519],
        ] {
            let mut train = Train::default();
            let mut now = Instant::now();
            for us in intervals {
                let gap = Duration::from_micros(us);
                now += gap;
                assert_eq!(train.observe(now, 10, gap), None);
            }
        }
    }

    #[test]
    fn one_late_read_does_not_discredit_a_long_fast_train() {
        // Measured on a 40 Mbit/s path. A single stall took less than
        // half of the train but still suggested a drop to 27.75 Mbit/s.
        let mut train = Train::default();
        let mut now = Instant::now();
        for us in [
            242, 239, 239, 239, 241, 234, 243, 238, 242, 235, 248, 238, 240, 238, 236, 245, 247,
            214, 215, 2406,
        ] {
            let gap = Duration::from_micros(us);
            now += gap;
            assert_eq!(train.observe(now, 10, gap), None);
        }
    }

    #[test]
    fn coalescing_with_jitter_still_reveals_a_narrower_link() {
        let mut train = Train::default();
        let mut now = Instant::now();
        let mut rate = None;
        for us in [50, 3750, 50, 3910] {
            let gap = Duration::from_micros(us);
            now += gap;
            rate = train.observe(now, 10, gap);
        }
        assert_eq!(rate, Some(4_948_453));
    }

    #[test]
    fn two_slow_packets_with_jitter_still_reveal_a_low_bandwidth_path() {
        let mut train = Train::default();
        let start = Instant::now();
        let a = Duration::from_micros(7500);
        let b = Duration::from_micros(7860);
        assert_eq!(train.observe(start + a, 10, a), None);
        assert_eq!(train.observe(start + a + b, 10, b), Some(1_250_000));
    }

    #[test]
    fn congestion_alert_requires_repeated_slow_arrivals_and_is_rate_limited() {
        let mut train = Train::default();
        let start = Instant::now();
        let mut observe = |at, elapsed| {
            train.observe(
                start + Duration::from_millis(at),
                5,
                Duration::from_micros(elapsed),
            )
        };
        assert_eq!(observe(0, 9_000), None);
        assert_eq!(observe(1, 100), None);
        for i in 1..=3 {
            assert_eq!(observe(i * 2, 1_920), None);
        }
        assert_eq!(observe(8, 1_920), Some(5_000_000));
        assert_eq!(observe(16, 7_680), None);
        assert_eq!(observe(24, 7_680), Some(1_250_000));
        assert_eq!(observe(110, 7_680), None);
        assert_eq!(observe(118, 7_680), None);
    }

    #[test]
    fn sparse_probes_require_three_fresh_pairs_and_use_the_slowest() {
        let start = Instant::now();
        let mut delivery = Delivery::default();
        for (frame, elapsed) in [2, 4, 1].into_iter().enumerate() {
            let at = start + Duration::from_millis(frame as u64 * 60);
            let mut part = Part {
                frame: frame as _,
                index: 0,
                sent_us: frame as u32 * 60_000,
                bytes: 4 * z1::PART as u32,
                timestamp: 0,
                group: z1::PACED_CONTINUATION,
            };
            delivery.packet(part, z1::PART, at);
            part.index = 1;
            part.sent_us += 10;
            part.group = 0;
            delivery.packet(part, z1::PART, at + Duration::from_millis(elapsed));
            if frame < 2 {
                assert_eq!(delivery.capacity(), 0);
                // Between sparse probes the last report's byte total has expired.
                delivery.burst_bytes = 0;
                delivery.burst_us = 0;
            } else {
                assert_eq!(delivery.capacity(), z1::PART as u32 * 2_000);
                part.index = 2;
                part.sent_us += 140_000;
                delivery.packet(part, z1::PART, start + Duration::from_millis(260));
                assert_eq!(delivery.capacity(), 0);
            }
        }
    }

    #[test]
    fn sparse_pairs_cannot_be_promoted_to_a_fast_or_repeated_train() {
        let mut delivery = Delivery::default();
        let start = Instant::now();
        for frame in 1..=3 {
            for index in 0..=1 {
                let part = Part {
                    frame,
                    index,
                    sent_us: frame * 6_000 + u32::from(index) * 10,
                    bytes: 4 * z1::PART as u32,
                    timestamp: 0,
                    group: z1::PACED_CONTINUATION,
                };
                let at = start + Duration::from_micros(u64::from(part.sent_us));
                delivery.packet(part, z1::PART, at);
            }
        }
        assert_eq!(delivery.capacity(), z1::PART as u32 * 8_000);
        delivery.new_pair = false;
        assert_eq!(delivery.capacity(), 0);
    }

    #[test]
    fn interleaved_repair_time_is_not_charged_to_adjacent_originals() {
        let start = Instant::now();
        let mut delivery = Delivery::default();
        for index in 0..=5 {
            let part = Part {
                frame: 1,
                index,
                sent_us: u32::from(index) * 10,
                bytes: 6 * z1::PART as u32,
                timestamp: 0,
                group: 0,
            };
            // Two extra datagrams before the last original at 10 Mbit/s.
            delivery.interrupted = index == 5;
            let intervals = if index == 5 { 7 } else { u64::from(index) };
            let now = start + Duration::from_micros(intervals * 960);
            assert_eq!(delivery.packet(part, z1::PART, now), None);
        }
        assert_eq!(delivery.burst_us, 4 * 960);
        assert_eq!(delivery.growth_us, Some(7 * 960 - 50));
    }

    #[test]
    fn a_pressure_alert_retires_earlier_capacity_in_the_same_report() {
        let mut delivery = Delivery::default();
        let mut now = Instant::now();
        let mut pressure = None;
        for (index, gap) in [0, 100, 100, 100, 2000, 2000, 2000].into_iter().enumerate() {
            now += Duration::from_micros(gap);
            let part = Part {
                frame: 1,
                index: index as u16,
                sent_us: index as u32 * 10,
                bytes: 7 * z1::PART as u32,
                timestamp: 0,
                group: 0,
            };
            pressure = delivery.packet(part, z1::PART, now);
            if index == 3 {
                assert!(delivery.capacity() > 80_000_000);
            }
        }
        assert!(pressure.is_some());
        assert_eq!(delivery.capacity(), 0);
    }

    #[test]
    fn a_growing_queue_exposes_delivery_across_short_pictures() {
        let start = Instant::now();
        let mut delivery = Delivery::default();
        // 240 FPS, three full packets per picture. Each picture is too short
        // for a burst measurement, but a 5 Mbit/s link is falling behind.
        for n in 0..13u32 {
            let part = Part {
                frame: n / 3 + 1,
                index: (n % 3) as u16,
                sent_us: n / 3 * 4167 + n % 3 * 10,
                bytes: 3 * z1::PART as u32,
                timestamp: 0,
                group: 0,
            };
            let at = start + Duration::from_micros(u64::from(n) * 1920);
            assert_eq!(delivery.packet(part, z1::PART, at), None);
            assert_eq!(delivery.early_report(part), n == 12);
        }
        assert_eq!(delivery.burst_bytes, 0);
        assert_eq!(
            delivery.capacity(),
            (z1::PART as u64 * 8_000_000 / 1920) as u32
        );
    }

    #[test]
    fn short_pictures_reveal_spare_capacity_only_with_three_separate_gaps() {
        let start = Instant::now();
        for (tail, group) in [(760, 1), (z1::PART, 2)] {
            let mut delivery = Delivery::default();
            for (n, us) in [240, 320, 260, 10].into_iter().enumerate() {
                let part = Part {
                    frame: n as u32 + 1,
                    index: 0,
                    sent_us: n as u32 * 4167,
                    bytes: (z1::PART + tail + if group == 2 { 200 } else { 0 }) as u32,
                    timestamp: 0,
                    group,
                };
                let now = start + Duration::from_micros(u64::from(part.sent_us));
                delivery.packet(part, z1::PART, now);
                let second = Part {
                    index: 1,
                    sent_us: part.sent_us + 10,
                    group: group - 1,
                    ..part
                };
                delivery.packet(second, tail, now + Duration::from_micros(us));
                assert!(!delivery.early_report(part));
                let expected = if n == 2 { tail as u32 * 25_000 } else { 0 };
                assert_eq!(delivery.capacity(), expected);
            }
        }
    }

    #[test]
    fn small_frames_read_in_pairs_cannot_justify_a_rate_increase() {
        let start = Instant::now();
        for tail in [760, z1::PART] {
            let mut delivery = Delivery::default();
            // Six frames at 240 Hz. Ten microseconds between two reads is
            // common in a batch and does not imply a 300 Mbit/s route.
            for frame in 1..=6 {
                for index in 0..=1 {
                    let part = Part {
                        frame,
                        index,
                        sent_us: frame * 4167 + u32::from(index) * 10,
                        bytes: (z1::PART + tail) as u32,
                        timestamp: 0,
                        group: u8::from(index == 0),
                    };
                    let at = start + Duration::from_micros(u64::from(part.sent_us));
                    delivery.packet(part, if index == 0 { z1::PART } else { tail }, at);
                }
            }
            assert_eq!(delivery.capacity(), 0);
        }
    }

    #[test]
    fn delivery_ignores_reordering_and_pacing_across_timestamp_wrap() {
        let start = Instant::now();
        let mut delivery = Delivery::default();
        let mut receive = |index: u16, sent, elapsed| {
            delivery.packet(
                Part {
                    frame: 4,
                    index,
                    sent_us: u32::MAX.wrapping_add(sent),
                    bytes: 7 * z1::PART as u32,
                    timestamp: 0,
                    group: 0,
                },
                z1::PART,
                start + Duration::from_micros(elapsed),
            );
        };
        receive(0, 0, 0);
        receive(1, 200, 1_000);
        receive(2, 400, 2_000);
        receive(3, 600, 2_000);
        receive(5, 1_000, 4_000);
        receive(4, 800, 4_001);
        receive(6, 6_000, 9_000);
        // Two one-ms intervals plus a batched read bounded by its 200 us
        // send interval. The reordered pair and the 5 ms pace are excluded.
        assert_eq!(delivery.burst_us, 2_200);
        assert_eq!(delivery.burst_bytes, 3 * z1::PART as u64);
        assert_eq!(
            delivery.capacity(),
            (3 * z1::PART * 8_000_000 / 2_200) as u32
        );
        assert_eq!(delivery.growth_us, Some(3_000));
    }
}
