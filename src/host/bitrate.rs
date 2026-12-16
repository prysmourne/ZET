use super::media::FeedbackSample;
use crate::{audio, video_repair::Protection, z1::QUEUE_GROWTH_US};
use serde::Deserialize;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

pub(crate) const BITRATE_PRESETS: &[u8] = &[1, 2, 4, 8, 12, 16, 25, 35, 50, 75, 100];
const AUTO_FLOOR: u32 = 1_000_000;
const AUTO_PROBE: Duration = Duration::from_secs(4);

#[derive(Clone, Copy, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct RepairFeedback {
    pub expired: u64,
    pub recovered: u64,
}

#[derive(Default)]
pub(super) struct Delivery {
    previous: RepairFeedback,
    first_loss: Option<Instant>,
    last_needed: Option<Instant>,
    mode: Protection,
}

impl Delivery {
    pub fn observe(&mut self, now: Instant, feedback: RepairFeedback, rtt_ms: Option<f64>) {
        let missed = feedback.expired.saturating_sub(self.previous.expired);
        let saved = feedback.recovered.saturating_sub(self.previous.recovered);
        // A keyframe request and the heartbeat can race. A stale report
        // must not cause the next heartbeat to count the same losses twice.
        self.previous.expired = self.previous.expired.max(feedback.expired);
        self.previous.recovered = self.previous.recovered.max(feedback.recovered);
        if missed != 0 {
            let repeated = self
                .first_loss
                .is_some_and(|t| now - t <= Duration::from_secs(8));
            if repeated || missed >= 2 {
                self.mode = if self.last_needed.is_some() || missed >= 3 {
                    Protection::Strong
                } else {
                    Protection::Reference
                };
                self.last_needed = Some(now);
            } else if rtt_ms.is_some_and(|ms| ms >= 15.) {
                // A full retransmission trip no longer fits in the receiver's gap window.
                self.mode = Protection::Reference;
                self.last_needed = Some(now);
            }
            self.first_loss = Some(now);
        } else if saved != 0 && self.last_needed.is_some() {
            self.last_needed = Some(now);
        }
    }

    pub fn mode(&mut self, now: Instant) -> Protection {
        if self
            .last_needed
            .is_some_and(|t| now - t >= Duration::from_secs(8))
        {
            self.mode = Protection::Off;
            self.last_needed = None;
        }
        self.mode
    }
}

#[derive(Default)]
pub(super) struct QueueDelay {
    samples: VecDeque<(Instant, f64)>,
    rising: u8,
    near_floor: bool,
    last_timing: Option<Instant>,
    delivery_bps: u32,
    burst_bps: u32,
    pub peak_burst_bps: u32,
    growing: bool,
    sparse_loss: Option<(Instant, u32, u32)>,
    pub peak_growth_us: Option<i64>,
    pressure: Option<(Instant, u32)>,
}

impl QueueDelay {
    pub fn growing(&self) -> bool {
        self.growing
    }

    // Two clean reports are needed to raise the intra-frame rate, one noisy
    // report to revoke it. Keep 20% margin for Wi-Fi bursts and other traffic.
    pub fn burst_rate(&self, now: Instant) -> u32 {
        if self
            .last_timing
            .is_some_and(|at| now - at < Duration::from_millis(300))
        {
            self.burst_bps
        } else {
            0
        }
    }

    pub fn burst_budget(current: u32, previous: u32) -> u32 {
        current.min(previous) / 5 * 4
    }

    pub fn timing(&mut self, now: Instant, sample: &FeedbackSample, budget: u32) -> Option<u32> {
        if let Some(rate) = sample.pressure_bps {
            self.pressure = Some((now, rate));
        }
        if sample.pressure_bps.is_some() || sample.sustained_delay {
            // An urgent Z1 alert can precede the regular packet counts.
            // Invalidate pre-alert estimates even if this sample is empty.
            self.delivery_bps = 0;
            self.burst_bps = 0;
            self.peak_burst_bps = 0;
        }
        if sample.received == 0 && sample.lost == 0 && !sample.sustained_delay {
            return None;
        }
        let fresh = self
            .last_timing
            .is_some_and(|at| now - at < Duration::from_millis(300));
        self.last_timing = Some(now);
        if let Some(growth) = sample.growth_us {
            let peak = self.peak_growth_us.get_or_insert(growth);
            *peak = (*peak).max(growth);
            if sample.peak_growth_us > 0 {
                *peak = (*peak).max(i64::from(sample.peak_growth_us));
            }
        }
        let growing =
            sample.sustained_delay || sample.growth_us.is_some_and(|us| us > QUEUE_GROWTH_US);
        let clean = sample.lost == 0
            && sample.pressure_bps.is_none()
            && i64::from(sample.peak_growth_us) <= QUEUE_GROWTH_US
            && sample.growth_us.is_some()
            && !growing;
        let delivery = if clean { sample.delivery_bps } else { 0 };
        self.burst_bps = if fresh {
            Self::burst_budget(delivery, self.delivery_bps)
        } else {
            0
        };
        self.peak_burst_bps = self.peak_burst_bps.max(self.burst_bps);
        self.delivery_bps = delivery;
        // A single jump can be reordering or a scheduling hiccup. Two
        // consecutive rising intervals signal a queue before loss begins.
        let sustained = sample.sustained_delay || (fresh && growing && self.growing);
        self.growing = growing;
        (sustained && budget > AUTO_FLOOR).then(|| (budget / 10 * 9).max(AUTO_FLOOR))
    }

