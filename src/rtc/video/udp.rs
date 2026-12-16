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
    reported: Option<(Instant, u32)>,
}

impl Train {
    fn observe(&mut self, now: Instant, delta: u32, elapsed: Duration) -> Option<u32> {
        let us = elapsed.as_micros().min(u128::from(u32::MAX)) as u32;
        if delta > 1_000 || us < delta + 750 || us > 40_000 {
            self.reset();
            return None;
        }
        self.count += 1;
        self.elapsed_us += us;
        self.growth_us += us - delta;
        if self.count < 2 || self.growth_us < 6_000 {
            return None;
        }
        let rate = u64::from(self.count) * MTU as u64 * 8_000_000 / u64::from(self.elapsed_us);
        self.reset();
        if self.reported.is_some_and(|(at, previous)| {
            now.duration_since(at) < Duration::from_millis(100) && rate * 2 >= u64::from(previous)
        }) {
            return None;
        }
        self.reported = Some((now, rate as u32));
        Some(rate as u32)
    }

    fn reset(&mut self) {
        self.count = 0;
        self.elapsed_us = 0;
        self.growth_us = 0;
    }
}

#[derive(Default)]
struct Delivery {
    train: Train,
    received: u32,
    lost: u32,
    last: Option<(Part, Instant)>,
    pairs: [Option<(Instant, u32)>; 3],
    growth_us: Option<i64>,
    burst_bytes: u64,
    burst_us: u64,
}

impl Delivery {
    fn packet(&mut self, part: Part, size: usize, now: Instant) -> Option<u32> {
        self.received += 1;
        let mut pressure = None;
        if let Some((previous, at)) = self.last {
            if (part.frame, part.index) <= (previous.frame, previous.index) {
                return None;
            }
            let delta = part.sent_us.wrapping_sub(previous.sent_us);
            let elapsed = now.duration_since(at);
            // Subtract elapsed intervals only. Peer clocks need no synchronization.
            if delta < 300_000 && elapsed < Duration::from_millis(300) {
                *self.growth_us.get_or_insert(0) += elapsed.as_micros() as i64 - i64::from(delta);
            }
            // Reading a batch from the kernel is not evidence that the path
            // exceeds the sender's own rate. Ignore paced gaps and reordering.
            let consecutive =
                previous.frame == part.frame && previous.index + 1 == part.index && delta <= 1_000;
            if consecutive && size == z1::PART {
                pressure = self.train.observe(now, delta, elapsed);
                if previous.group == z1::PACED_CONTINUATION {
                    // A coalesced read is not proof of unlimited capacity.
                    let micros = elapsed.as_micros().clamp(1_000, u128::from(u32::MAX));
                    let rate = (z1::PART as u128 * 8_000_000 / micros) as u32;
                    self.pairs.rotate_right(1);
                    self.pairs[0] = Some((now, rate));
                }
            } else {
                self.train.reset();
            }
            if consecutive {
                self.burst_bytes += size as u64;
                self.burst_us += (elapsed.as_micros() as u64).max(u64::from(delta));
            }
        }
        self.last = Some((part, now));
        pressure
    }

    fn capacity(&self) -> u32 {
        if self.burst_bytes < 3 * z1::PART as u64 {
            // At low rates the three samples span multiple 25 ms reports.
            // Trust only their slowest result, and expire it promptly.
            return match (self.last, self.pairs) {
                (Some((_, now)), [Some((_, a)), Some((_, b)), Some((oldest, c))])
                    if now.duration_since(oldest) < Duration::from_millis(250) =>
                {
                    a.min(b).min(c)
                }
                _ => 0,
            };
        }
        (self.burst_bytes * 8_000_000 / self.burst_us.max(100)).min(1_000_000_000) as u32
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
                pairs: self.pairs,
                train: std::mem::take(&mut self.train),
                ..Default::default()
            };
        }
    }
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
                next = now + REPORT;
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
                    state.stats.lock().unwrap().received_bytes += payload.len() as u64;
                    if kind != z1::RESEND
                        && let Some(rate) = delivery.packet(part, payload.len(), now)
                    {
                        let _ = path.try_send(z1::PRESSURE, &rate.to_be_bytes());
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
                1_200,
                start + Duration::from_micros(elapsed),
            );
        };
        receive(0, 0, 0);
        receive(1, 200, 1_000);
        receive(2, 400, 2_000);
        receive(4, 800, 4_000);
        receive(3, 600, 4_001);
        receive(5, 5_800, 9_000);
        receive(6, 6_000, 9_000);
        // Two one-ms intervals plus a batched read bounded by its 200 us
        // send interval. The reordered pair and the 5 ms pace are excluded.
        assert_eq!(delivery.burst_us, 2_200);
        assert_eq!(delivery.burst_bytes, 3_600);
        assert_eq!(delivery.capacity(), 13_090_909);
        assert_eq!(delivery.growth_us, Some(3_000));
    }
}
