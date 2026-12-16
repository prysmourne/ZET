use super::{
    CaptureInterval, HostOptions,
    bitrate::{AutoProbe, Delivery, MediaRates, QueueDelay, RepairFeedback, auto_ceiling},
    transport::{SentFrame, Transport},
};
use crate::capture::{Stats, Stream};
use crate::rtc::RttProbe;
use crate::video_repair::Protection;
use serde_json::{Value, json};
use std::time::{Duration, Instant};

pub(super) struct Counters {
    bytes: u64,
    packets: u64,
    frames: u64,
    partial_failed: bool,
    write_time: Duration,
    pacer_wait: Duration,
    encoded_to_last_rtp: Vec<Duration>,
    pub buffer: Option<&'static str>,
    rtt_ms: Option<f64>,
    rtt: RttProbe,
    seq: u64,
    last: Instant,
    prev: Stats,
    probe: AutoProbe,
    budget: u32,
    restore_to: u32,
    pub rates: MediaRates,
    delivery: Delivery,
    queue: QueueDelay,
    prev_repair_bytes: u64,
    sound: bool,
    protection: Protection,
    backoff: Option<Instant>,
    clean_report: Option<Instant>,
}

impl Counters {
    pub fn new(start: Instant, prev: Stats, budget: u32, sound: bool, z1: bool) -> Self {
        Self {
            bytes: 0,
            packets: 0,
            frames: 0,
            partial_failed: false,
            write_time: Duration::ZERO,
            pacer_wait: Duration::ZERO,
            encoded_to_last_rtp: Vec::new(),
            buffer: None,
            rtt_ms: None,
            rtt: RttProbe::default(),
            seq: 0,
            last: start,
            prev,
            probe: AutoProbe::new(start),
            budget,
            restore_to: 0,
            rates: MediaRates::new(budget, sound, Default::default(), z1),
            delivery: Delivery::default(),
            queue: QueueDelay::default(),
            prev_repair_bytes: 0,
            sound,
            protection: Protection::Off,
            backoff: None,
            clean_report: None,
        }
    }

    pub fn sent(&mut self, sent: &SentFrame) -> bool {
        self.packets += sent.packets;
        let Some(frame) = &sent.completed else {
            self.partial_failed = !sent.end_of_picture;
            return false;
        };
        self.write_time += frame.work;
        self.bytes += frame.bytes;
        self.pacer_wait += frame.pacer_wait;
        if !sent.end_of_picture || std::mem::take(&mut self.partial_failed) {
            return false;
        }
        self.frames += 1;
        if let Some(elapsed) = frame.encoded_to_last_rtp {
            self.encoded_to_last_rtp.push(elapsed);
        }
        true
    }

    fn take_rtp_latency(&mut self) -> (Option<f64>, Option<f64>) {
        let times = &mut self.encoded_to_last_rtp;
        if times.is_empty() {
            return (None, None);
        }
        let n = times.len();
        let mean_ms = times.iter().sum::<Duration>().as_secs_f64() * 1000.0 / n as f64;
        // Nearest-rank p95 over this tick's frames. Keep the allocation for the next tick.
        let p95 = *times.select_nth_unstable(n - 1 - n / 20).1;
        times.clear();
        (Some(mean_ms), Some(p95.as_secs_f64() * 1000.0))
    }

    pub fn ping(&mut self, now: Instant) -> u64 {
        self.seq = self.seq.wrapping_add(1);
        if self.rtt.sent(self.seq, now) {
            self.rtt_ms = None;
        }
        self.seq
    }
    pub fn pong(&mut self, seq: u64, now: Instant, media_rtt: Option<f64>) {
        if let Some(elapsed) = self.rtt.reply(seq, now) {
            let ms = elapsed.as_secs_f64() * 1000.0;
            self.rtt_ms = Some(ms);
            self.queue.observe(now, media_rtt.unwrap_or(ms));
        }
    }