    pub fn clean_interval(&self) -> bool {
        self.peak_growth_us.is_some_and(|us| us <= QUEUE_GROWTH_US)
    }

    // A full-size burst can already be building a queue even though the
    // next 25 ms report is clean. In that case, keep room for Opus and
    // headers instead of blindly probing 25% above the current allocation.
    // Use the best pair of clean estimates from this sample only.
    pub fn limit_growth(&self, current: u32, proposed: u32, safe: u32, recovering: bool) -> u32 {
        if safe != 0 && self.peak_growth_us.is_some_and(|us| us > QUEUE_GROWTH_US) {
            proposed.min(current.max(safe))
        } else if recovering && safe != 0 && safe < current.saturating_mul(2) {
            // Undoing a cut in one ordinary 25% probe can fill a slow
            // queue again. Limit the step while bursts still look narrow.
            proposed.min(current + current / 16)
        } else {
            proposed
        }
    }

    // A 25 ms Z1 feedback interval includes the delivery rate of consecutive
    // media packets. Once a queue is sustained, drain it at the observed rate
    // instead of waiting for router drops to drive repeated small cuts.
    pub fn drain_target(budget: u32, target: u32, rate: u32) -> u32 {
        if rate == 0 {
            return target;
        }
        (rate / 5 * 4).max(budget / 2).max(AUTO_FLOOR).min(target)
    }

    // A train on its own measures the speed of a burst. Only an observed
    // capacity below the sustained budget justifies an immediate reduction.
    // Leave room to drain the queue, while preserving the negotiated cap.
    pub fn pressure_target(budget: u32, rate: u32) -> Option<u32> {
        (budget > AUTO_FLOOR && rate < budget / 10 * 9).then(|| (rate / 5 * 4).max(AUTO_FLOOR))
    }

    // Do not probe straight back into the bottleneck reported by consecutive
    // full packets. New evidence of capacity (or a quiet path) releases it.
    pub fn limit_probe(&self, now: Instant, current: u32, proposed: u32) -> u32 {
        if let Some((at, rate)) = self.pressure
            && now.duration_since(at) < Duration::from_secs(2)
            && self.burst_rate(now) < rate.saturating_mul(2)
        {
            // An alert between the last regular report and this probe
            // retires the paired burst estimate. Keep the same 20% margin
            // while delay is growing, even across that boundary.
            let limit = if self.peak_growth_us.is_some_and(|us| us > QUEUE_GROWTH_US) {
                rate / 5 * 4
            } else {
                rate / 10 * 9
            };
            return proposed.min(current.max(limit));
        }
        proposed
    }

    pub fn observe(&mut self, now: Instant, rtt_ms: f64) {
        while self
            .samples
            .front()
            .is_some_and(|(at, _)| now - *at > Duration::from_secs(30))
        {
            self.samples.pop_front();
        }
        let floor = self
            .samples
            .iter()
            .map(|(_, ms)| *ms)
            .fold(rtt_ms, f64::min);
        self.near_floor = !self.samples.is_empty() && rtt_ms <= floor + 5.;
        self.rising = if rtt_ms > floor + (floor * 0.5).max(15.) {
            self.rising.saturating_add(1)
        } else {
            0
        };
        self.samples.push_back((now, rtt_ms));
    }

    fn fresh(&self, now: Instant) -> bool {
        self.samples
            .back()
            .is_some_and(|(at, _)| now - *at < Duration::from_secs(2))
    }

    pub fn near_baseline(&self, now: Instant) -> bool {
        self.near_floor && self.fresh(now)
    }

    pub fn take_congestion(&mut self, now: Instant) -> bool {
        let congested = self.rising >= 2 && self.fresh(now);
        if congested {
            // A ping sent before the cut may still be queued. Require two
            // fresh replies before reducing the budget again for delay alone.
            self.rising = 0;
        }
        congested
    }

