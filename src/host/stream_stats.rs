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
    pub fn new(start: Instant, prev: Stats, budget: u32, sound: bool) -> Self {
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
            rates: MediaRates::new(budget, sound, Default::default()),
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
    pub fn pong(&mut self, seq: u64, now: Instant) {
        if let Some(elapsed) = self.rtt.reply(seq, now) {
            let ms = elapsed.as_secs_f64() * 1000.0;
            self.rtt_ms = Some(ms);
            self.queue.observe(now, ms);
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
        self.delivery.observe(now, feedback, self.rtt_ms);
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
        let offered = MediaRates::new(self.budget, include_audio, mode);
        let active = rtc.set_protection(mode, offered.repair);
        let rates = if active == mode {
            offered
        } else {
            MediaRates::new(self.budget, include_audio, active)
        };
        if rates.video != self.rates.video {
            source.set_bitrate(rates.video);
        }
        self.rates = rates;
        self.sound = include_audio;
        self.protection = active;
    }

    pub fn can_finish_early(&self, now: Instant) -> bool {
        self.clean_report
            .is_some_and(|at| now - at < Duration::from_secs(2))
            && self.queue.near_baseline(now)
            && self.protection == Protection::Off
    }

    pub fn burst_rate(&self, now: Instant) -> u32 {
        self.queue.burst_rate(now)
    }

    /// Reacts to transport feedback between the one-second samples.
    pub fn react(&mut self, source: &Stream, rtc: &Transport, now: Instant) {
        let sample = rtc.take_feedback();
        let delay_cut = self.queue.timing(now, &sample, self.budget);
        if sample.lost != 0 || self.queue.growing() {
            self.clean_report = None;
        }
        // Packets sent before the last cut are still reported lost for about an RTT.
        let settle = Duration::from_millis(self.rtt_ms.map_or(0, |ms| ms as u64) + 100)
            .max(Duration::from_millis(500));
        if self.backoff.is_some_and(|at| now - at < settle) {
            return;
        }
        let loss_cut = self
            .queue
            .loss_backoff(now, self.budget, sample.received, sample.lost);
        let Some(budget) = loss_cut.into_iter().chain(delay_cut).min() else {
            return;
        };
        self.budget = budget;
        self.backoff = Some(now);
        // Discard evidence of spare capacity from before the cut.
        self.probe = AutoProbe::new(now);
        self.rates = MediaRates::new(budget, self.sound, self.protection);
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
            self.budget = self.probe.target(
                now,
                fps,
                self.budget,
                auto_ceiling(width, height, fps),
                congested,
            );
        }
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
            "repairPercent": active.nominal_percent(),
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
    fn early_finish_requires_fresh_loss_and_delay_measurements() {
        let t = Instant::now();
        let mut c = Counters::new(t, Stats::default(), 8_000_000, false);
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
    fn sender_intervals_distinguish_no_packets_no_stamp_and_no_pacing() {
        use super::super::transport::{CompletedFrame, Pacer};
        let now = Instant::now();
        let mut counts = Counters::new(now, Stats::default(), 8_000_000, false);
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