    pub async fn feedback(
        &mut self,
        feedback: RepairFeedback,
        now: Instant,
        source: &Stream,
        rtc: &mut Transport,
    ) -> Result<(), String> {
        rtc.prepare_repair().await;
        self.delivery
            .observe(now, feedback, rtc.z1_rtt_ms().or(self.rtt_ms));
        let previous = self.protection;
        if self.delivery.mode(now) != previous {
            self.update_protection(source, rtc, now, self.sound);
            if self.protection != previous {
                rtc.try_send(json!({
                    "type": "repair-mode",
                    "active": self.protection != Protection::Off
                }))
                .await?;
            }
        }
        Ok(())
    }

    fn update_protection(
        &mut self,
        source: &Stream,
        rtc: &mut Transport,
        now: Instant,
        include_audio: bool,
    ) {
        let mode = self.delivery.mode(now);
        let offered = MediaRates::new(self.budget, include_audio, mode, rtc.using_z1());
        let active = rtc.set_protection(mode, offered.repair);
        let rates = if active == mode {
            offered
        } else {
            MediaRates::new(self.budget, include_audio, active, rtc.using_z1())
        };
        if rates.video != self.rates.video {
            source.set_bitrate(rates.video);
        }
        if rates.video + rates.repair < self.rates.video + self.rates.repair {
            rtc.limit_in_flight(rates.video + rates.repair);
        }
        self.rates = rates;
        self.sound = include_audio;
        self.protection = active;
    }

    fn clear_path(&self, now: Instant) -> bool {
        self.clean_report
            .is_some_and(|at| now - at < Duration::from_secs(2))
            && self.queue.near_baseline(now)
    }

    pub fn can_finish_early(&self, now: Instant) -> bool {
        self.clear_path(now) && self.protection == Protection::Off
    }

    pub fn burst_rate(&self, now: Instant) -> u32 {
        self.queue.burst_rate(now)
    }

    // Z1 charges both original and parity datagrams to the same pacer.
    // The encoder and retransmission budgets must not inherit burst capacity.
    pub fn pacing_rate(&self, z1: bool) -> u32 {
        if z1 {
            self.rates.video + self.rates.repair
        } else {
            self.rates.video
        }
    }

    // Both fast feedback and the one-second controller can reduce the
    // budget. Further cuts must not erase the previous operating point.
    fn track_budget(&mut self, previous: u32) {
        if self.budget < previous {
            self.restore_to = self.restore_to.max(previous);
        } else if self.budget >= self.restore_to {
            self.restore_to = 0;
        }
    }

    fn recovery_rate(&self, fps: u16, seconds: f64, peak: u32, recent: u32) -> u32 {
        let frames = self.frames as f64;
        let target = f64::from(fps);
        let full_fps = frames >= seconds * target * 0.8;
        let spare = peak >= self.budget.saturating_mul(2);
        let paced = self.frames != 0 && self.pacer_wait.as_secs_f64() * target >= 2. * frames;
        let busy = self.restore_to > self.budget
            && self.queue.clean_interval()
            && self.frames > 1
            && self.bytes as f64 * 8. >= seconds * f64::from(self.rates.video) * 0.8;
        if spare && (paced || (busy && !full_fps)) {
            // VideoToolbox can spend the whole allocation at half frame rate
            // even after the pacer stops blocking.
            peak / 5 * 4
        } else if busy && spare && recent >= self.budget.saturating_mul(4) {
            // At full FPS, double the budget only with two fresh measurements
            // showing at least twice the maximum proposed allocation.
            self.restore_to
        } else if busy
            && full_fps
            && peak == 0
            && recent == 0
            && self.bytes < self.frames * (4 * crate::z1::PART as u64)
            && self.queue.peak_growth_us.is_some_and(|us| us <= 1_000)
        {
            // A whole second of tiny pictures can give no burst sample.
            // Probe in half steps only with sub-millisecond queue growth.
            self.restore_to.min(self.budget + self.budget / 8)
        } else {
            0
        }
    }