    /// WebRTC reports every 100 ms, Z1 every 25 ms. Loss alone can be a
    /// short burst. With a growing queue, use the full bounded cut to make
    /// room for audio before waiting another RTT for feedback.
    pub fn loss_backoff(
        &mut self,
        now: Instant,
        bps: u32,
        received: u32,
        lost: u32,
        z1: bool,
    ) -> Option<u32> {
        let mut total = received.saturating_add(lost);
        if total == 0 || bps <= AUTO_FLOOR {
            return None;
        }
        let mut lost = lost;
        // Include a recent short report even when this report alone is
        // large enough. A full frame can immediately follow a small one.
        let mut first = now;
        if let Some((at, count, missing)) = self.sparse_loss.take()
            && now - at < Duration::from_millis(250)
        {
            first = at;
            total = total.saturating_add(count);
            lost = lost.saturating_add(missing);
        }
        // A 2 Mbit/s stream can send fewer than 40 parts in four reports.
        // Give an isolated pair up to eight reports to fall below 5%.
        // A third loss, pressure or growing queue still acts immediately.
        let queued = self.rising != 0 && self.fresh(now);
        let short = z1
            && !queued
            && !self.growing
            && lost <= 2
            && (now - first < Duration::from_millis(75)
                || (total <= lost * 20 && now - first < Duration::from_millis(200)));
        if total < 20 || short {
            self.sparse_loss = Some((first, total, lost));
            return None;
        }
        let loss = f64::from(lost) / f64::from(total);
        if loss < 0.05 {
            return None;
        }
        self.rising = 0;
        let reduction = if queued { 0.3 } else { (loss / 2.).min(0.3) };
        let next = (f64::from(bps) * (1. - reduction)).round() as u32;
        Some(next.max(AUTO_FLOOR))
    }
}

#[derive(Clone, Copy)]
pub(super) struct MediaRates {
    pub video: u32,
    pub repair: u32,
    pub audio: u32,
}

impl MediaRates {
    pub fn new(total: u32, sound: bool, mode: Protection, z1: bool) -> Self {
        // Ten-ms stereo packets use the Opus target plus a header allowance.
        // The repair sender charges both message bytes and transport headers.
        let audio = if sound {
            let copies = if z1 { 2 } else { 1 };
            copies * audio::BITRATE_BPS + 80 * 8 * (audio::RATE / audio::FRAMES as u32)
        } else {
            0
        };
        let remaining = total.saturating_sub(audio);
        let video = (u64::from(remaining) * 100 / u64::from(100 + mode.nominal_percent(z1))) as u32;
        Self {
            video,
            repair: remaining - video,
            audio,
        }
    }
}

pub(super) fn initial_bitrate(manual_mbps: Option<u8>, size: Option<(u32, u32)>, fps: u16) -> u32 {
    if let Some(mbps) = manual_mbps {
        return u32::from(mbps) * 1_000_000;
    }
    // The first keyframe can precede source negotiation (e.g. a portal or a camera).
    // Start halfway to the pixel budget, with a bounded initial load on an unknown link.
    size.filter(|&(w, h)| w > 0 && h > 0)
        .map_or(2_500_000, |(w, h)| {
            (auto_ceiling(w, h, fps) / 2).clamp(AUTO_FLOOR, 16_000_000)
        })
}

/// Budget roughly one bit per ten encoded pixels at the negotiated cadence.
/// Network feedback determines how much of that budget the sender can use.
pub(super) fn auto_ceiling(width: u32, height: u32, fps: u16) -> u32 {
    let pixels = u64::from(width) * u64::from(height);
    (pixels.saturating_mul(u64::from(fps)) / 10).clamp(u64::from(AUTO_FLOOR), 100_000_000) as u32
}

// Keep a higher quality ceiling only for a Z1 path that repeatedly shows
// excess capacity. A quieter scene can remove the evidence without requiring
// a bitrate cut. The queue controller remains free to reduce any allocation.
pub(super) fn quality_ceiling(base: u32, current: u32, spare: u32) -> u32 {
    let high = base.saturating_mul(2).min(100_000_000);
    let supported = (spare / 2).max(current);
    supported.clamp(base, high)
}

pub(super) struct AutoProbe {
    start: Instant,
    bytes: u64,
    frames: u64,
    active_samples: u8,
    clear_samples: u8,
    reported: bool,
}

impl AutoProbe {
    pub fn new(start: Instant) -> Self {
        Self {
            start,
            bytes: 0,
            frames: 0,
            active_samples: 0,
            clear_samples: 0,
            reported: false,
        }
    }

    pub fn observe(&mut self, bytes: u64, frames: u64, loss: Option<f64>, clear: bool) {
        self.bytes += bytes;
        self.frames += frames;
        if frames != 0 {
            self.active_samples = self.active_samples.saturating_add(1);
        }
        self.reported |= loss.is_some();
        self.observe_clear(frames, loss, clear);
    }

