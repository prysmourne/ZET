use crate::{audio, video_repair::Protection};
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
        self.previous = feedback;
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
}

impl QueueDelay {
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
        self.rising = if rtt_ms > floor + (floor * 0.5).max(15.) {
            self.rising.saturating_add(1)
        } else {
            0
        };
        self.samples.push_back((now, rtt_ms));
    }

    pub fn congested(&self, now: Instant) -> bool {
        self.rising >= 2
            && self
                .samples
                .back()
                .is_some_and(|(at, _)| now - *at < Duration::from_secs(2))
    }
}

/// Transport-wide feedback arrives every 100 ms, long before a ping can show
/// queue growth. Back off at once on loss in one short window, by at most 30%.
pub(super) fn loss_backoff(bps: u32, received: u32, lost: u32) -> Option<u32> {
    let total = received.saturating_add(lost);
    if total < 20 {
        return None;
    }
    let loss = f64::from(lost) / f64::from(total);
    let next = (f64::from(bps) * (1. - loss / 2.).max(0.7)).round() as u32;
    (loss >= 0.05 && bps > AUTO_FLOOR).then(|| next.max(AUTO_FLOOR))
}

#[derive(Clone, Copy)]
pub(super) struct MediaRates {
    pub video: u32,
    pub repair: u32,
    pub audio: u32,
}

impl MediaRates {
    pub fn new(total: u32, sound: bool, mode: Protection) -> Self {
        // Ten-ms stereo packets use the Opus target plus a header allowance.
        // The repair sender charges both message bytes and transport headers.
        let audio = if sound {
            audio::BITRATE_BPS + 80 * 8 * (audio::RATE / audio::FRAMES as u32)
        } else {
            0
        };
        let remaining = total.saturating_sub(audio);
        let video = (u64::from(remaining) * 100 / u64::from(100 + mode.nominal_percent())) as u32;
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

pub(super) struct AutoProbe {
    start: Instant,
    bytes: u64,
    frames: u64,
    active_samples: u8,
    reported: bool,
}

impl AutoProbe {
    pub fn new(start: Instant) -> Self {
        Self {
            start,
            bytes: 0,
            frames: 0,
            active_samples: 0,
            reported: false,
        }
    }

    pub fn observe(&mut self, bytes: u64, frames: u64, loss: Option<f64>) {
        self.bytes += bytes;
        self.frames += frames;
        if frames != 0 {
            self.active_samples = self.active_samples.saturating_add(1);
        }
        self.reported |= loss.is_some();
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
        } else if elapsed >= AUTO_PROBE {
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
        } else if now - self.start >= AUTO_PROBE {
            *self = Self::new(now);
            (bps + bps / 4).min(ceiling)
        } else {
            bps
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repair_requires_expired_media_and_stops_after_a_quiet_period() {
        let t = Instant::now();
        let mut delivery = Delivery::default();
        let feedback = |expired, recovered| RepairFeedback { expired, recovered };
        delivery.observe(t, feedback(0, 0), Some(80.));
        assert_eq!(delivery.mode(t), Protection::Off);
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
    fn a_busy_link_shares_its_cap_and_recovers_without_overshooting() {
        let t = Instant::now();
        let mut probe = AutoProbe::new(t);
        let total = probe.manual_target(t, 8_000_000, 8_000_000, true);
        assert!(total < 8_000_000);
        for mode in [Protection::Off, Protection::Reference, Protection::Strong] {
            let rates = MediaRates::new(total, true, mode);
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
        assert!(!queue.congested(t + Duration::from_secs(1)));
        queue.observe(t + Duration::from_secs(2), 44.);
        assert!(queue.congested(t + Duration::from_secs(2)));
        queue.observe(t + Duration::from_secs(3), 9.);
        assert!(!queue.congested(t + Duration::from_secs(3)));
    }

    #[test]
    fn short_window_loss_backs_off_in_bounded_steps() {
        assert_eq!(loss_backoff(8_000_000, 100, 0), None);
        assert_eq!(loss_backoff(8_000_000, 97, 3), None);
        // Too few packets in the window to judge.
        assert_eq!(loss_backoff(8_000_000, 10, 9), None);
        assert_eq!(loss_backoff(8_000_000, 90, 10), Some(7_600_000));
        assert_eq!(loss_backoff(8_000_000, 20, 80), Some(5_600_000));
        assert_eq!(loss_backoff(1_200_000, 50, 50), Some(AUTO_FLOOR));
        assert_eq!(loss_backoff(AUTO_FLOOR, 50, 50), None);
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
    fn auto_recovers_at_thirteen_actual_frames_per_second_on_a_healthy_route() {
        let start = Instant::now();
        let mut probe = AutoProbe::new(start);
        for second in 1..=4 {
            // 570 kbit/s on a 2.5 Mbit/s nominal encoder, matching a busy 13/60 FPS source.
            probe.observe(71_250, 13, Some(0.));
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
            probe.observe(115_000, 1, Some(0.));
        }
        assert_eq!(
            probe.target(start + AUTO_PROBE, 60, AUTO_FLOOR, 16_000_000, false),
            1_250_000
        );

        // One large IDR in a single update on a quiet desktop is not sustained demand.
        probe.observe(600_000, 1, Some(0.));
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
            probe.observe(237_500, 60, (second == 5).then_some(0.));
            let now = start + Duration::from_secs(second);
            let rate = probe.target(now, 200, cap, ceiling, false);
            assert_eq!(rate, if second == 8 { 5_000_000 } else { cap });
        }
        let now = start + Duration::from_secs(9);
        probe.observe(237_500, 60, Some(0.1));
        assert_eq!(probe.target(now, 200, 5_000_000, ceiling, true), 3_333_333);
        probe.observe(237_500, 60, Some(0.));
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
        probe.observe(35_000, 1, Some(0.));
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