    fn feedback_budget(
        &mut self,
        now: Instant,
        sample: &super::media::FeedbackSample,
        z1: bool,
    ) -> Option<u32> {
        let mut delay_cut = self.queue.timing(now, sample, self.budget);
        if z1
            && sample
                .growth_us
                .is_some_and(|us| us > crate::z1::QUEUE_GROWTH_US)
        {
            delay_cut = delay_cut
                .map(|target| QueueDelay::drain_target(self.budget, target, sample.delivery_bps));
        }
        if sample.lost != 0 || self.queue.growing() {
            self.clean_report = None;
        }
        let pressure = sample
            .pressure_bps
            .and_then(|rate| QueueDelay::pressure_target(self.budget, rate));
        // Loss and queue reports may still describe packets sent before a
        // small cut. A train measuring a lower bottleneck is independent:
        // applying 80% of that rate cannot trigger another cut at that rate.
        let settle = Duration::from_millis(self.rtt_ms.map_or(0, |ms| ms as u64) + 100)
            .max(Duration::from_millis(500));
        if self.backoff.is_some_and(|at| now - at < settle) {
            return pressure;
        }
        let loss_cut = self
            .queue
            .loss_backoff(now, self.budget, sample.received, sample.lost, z1);
        loss_cut.into_iter().chain(delay_cut).chain(pressure).min()
    }

    /// Reacts to transport feedback between the one-second samples.
    pub fn react(&mut self, source: &Stream, rtc: &Transport, now: Instant) {
        let Some(budget) = self.feedback_budget(now, &rtc.take_feedback(), rtc.using_z1()) else {
            return;
        };
        let previous = std::mem::replace(&mut self.budget, budget);
        self.track_budget(previous);
        self.clean_report = None;
        self.backoff = Some(now);
        // Discard evidence of spare capacity from before the cut.
        self.probe = AutoProbe::new(now);
        self.rates = MediaRates::new(budget, self.sound, self.protection, rtc.using_z1());
        rtc.limit_in_flight(self.rates.video + self.rates.repair);
        source.set_bitrate(self.rates.video);
        rtc.set_repair_rate(self.rates.repair);
    }