    pub fn observe_clear(&mut self, frames: u64, loss: Option<f64>, clear: bool) {
        self.clear_samples = if frames > 1 && clear && loss == Some(0.) {
            self.clear_samples.saturating_add(1)
        } else {
            0
        };
    }

    fn probe_due(&self, elapsed: Duration) -> bool {
        elapsed >= AUTO_PROBE || (self.clear_samples >= 2 && elapsed >= AUTO_PROBE / 2)
    }

    pub fn target(
        &mut self,
        now: Instant,
        fps: u16,
        bps: u32,
        ceiling: u32,
        congested: bool,
    ) -> u32 {
        let elapsed = now.duration_since(self.start);
        let next = if congested {
            (bps * 2 / 3).max(AUTO_FLOOR).min(ceiling)
        } else if bps > ceiling {
            ceiling
        } else if self.probe_due(elapsed) {
            // Two consecutive clean reports near the RTT floor allow a faster
            // probe. The demand, growth and resolution limits stay the same.
            // The encoder apportions bits over its configured frame rate. At 13 out of
            // 60 FPS it can exhaust its per-picture allowance using only 22% of the
            // nominal bitrate. Isolated keyframes on an idle screen do not justify a probe.
            let seconds = elapsed.as_secs_f64();
            let frames = (self.frames as f64).min(seconds * f64::from(fps));
            let frame_budget_bits = f64::from(bps) * frames / f64::from(fps);
            if self.reported
                && self.active_samples >= 2
                && self.bytes as f64 * 8. >= frame_budget_bits * 0.8
            {
                (bps + bps / 4).min(ceiling)
            } else {
                bps
            }
        } else {
            return bps;
        };
        *self = Self::new(now);
        next
    }

    pub fn manual_target(&mut self, now: Instant, bps: u32, ceiling: u32, congested: bool) -> u32 {
        if congested {
            *self = Self::new(now);
            (bps * 2 / 3).max(AUTO_FLOOR).min(ceiling)
        } else if self.probe_due(now - self.start) {
            // In manual mode a clear sample requires measured delivery at
            // least twice the current budget. Recover half that spare capacity
            // at most, always within the user's cap.
            let step = if self.clear_samples >= 2 {
                bps / 2
            } else {
                bps / 4
            };
            *self = Self::new(now);
            (bps + step).min(ceiling)
        } else {
            bps
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn late_pressure_still_limits_a_probe_after_retiring_burst_samples() {
        let start = Instant::now();
        let mut queue = QueueDelay::default();
        let current = 31_250_000;
        let proposed = 39_062_500;
        for (i, growth) in [240, 150, 7_000, -7_000].into_iter().enumerate() {
            let sample = FeedbackSample {
                received: 90,
                growth_us: Some(growth),
                delivery_bps: 40_000_000,
                ..Default::default()
            };
            queue.timing(
                start + Duration::from_millis(i as u64 * 25),
                &sample,
                current,
            );
        }
        let now = start + Duration::from_millis(95);
        let alert = FeedbackSample {
            pressure_bps: Some(40_000_000),
            ..Default::default()
        };
        queue.timing(now, &alert, current);
        assert_eq!(queue.burst_rate(now), 0);
        assert_eq!(queue.peak_burst_bps, 0);
        assert_eq!(queue.limit_probe(now, current, proposed), 32_000_000);
        assert_eq!(queue.limit_probe(now, current, 25_000_000), 25_000_000);
        queue.peak_growth_us = Some(0);
        assert_eq!(queue.limit_probe(now, current, proposed), 36_000_000);
    }

    #[test]
    fn loaded_video_bursts_leave_room_for_stereo_without_forcing_a_rate_cut() {
        let start = Instant::now();
        let mut queue = QueueDelay::default();
        let mut sample = FeedbackSample {
            received: 90,
            growth_us: Some(0),
            delivery_bps: 40_000_000,
            ..Default::default()
        };
        let current = 31_250_000;
        for i in 0..3 {
            if i == 2 {
                sample.growth_us = Some(8_500);
            }
            queue.timing(start + Duration::from_millis(i * 25), &sample, current);
        }
        assert_eq!(
            queue.limit_growth(current, 39_062_500, queue.peak_burst_bps, false),
            32_000_000
        );
        // No measurements from this interval constrain a later probe.
        assert_eq!(
            queue.limit_growth(current, 39_062_500, 0, false),
            39_062_500
        );
        queue.peak_growth_us = Some(1_000);
        assert_eq!(
            queue.limit_growth(4_000_000, 5_000_000, 5_100_000, true),
            4_250_000
        );
        assert_eq!(
            queue.limit_growth(4_000_000, 5_000_000, 12_000_000, true),
            5_000_000
        );
        assert_eq!(
            queue.limit_growth(4_000_000, 3_000_000, 4_000_000, true),
            3_000_000
        );
    }

    #[test]
    fn extended_quality_needs_spare_capacity_and_obeys_the_global_limit() {
        let hd = auto_ceiling(1920, 1080, 60);
        assert_eq!(quality_ceiling(hd, hd / 2, hd), hd);
        assert_eq!(quality_ceiling(hd, hd, hd * 3), hd * 3 / 2);
        assert_eq!(quality_ceiling(hd, hd, hd * 5), hd * 2);
        assert_eq!(quality_ceiling(hd, hd * 2, 0), hd * 2);
        assert_eq!(
            quality_ceiling(80_000_000, 80_000_000, 500_000_000),
            100_000_000
        );
        assert_eq!(
            QueueDelay::drain_target(8_000_000, 7_200_000, 4_600_000),
            4_000_000
        );
        assert_eq!(
            QueueDelay::drain_target(8_000_000, 7_200_000, 10_000),
            4_000_000
        );
        assert_eq!(QueueDelay::drain_target(8_000_000, 7_200_000, 0), 7_200_000);
        assert_eq!(
            QueueDelay::pressure_target(20_000_000, 5_000_000),
            Some(4_000_000)
        );
        assert_eq!(
            QueueDelay::pressure_target(6_000_000, 1_250_000),
            Some(AUTO_FLOOR)
        );
        assert_eq!(QueueDelay::pressure_target(4_000_000, 5_000_000), None);
        assert_eq!(QueueDelay::pressure_target(5_000_000, 4_800_000), None);
    }

    #[test]
    fn a_fresh_bottleneck_limits_probes_but_never_prevents_a_cut() {
        let now = Instant::now();
        let mut queue = QueueDelay::default();
        let clear = FeedbackSample {
            received: 25,
            growth_us: Some(0),
            delivery_bps: 40_000_000,
            ..Default::default()
        };
        queue.timing(now, &clear, 8_000_000);
        queue.timing(now, &clear, 8_000_000);
        assert_eq!(queue.burst_rate(now), 32_000_000);
        queue.timing(
            now,
            &FeedbackSample {
                pressure_bps: Some(5_000_000),
                ..Default::default()
            },
            8_000_000,
        );
        assert_eq!(queue.limit_probe(now, 4_000_000, 5_000_000), 4_500_000);
        assert_eq!(queue.peak_burst_bps, 0);
        queue.timing(now, &clear, 8_000_000);
        assert_eq!(queue.burst_rate(now), 0);
        assert_eq!(queue.limit_probe(now, 4_000_000, 2_500_000), 2_500_000);
        assert_eq!(
            queue.limit_probe(now + Duration::from_secs(2), 4_000_000, 5_000_000),
            5_000_000
        );
        queue.timing(now, &clear, AUTO_FLOOR);
        assert_eq!(queue.peak_burst_bps, 32_000_000);
        let delay = FeedbackSample {
            sustained_delay: true,
            ..Default::default()
        };
        assert_eq!(queue.timing(now, &delay, AUTO_FLOOR), None);
        assert_eq!(queue.peak_burst_bps, 0);
        assert_eq!(queue.burst_rate(now), 0);
    }

    #[test]
    fn fresh_delivery_and_queue_growth_control_burst_and_sustained_rates_separately() {
        let mut queue = QueueDelay::default();
        let start = Instant::now();
        let at = |i| start + Duration::from_millis(i);
        let mut sample = FeedbackSample {
            received: 80,
            delivery_bps: 30_000_000,
            growth_us: Some(1_000),
            ..Default::default()
        };
        let budget = 8_000_000;
        assert_eq!(queue.timing(at(0), &sample, budget), None);
        assert_eq!(queue.burst_rate(at(0)), 0);
        sample.delivery_bps = 40_000_000;
        queue.timing(at(100), &sample, budget);
        assert_eq!(queue.burst_rate(at(100)), 24_000_000);
        assert_eq!(queue.burst_rate(at(400)), 0);
        sample.growth_us = Some(6_000);
        assert_eq!(queue.timing(at(500), &sample, budget), None);
        assert_eq!(queue.burst_rate(at(500)), 0);
        assert_eq!(queue.timing(at(600), &sample, budget), Some(7_200_000));
        assert_eq!(queue.timing(at(700), &sample, AUTO_FLOOR), None);
        sample.growth_us = Some(0);
        queue.timing(at(800), &sample, budget);
        queue.timing(at(900), &sample, budget);
        assert_eq!(queue.burst_rate(at(900)), 32_000_000);
        sample.lost = 1;
        queue.timing(at(1000), &sample, budget);
        assert_eq!(queue.burst_rate(at(1000)), 0);
    }

    #[test]
    fn repair_requires_expired_media_and_stops_after_a_quiet_period() {
        let t = Instant::now();
        let mut delivery = Delivery::default();
        let feedback = |expired, recovered| RepairFeedback { expired, recovered };
        delivery.observe(t, feedback(0, 0), Some(80.));
        assert_eq!(delivery.mode(t), Protection::Off);
        delivery.observe(t, feedback(1, 0), Some(8.));
        // A stale heartbeat racing an early repair report cannot replay a loss.
        delivery.observe(t, feedback(0, 0), Some(8.));
        delivery.observe(t, feedback(1, 0), Some(8.));
        assert_eq!(delivery.mode(t), Protection::Off);
        let next = t + Duration::from_secs(2);
        delivery.observe(next, feedback(2, 0), Some(8.));
        assert_eq!(delivery.mode(next), Protection::Reference);
        delivery.observe(next, feedback(4, 0), Some(20.));
        assert_eq!(delivery.mode(next), Protection::Strong);
        let saved = next + Duration::from_secs(5);
        delivery.observe(saved, feedback(4, 1), Some(20.));
        assert_eq!(
            delivery.mode(saved + Duration::from_secs(7)),
            Protection::Strong
        );
        assert_eq!(
            delivery.mode(saved + Duration::from_secs(8)),
            Protection::Off
        );
        let later = saved + Duration::from_secs(12);
        delivery.observe(later, feedback(5, 1), Some(25.));
        assert_eq!(delivery.mode(later), Protection::Reference);
    }

    #[test]
    fn manual_recovery_waits_for_two_fresh_intervals_of_spare_capacity() {
        let t = Instant::now();
        for (clear, loss, expected) in [
            (true, Some(0.), 6_000_000),
            (false, Some(0.), 4_000_000),
            (true, Some(0.01), 4_000_000),
            (true, None, 4_000_000),
        ] {
            let mut probe = AutoProbe::new(t);
            probe.observe_clear(60, loss, clear);
            probe.observe_clear(60, Some(0.), true);
            let next = probe.manual_target(t + AUTO_PROBE / 2, 4_000_000, 8_000_000, false);
            assert_eq!(next, expected);
        }
        let mut probe = AutoProbe::new(t);
        for _ in 0..2 {
            probe.observe_clear(60, Some(0.), true);
        }
        assert_eq!(
            probe.manual_target(t + AUTO_PROBE / 2, 7_000_000, 8_000_000, false),
            8_000_000
        );
    }

    #[test]
    fn a_busy_link_shares_its_cap_and_recovers_without_overshooting() {
        let t = Instant::now();
        let mut probe = AutoProbe::new(t);
        let total = probe.manual_target(t, 8_000_000, 8_000_000, true);
        assert!(total < 8_000_000);
        for mode in [Protection::Off, Protection::Reference, Protection::Strong] {
            let rates = MediaRates::new(total, true, mode, false);
            assert_eq!(rates.video + rates.audio + rates.repair, total);
            assert!(rates.audio >= audio::BITRATE_BPS);
            assert_eq!(rates.repair == 0, mode == Protection::Off);
        }
        assert_eq!(
            probe.manual_target(t + AUTO_PROBE / 2, total, 8_000_000, false),
            total
        );
        let recovered = probe.manual_target(t + AUTO_PROBE, total, 8_000_000, false);
        assert!(total < recovered && recovered <= 8_000_000);
        let mut queue = QueueDelay::default();
        queue.observe(t, 8.);
        queue.observe(t + Duration::from_secs(1), 40.);
        assert!(!queue.take_congestion(t + Duration::from_secs(1)));
        queue.observe(t + Duration::from_secs(2), 44.);
        assert!(queue.take_congestion(t + Duration::from_secs(2)));
        queue.observe(t + Duration::from_secs(3), 9.);
        assert!(!queue.take_congestion(t + Duration::from_secs(3)));
    }

    #[test]
    fn a_delay_cut_cannot_reuse_the_same_rtt_reports() {
        let t = Instant::now();
        let mut queue = QueueDelay::default();
        queue.observe(t, 11.);
        queue.observe(t + Duration::from_secs(1), 90.);
        queue.observe(t + Duration::from_secs(2), 119.);
        assert!(queue.take_congestion(t + Duration::from_secs(2)));
        assert!(!queue.take_congestion(t + Duration::from_secs(3)));
        queue.observe(t + Duration::from_secs(3), 85.);
        assert!(!queue.take_congestion(t + Duration::from_secs(3)));
        queue.observe(t + Duration::from_secs(4), 80.);
        assert!(queue.take_congestion(t + Duration::from_secs(4)));
    }

    #[test]
    fn rapid_reports_distinguish_isolated_loss_from_congestion() {
        let t = Instant::now();
        let mut q = QueueDelay::default();
        for n in 0..4 {
            let at = t + Duration::from_millis(n * 25);
            assert_eq!(
                q.loss_backoff(at, 8_000_000, 19, u32::from(n == 0), true),
                None
            );
        }
        let next = t + Duration::from_millis(100);
        assert!(q.loss_backoff(next, 8_000_000, 17, 3, true).is_some());
        q.growing = true;
        assert!(q.loss_backoff(next, 8_000_000, 19, 1, true).is_some());
    }

    #[test]
    fn sparse_pair_does_not_ratchet_down_a_clear_low_rate_path() {
        let t = Instant::now();
        let mut q = QueueDelay::default();
        for n in 0..10 {
            let now = t + Duration::from_millis(n * 25);
            assert_eq!(
                q.loss_backoff(now, 2_000_000, 5, if n == 0 { 2 } else { 0 }, true),
                None
            );
        }
        let next = t + Duration::from_secs(1);
        assert_eq!(q.loss_backoff(next, 2_000_000, 18, 2, true), None);
        assert!(
            q.loss_backoff(next + Duration::from_millis(25), 2_000_000, 6, 1, true)
                .is_some()
        );
        assert_eq!(q.loss_backoff(next, 2_000_000, 18, 2, true), None);
        q.growing = true;
        assert!(
            q.loss_backoff(next + Duration::from_millis(25), 2_000_000, 5, 0, true)
                .is_some()
        );
    }

    #[test]
    fn sparse_loss_accumulates_only_in_a_short_window() {
        let t = Instant::now();
        let mut queue = QueueDelay::default();
        let mut update = |ms, lost| {
            queue.loss_backoff(
                t + Duration::from_millis(ms),
                1_200_000,
                10 - lost,
                lost,
                false,
            )
        };
        assert_eq!(update(0, 1), None);
        assert_eq!(update(100, 1), Some(1_140_000));
        assert_eq!(update(200, 1), None);
        assert_eq!(update(500, 0), None);
        assert_eq!(update(600, 0), None);
    }

    #[test]
    fn full_report_includes_previous_sparse_losses_once() {
        let t = Instant::now();
        let mut queue = QueueDelay::default();
        assert_eq!(queue.loss_backoff(t, 8_000_000, 11, 4, false), None);
        let next = t + Duration::from_millis(100);
        assert_eq!(
            queue.loss_backoff(next, 8_000_000, 25, 0, false),
            Some(7_600_000)
        );
        assert_eq!(queue.loss_backoff(next, 8_000_000, 25, 0, false), None);
    }

    #[test]
    fn short_window_loss_backs_off_in_bounded_steps() {
        let t = Instant::now();
        let mut queue = QueueDelay::default();
        assert_eq!(queue.loss_backoff(t, 8_000_000, 100, 0, false), None);
        assert_eq!(queue.loss_backoff(t, 8_000_000, 97, 3, false), None);
        // Too few packets in the window to judge.
        assert_eq!(queue.loss_backoff(t, 8_000_000, 10, 9, false), None);
        // The combined window lost 19 out of 119 packets.
        assert_eq!(
            queue.loss_backoff(t, 8_000_000, 90, 10, false),
            Some(7_361_345)
        );
        assert_eq!(
            queue.loss_backoff(t, 8_000_000, 20, 80, false),
            Some(5_600_000)
        );
        assert_eq!(
            queue.loss_backoff(t, 1_200_000, 50, 50, false),
            Some(AUTO_FLOOR)
        );
        assert_eq!(queue.loss_backoff(t, AUTO_FLOOR, 50, 50, false), None);
    }

    #[test]
    fn only_a_fresh_delay_spike_accelerates_a_loss_cut_once() {
        let t = Instant::now();
        let mut queue = QueueDelay::default();
        queue.observe(t, 11.);
        let t = t + Duration::from_secs(1);
        queue.observe(t, 46.);
        assert_eq!(queue.loss_backoff(t, 8_000_000, 98, 2, false), None);
        assert_eq!(
            queue.loss_backoff(t, 8_000_000, 90, 10, false),
            Some(5_600_000)
        );
        assert_eq!(
            queue.loss_backoff(t, 8_000_000, 90, 10, false),
            Some(7_600_000)
        );
        queue.observe(t + Duration::from_secs(1), 80.);
        assert!(!queue.take_congestion(t + Duration::from_secs(1)));
        assert_eq!(
            queue.loss_backoff(t + Duration::from_secs(3), 8_000_000, 90, 10, false),
            Some(7_600_000)
        );
    }

    #[test]
    fn manual_rate_reaches_encoder_without_an_implicit_pixel_or_fps_cap() {
        for &mbps in BITRATE_PRESETS {
            assert_eq!(
                initial_bitrate(Some(mbps), Some((1280, 720)), 30),
                u32::from(mbps) * 1_000_000
            );
        }
        assert_eq!(auto_ceiling(1920, 1080, 200), 41_472_000);
        assert_eq!(auto_ceiling(1280, 720, 30), 2_764_800);
        assert_eq!(auto_ceiling(u32::MAX, u32::MAX, 240), 100_000_000);
    }

    #[test]
    fn auto_seed_uses_actual_picture_size_and_bounds_startup_on_an_unknown_route() {
        assert_eq!(initial_bitrate(None, None, 60), 2_500_000);
        assert_eq!(initial_bitrate(None, Some((0, 0)), 60), 2_500_000);
        assert_eq!(initial_bitrate(None, Some((1280, 720)), 30), 1_382_400);
        assert_eq!(initial_bitrate(None, Some((1920, 1080)), 60), 6_220_800);
        assert_eq!(initial_bitrate(None, Some((3420, 2148)), 60), 16_000_000);
        assert_eq!(initial_bitrate(Some(2), Some((3420, 2148)), 60), 2_000_000);
    }

    #[test]
    fn fast_probe_needs_two_clean_active_intervals_and_sustained_demand() {
        let start = Instant::now();
        let initial = 8_000_000;
        for (first_loss, clear, frames, bytes, expected) in [
            (Some(0.), true, 60, 900_000, 10_000_000),
            (Some(0.), true, 60, 100_000, initial),
            (Some(0.), true, 1, 150_000, initial),
            (Some(0.), false, 60, 900_000, initial),
            (Some(0.01), true, 60, 900_000, initial),
            (None, true, 60, 900_000, initial),
        ] {
            let mut probe = AutoProbe::new(start);
            probe.observe(bytes, frames, first_loss, clear);
            probe.observe(bytes, frames, Some(0.), true);
            let now = start + AUTO_PROBE / 2;
            assert_eq!(probe.target(now, 60, initial, 12_000_000, false), expected);
        }
    }

    #[test]
    fn auto_recovers_at_thirteen_actual_frames_per_second_on_a_healthy_route() {
        let start = Instant::now();
        let mut probe = AutoProbe::new(start);
        for second in 1..=4 {
            // 570 kbit/s on a 2.5 Mbit/s nominal encoder, matching a busy 13/60 FPS source.
            probe.observe(71_250, 13, Some(0.), false);
            let next = probe.target(
                start + Duration::from_secs(second),
                60,
                2_500_000,
                44_000_000,
                false,
            );
            assert_eq!(next, if second == 4 { 3_125_000 } else { 2_500_000 });
        }
    }

    #[test]
    fn an_encoder_dropping_most_frames_can_recover_after_congestion() {
        let start = Instant::now();
        let mut probe = AutoProbe::new(start);
        for _ in 0..4 {
            probe.observe(115_000, 1, Some(0.), false);
        }
        assert_eq!(
            probe.target(start + AUTO_PROBE, 60, AUTO_FLOOR, 16_000_000, false),
            1_250_000
        );

        // One large IDR in a single update on a quiet desktop is not sustained demand.
        probe.observe(600_000, 1, Some(0.), false);
        assert_eq!(
            probe.target(start + 2 * AUTO_PROBE, 60, AUTO_FLOOR, 16_000_000, false),
            AUTO_FLOOR
        );
    }

    #[test]
    fn auto_probes_partial_frame_cadence_and_waits_for_receiver_feedback() {
        let start = Instant::now();
        let mut probe = AutoProbe::new(start);
        let cap = 4_000_000;
        let ceiling = auto_ceiling(1920, 1080, 200);
        for second in 1..=8 {
            // 60 pictures/s and 1.9 Mbit/s with a nominal 200 FPS encoder.
            probe.observe(237_500, 60, (second == 5).then_some(0.), false);
            let now = start + Duration::from_secs(second);
            let rate = probe.target(now, 200, cap, ceiling, false);
            assert_eq!(rate, if second == 8 { 5_000_000 } else { cap });
        }
        let now = start + Duration::from_secs(9);
        probe.observe(237_500, 60, Some(0.1), false);
        assert_eq!(probe.target(now, 200, 5_000_000, ceiling, true), 3_333_333);
        probe.observe(237_500, 60, Some(0.), false);
        assert_eq!(
            probe.target(now + Duration::from_secs(1), 200, cap, ceiling, false),
            cap
        );
    }

    #[test]
    fn auto_keeps_idle_screens_small_and_respects_network_and_pixel_limits() {
        let start = Instant::now();
        let end = start + AUTO_PROBE;
        let mut probe = AutoProbe::new(start);
        probe.observe(35_000, 1, Some(0.), false);
        assert_eq!(
            probe.target(end, 200, 4_000_000, 40_000_000, false),
            4_000_000
        );
        assert_eq!(
            probe.target(end, 60, 1_100_000, 8_000_000, true),
            AUTO_FLOOR
        );
        assert_eq!(
            probe.target(end, 60, 8_000_000, 3_000_000, false),
            3_000_000
        );
    }
}