    pub async fn sample(
        &mut self,
        source: &Stream,
        options: &HostOptions,
        fps: u16,
        rtc: &mut Transport,
        now: Instant,
    ) -> (Value, CaptureInterval) {
        let seconds = now.duration_since(self.last).as_secs_f64();
        let stats = source.stats();
        let captured = stats
            .captured_frames
            .saturating_sub(self.prev.captured_frames);
        let encoded = stats
            .encoded_frames
            .saturating_sub(self.prev.encoded_frames);
        let timed = stats.timed_frames.saturating_sub(self.prev.timed_frames);
        let encode_total = stats
            .capture_to_encoded_us
            .saturating_sub(self.prev.capture_to_encoded_us);
        let (width, height) = source.dimensions();
        let kbps = self.bytes as f64 * 0.008 / seconds;
        let frame_ms =
            |t: Duration| (self.frames != 0).then(|| t.as_secs_f64() * 1000.0 / self.frames as f64);
        let write_ms = frame_ms(self.write_time);
        let pacer_wait_ms = frame_ms(self.pacer_wait);
        let capture_to_encoded_ms =
            (timed != 0).then(|| encode_total as f64 / 1000.0 / timed as f64);
        let loss = rtc.take_loss();
        let sound = rtc.sound_stats();
        let (parity_packets, parity_bytes, skipped) = rtc.repair_totals();
        let repair_bytes = parity_bytes.saturating_sub(self.prev_repair_bytes);
        self.prev_repair_bytes = parity_bytes;
        // A fast backoff during this interval already answered the same loss.
        let congested = self
            .backoff
            .is_none_or(|at| now - at >= Duration::from_secs(1))
            && (self.queue.take_congestion(now)
                || loss.is_some_and(|v| v >= 0.02)
                || write_ms.is_some_and(|ms| ms >= 2000. / f64::from(fps)));
        if congested
            || loss.is_some_and(|v| v > 0.)
            || self
                .backoff
                .is_some_and(|at| now - at < Duration::from_secs(2))
        {
            self.clean_report = None;
        } else if loss == Some(0.) {
            self.clean_report = Some(now);
        }
        let previous_budget = self.budget;
        let capacity = std::mem::take(&mut self.queue.peak_burst_bps);
        let recovery = if rtc.using_z1() && loss == Some(0.) && self.clear_path(now) {
            self.recovery_rate(fps, seconds, capacity, rtc.z1_capacity(now))
        } else {
            0
        };
        if let Some(mbps) = options.bitrate_mbps {
            // A reopened link can deliver bursts much faster than the reduced
            // budget. Require two clean intervals near the RTT floor before
            // shortening recovery. A quiet but still narrow link probes slowly.
            let spare = self.clean_report.is_some()
                && self.queue.near_baseline(now)
                && self.burst_rate(now) >= self.budget.saturating_mul(2);
            self.probe.observe_clear(self.frames, loss, spare);
            self.budget =
                self.probe
                    .manual_target(now, self.budget, u32::from(mbps) * 1_000_000, congested);
        } else {
            // Compare encoded payload to its own allocation. Parity traffic is not
            // evidence that the video encoder would use a higher quality setting.
            let equivalent = self.bytes.saturating_mul(u64::from(self.budget))
                / u64::from(self.rates.video.max(1));
            self.probe
                .observe(equivalent, self.frames, loss, self.can_finish_early(now));
            let base = auto_ceiling(width, height, fps);
            let spare = if rtc.using_z1() && self.can_finish_early(now) {
                self.burst_rate(now)
            } else {
                0
            };
            let ceiling = if rtc.using_z1() {
                super::bitrate::quality_ceiling(base, self.budget, spare)
            } else {
                base
            };
            self.budget = self.probe.target(now, fps, self.budget, ceiling, congested);
            // The ordinary demand probe still has to approve a raise. On a
            // reopened Z1 path, recover up to twice the previous allocation
            // while using at most half the measured burst capacity.
            if self.budget > previous_budget && loss == Some(0.) {
                self.budget = self
                    .budget
                    .max((spare / 2).min(previous_budget * 2).min(ceiling));
            }
        }
        if rtc.using_z1() {
            self.budget = self.queue.limit_growth(
                previous_budget,
                self.budget,
                capacity,
                self.restore_to > previous_budget,
            );
        }
        if recovery > self.budget {
            let cap = options.bitrate_mbps.map_or_else(
                || auto_ceiling(width, height, fps),
                |mbps| u32::from(mbps) * 1_000_000,
            );
            self.budget = self.budget.max(recovery.min(previous_budget * 2).min(cap));
        }
        self.budget = self.queue.limit_probe(now, previous_budget, self.budget);
        self.track_budget(previous_budget);
        let include_audio = sound.as_ref().is_some_and(|s| s.state != "unavailable");
        self.update_protection(source, rtc, now, include_audio);
        let rates = self.rates;
        let active = self.protection;
        let capture =
            CaptureInterval::new(std::mem::replace(&mut self.prev, stats), stats, seconds);
        #[cfg(windows)]
        let windows_api = source.capture_backend();
        #[cfg(not(windows))]
        let windows_api: Option<crate::capture::WindowsCaptureApi> = None;
        let (send_ms, send_p95_ms) = self.take_rtp_latency();
        let mut sample = json!({
            "width": width,
            "height": height,
            "codec": source.codec().mime(),
            "sourceFps": captured as f64 / seconds,
            "windowsCaptureApi": windows_api,
            "dxgiEventActive": stats.dxgi_event_active,
            "desktopUpdateFps": capture.desktop_update_fps(),
            "fps": encoded as f64 / seconds,
            "sentFps": self.frames as f64 / seconds,
            "encodedFrames": stats.encoded_frames,
            "sourceFrames": stats.captured_frames,
            "bitrateKbps": kbps,
            "packetsSentInterval": self.packets,
            "rttMs": self.rtt_ms,
            "bufferMode": self.buffer,
            "targetFps": fps,
            "captureSettingsFps": fps,
            "wgcHighRateActive": stats.wgc_high_rate_active,
            "captureWidthLimit": options.limit.map(|s| s.width),
            "captureHeightLimit": options.limit.map(|s| s.height),
            "videoProfile": options.profile(fps),
            "videoBitrateLimitMbps": options.bitrate_mbps,
            "requestedBitrateCapKbps": f64::from(rates.video) / 1000.0,
            "mediaBudgetKbps": f64::from(self.budget) / 1000.,
            "repairBudgetKbps": f64::from(rates.repair) / 1000.,
            "audioBudgetKbps": f64::from(rates.audio) / 1000.,
            "repairPercent": active.nominal_percent(rtc.using_z1()),
            "repairPacketsSent": parity_packets, "repairPacketsSkipped": skipped,
            "repairKbps": repair_bytes as f64 * 0.008 / seconds,
            "systemAudio": sound,
            "encoderImplementation": source.encoder(),
            "powerEfficientEncoder": null,
            "captureToEncodedMs": capture_to_encoded_ms,
            // Native RTP writes expose sender work, not the remote or OS packet queue.
            "rtpWriteMs": write_ms,
            "encodedToLastRtpMs": send_ms,
            "encodedToLastRtpP95Ms": send_p95_ms,
            "pacerWaitMs": pacer_wait_ms,
            "sendQueueMs": null,
            "encodeMs": null,
            "fractionLost": loss
        });
        if rtc.using_z1() {
            sample["z1PeakBurstKbps"] = json!(capacity / 1000);
        }
        sample["z1RttMs"] = json!(rtc.z1_rtt_ms());
        sample["twccBurstKbps"] = json!(if self.can_finish_early(now) {
            self.burst_rate(now) / 1000
        } else {
            0
        });
        sample["twccPeakGrowthMs"] =
            json!(self.queue.peak_growth_us.take().map(|us| us as f64 / 1000.));
        self.last = now;
        self.bytes = 0;
        self.frames = 0;
        self.packets = 0;
        self.write_time = Duration::ZERO;
        self.pacer_wait = Duration::ZERO;
        (sample, capture)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reopened_path_recovers_a_saturated_half_rate_encoder_but_not_an_idle_desktop() {
        let now = Instant::now();
        let mut c = Counters::new(now, Stats::default(), 2_449_000, true, true);
        c.frames = 30;
        c.bytes = 2_103_000 / 8;
        c.pacer_wait = Duration::from_millis(60);
        c.queue.peak_growth_us = Some(1_000);
        let rate = |c: &Counters, fps| c.recovery_rate(fps, 1., 8_000_000, 0);
        assert_eq!(rate(&c, 60), 0);
        c.track_budget(8_000_000);
        assert_eq!(rate(&c, 60), 6_400_000);
        assert_eq!(rate(&c, 30), 0);
        c.queue.peak_growth_us = Some(9_000);
        assert_eq!(rate(&c, 60), 0);
        c.queue.peak_growth_us = Some(1_000);
        c.bytes /= 4;
        assert_eq!(rate(&c, 60), 0);
        c.pacer_wait = Duration::from_millis(1_010);
        assert_eq!(rate(&c, 60), 6_400_000);
        c.frames = 0;
        assert_eq!(rate(&c, 60), 0);
    }

    #[test]
    fn full_rate_recovery_requires_current_spare_capacity_and_ends_at_the_old_budget() {
        let mut c = Counters::new(Instant::now(), Stats::default(), 4_000_000, true, true);
        c.frames = 60;
        c.bytes = 3_600_000 / 8;
        c.queue.peak_growth_us = Some(1_000);
        let rate = |c: &Counters, recent| c.recovery_rate(60, 1., 32_000_000, recent);
        assert_eq!(rate(&c, 32_000_000), 0);
        c.track_budget(7_500_000);
        assert_eq!(rate(&c, 0), 0);
        assert_eq!(rate(&c, 15_999_999), 0);
        assert_eq!(rate(&c, 16_000_000), 7_500_000);
        c.queue.peak_growth_us = Some(9_000);
        assert_eq!(rate(&c, 32_000_000), 0);
        c.queue.peak_growth_us = Some(1_000);
        c.bytes /= 4;
        assert_eq!(rate(&c, 32_000_000), 0);
        c.bytes *= 4;
        c.budget = 3_000_000;
        c.track_budget(4_000_000);
        assert_eq!(c.restore_to, 7_500_000);
        c.budget = 7_500_000;
        c.track_budget(3_000_000);
        assert_eq!(c.restore_to, 0);
        assert_eq!(rate(&c, 32_000_000), 0);
    }

    #[test]
    fn no_burst_evidence_allows_only_a_small_probe_after_a_quiet_busy_interval() {
        let mut c = Counters::new(Instant::now(), Stats::default(), 4_000_000, true, true);
        c.frames = 240;
        c.bytes = 3_600_000 / 8;
        c.track_budget(8_000_000);
        c.queue.peak_growth_us = Some(900);
        assert_eq!(c.recovery_rate(240, 1., 0, 0), 4_500_000);
        assert_eq!(c.recovery_rate(240, 1., 5_000_000, 0), 0);
        c.frames = 60;
        assert_eq!(c.recovery_rate(60, 1., 0, 0), 0);
        c.frames = 240;
        c.queue.peak_growth_us = Some(1_500);
        assert_eq!(c.recovery_rate(240, 1., 0, 0), 0);
        c.queue.peak_growth_us = Some(500);
        c.frames = 20;
        assert_eq!(c.recovery_rate(240, 1., 0, 0), 0);
    }

    #[test]
    fn slow_queue_growth_reverses_a_probe_without_waiting_for_more_packets() {
        let start = Instant::now();
        let mut c = Counters::new(start, Stats::default(), 5_000_000, true, true);
        let sample = super::super::media::FeedbackSample {
            sustained_delay: true,
            ..Default::default()
        };
        assert_eq!(c.feedback_budget(start, &sample, true), Some(4_500_000));
        c.backoff = Some(start);
        assert_eq!(c.feedback_budget(start, &sample, true), None);
    }

    #[test]
    fn only_sustained_growth_drains_at_the_short_picture_rate() {
        let start = Instant::now();
        let mut c = Counters::new(start, Stats::default(), 8_000_000, true, true);
        let sample = super::super::media::FeedbackSample {
            received: 12,
            growth_us: Some(8_600),
            delivery_bps: 4_820_833,
            ..Default::default()
        };
        assert_eq!(c.feedback_budget(start, &sample, true), None);
        let now = start + Duration::from_millis(25);
        assert_eq!(c.feedback_budget(now, &sample, true), Some(4_000_000));
        let overlapping = super::super::media::FeedbackSample {
            sustained_delay: true,
            ..sample
        };
        assert_eq!(c.feedback_budget(now, &overlapping, true), Some(4_000_000));
        assert_eq!(c.queue.burst_rate(now), 0);
    }

    #[test]
    fn new_bottleneck_can_override_a_recent_mild_cut_but_same_signal_cannot_compound() {
        let start = Instant::now();
        let mut c = Counters::new(start, Stats::default(), 4_250_000, true, true);
        c.backoff = Some(start);
        let sample = super::super::media::FeedbackSample {
            pressure_bps: Some(1_250_000),
            received: 10,
            lost: 5,
            ..Default::default()
        };
        let now = start + Duration::from_millis(30);
        assert_eq!(c.feedback_budget(now, &sample, true), Some(1_000_000));
        c.budget = 1_000_000;
        assert_eq!(c.feedback_budget(now, &sample, true), None);
    }

    #[test]
    fn early_finish_requires_fresh_loss_and_delay_measurements() {
        let t = Instant::now();
        let mut c = Counters::new(t, Stats::default(), 8_000_000, false, false);
        c.queue.observe(t, 9.);
        let t = t + Duration::from_secs(1);
        c.queue.observe(t, 10.);
        assert!(!c.can_finish_early(t));
        c.clean_report = Some(t);
        assert!(c.can_finish_early(t));
        assert!(!c.can_finish_early(t + Duration::from_secs(2)));
        c.protection = Protection::Reference;
        assert!(!c.can_finish_early(t));
        c.protection = Protection::Off;
        c.queue.observe(t, 21.);
        assert!(!c.can_finish_early(t));
    }

    #[test]
    fn z1_pacer_includes_parity_but_excludes_stereo() {
        let now = Instant::now();
        let mut c = Counters::new(now, Stats::default(), 8_000_000, true, true);
        for mode in [Protection::Off, Protection::Reference, Protection::Strong] {
            c.rates = MediaRates::new(c.budget, true, mode, true);
            c.protection = mode;
            assert_eq!(c.pacing_rate(true), 7_680_000);
            assert_eq!(c.pacing_rate(false), c.rates.video);
        }
        assert!(c.rates.repair >= 2 * (crate::z1::MTU as u32 + 48) * 8 * 60);
    }

    #[test]
    fn sender_intervals_distinguish_no_packets_no_stamp_and_no_pacing() {
        use super::super::transport::{CompletedFrame, Pacer};
        let now = Instant::now();
        let mut counts = Counters::new(now, Stats::default(), 8_000_000, false, false);
        let mut sent = SentFrame {
            end_of_picture: true,
            packets: 0,
            completed: None,
            pacer: Pacer::new(now, 60),
        };
        counts.sent(&sent);
        sent.packets = 1;
        counts.sent(&sent); // Partial frame, one packet actually written.
        assert_eq!((counts.frames, counts.bytes, counts.packets), (0, 0, 1));
        sent.completed = Some(CompletedFrame {
            bytes: 5,
            work: Duration::ZERO,
            pacer_wait: Duration::ZERO,
            encoded_to_last_rtp: None,
        });
        counts.sent(&sent);
        let frame = sent.completed.as_mut().unwrap();
        frame.pacer_wait = Duration::from_millis(4);
        frame.encoded_to_last_rtp = Some(Duration::from_millis(12));
        counts.sent(&sent);
        assert_eq!((counts.frames, counts.bytes, counts.packets), (2, 10, 3));
        assert_eq!(counts.pacer_wait, Duration::from_millis(4));
        assert_eq!(counts.take_rtp_latency(), (Some(12.0), Some(12.0)));
        assert_eq!(counts.take_rtp_latency(), (None, None));
        for ms in (1..=20).rev() {
            sent.completed.as_mut().unwrap().encoded_to_last_rtp = Some(Duration::from_millis(ms));
            counts.sent(&sent);
        }
        assert_eq!(counts.take_rtp_latency(), (Some(10.5), Some(19.0)));
        let frames = counts.frames;
        sent.end_of_picture = false;
        assert!(!counts.sent(&sent));
        assert_eq!(counts.frames, frames);
        sent.end_of_picture = true;
        assert!(counts.sent(&sent));
        assert_eq!(counts.frames, frames + 1);
        sent.end_of_picture = false;
        let last = sent.completed.take();
        assert!(!counts.sent(&sent));
        sent.completed = last;
        sent.end_of_picture = true;
        assert!(!counts.sent(&sent));
        assert!(counts.sent(&sent));
    }
}
