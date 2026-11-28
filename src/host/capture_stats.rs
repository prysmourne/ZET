use crate::capture::{DxgiStats, PipelineStats, StageTime, Stats, WgcStats};
use serde::Serialize;
use serde_json::{Value, json};
use std::time::Instant;

type WgcSample = (Instant, WgcStats);

/// Both snapshots are taken at the normal host stats tick. Only recordings
/// materialize the extra JSON, so UI snapshots and RTC pings stay small.
pub(super) struct CaptureInterval {
    pipeline: Option<(PipelineStats, PipelineStats)>,
    wgc: Option<(WgcSample, WgcSample)>,
    dxgi: Option<DxgiInterval>,
    seconds: f64,
}

impl CaptureInterval {
    pub fn new(before: Stats, after: Stats, seconds: f64) -> Self {
        Self {
            pipeline: before.pipeline.zip(after.pipeline),
            wgc: before.wgc.zip(after.wgc),
            dxgi: before
                .dxgi
                .zip(after.dxgi)
                .and_then(|(a, b)| DxgiInterval::between(a, b)),
            seconds,
        }
    }

    pub fn desktop_update_fps(&self) -> Option<f64> {
        self.dxgi.as_ref().map(|sample| sample.desktop_update_fps)
    }

    pub fn add_to(self, sample: &mut Value) {
        if let Some((prev, now)) = self.pipeline {
            sample["capturePipeline"] = pipeline(prev, now, self.seconds);
        }
        if let Some((prev, now)) = self.wgc
            && let Some(interval) = wgc(prev, now)
        {
            sample["wgc"] = interval;
        }
        if let Some(dxgi) = self.dxgi {
            sample["dxgi"] = json!(dxgi);
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DxgiInterval {
    #[serde(flatten)]
    counts: DxgiStats,
    desktop_update_fps: f64,
    interval_ms: f64,
}

impl DxgiInterval {
    fn between((last, a): (Instant, DxgiStats), (now, b): (Instant, DxgiStats)) -> Option<Self> {
        let seconds = now.checked_duration_since(last)?.as_secs_f64();
        if seconds == 0.0 {
            return None;
        }
        let counts = DxgiStats {
            frames: b.frames.checked_sub(a.frames)?,
            desktop_frames: b.desktop_frames.checked_sub(a.desktop_frames)?,
            cursor_only_frames: b.cursor_only_frames.checked_sub(a.cursor_only_frames)?,
            repeated_frames: b.repeated_frames.checked_sub(a.repeated_frames)?,
            timeouts: b.timeouts.checked_sub(a.timeouts)?,
            acquired_desktop_frames: b
                .acquired_desktop_frames
                .checked_sub(a.acquired_desktop_frames)?,
            accumulated_frames: b.accumulated_frames.checked_sub(a.accumulated_frames)?,
            coalesced_frames: b.coalesced_frames.checked_sub(a.coalesced_frames)?,
            protected_masked_frames: b
                .protected_masked_frames
                .checked_sub(a.protected_masked_frames)?,
        };
        Some(Self {
            desktop_update_fps: counts.desktop_frames as f64 / seconds,
            interval_ms: seconds * 1000.0,
            counts,
        })
    }
}

fn timed(prev: StageTime, now: StageTime) -> Value {
    let count = now.samples.checked_sub(prev.samples);
    let total = now.total_us.checked_sub(prev.total_us);
    json!({"samples": count, "meanMs": mean_ms(total, count)})
}

fn mean_ms(us: Option<u64>, count: Option<u64>) -> Option<f64> {
    Some(us? as f64 / (1000.0 * count.filter(|&n| n > 0)? as f64))
}

fn pipeline(prev: PipelineStats, now: PipelineStats, seconds: f64) -> Value {
    let fps =
        |current: u64, previous: u64| current.checked_sub(previous).map(|n| n as f64 / seconds);
    json!({
        "intervalMs": seconds * 1000.0,
        "queueInFps": fps(now.queue_in, prev.queue_in), "queueOutFps": fps(now.queue_out, prev.queue_out),
        "encoderInFps": fps(now.encoder_in, prev.encoder_in), "encoderOutFps": fps(now.encoder_out, prev.encoder_out),
        "queueOverruns": now.queue_overruns.checked_sub(prev.queue_overruns),
        "sourceAge": timed(prev.source_age, now.source_age),
        "queueWait": timed(prev.queue_wait, now.queue_wait),
        "conversion": timed(prev.conversion, now.conversion),
        "encoderResidence": timed(prev.encode, now.encode),
        "outputWait": timed(prev.output_wait, now.output_wait),
        "handoffWait": timed(prev.handoff_wait, now.handoff_wait),
    })
}

fn wgc((last, prev): WgcSample, (at, now): WgcSample) -> Option<Value> {
    // Native snapshots may be published between host ticks. An old snapshot
    // has no new observation, even when the host tick itself advanced.
    let elapsed = at.checked_duration_since(last)?;
    if elapsed.is_zero() {
        return None;
    }
    let seconds = elapsed.as_secs_f64();
    let frames = now.frames.checked_sub(prev.frames)?;
    let arrivals = now.arrivals.checked_sub(prev.arrivals)?;
    let ages = now.age_samples.checked_sub(prev.age_samples)?;
    let per_frame = |total: u64, previous: u64| mean_ms(total.checked_sub(previous), Some(frames));
    Some(json!({
        "intervalMs": seconds * 1000.0, "arrivals": arrivals, "arrivalFps": arrivals as f64 / seconds,
        "frames": frames, "sourceFps": frames as f64 / seconds,
        "superseded": now.superseded.checked_sub(prev.superseded)?,
        "clockWaitMs": per_frame(now.clock_us, prev.clock_us),
        "outputPoolMs": per_frame(now.pool_us, prev.pool_us),
        "frameWaitMs": per_frame(now.wait_us, prev.wait_us),
        "deviceLockMs": per_frame(now.device_lock_us, prev.device_lock_us),
        "copySubmitMs": per_frame(now.copy_submit_us, prev.copy_submit_us),
        "compositorAgeMs": mean_ms(now.frame_age_us.checked_sub(prev.frame_age_us), Some(ages)),
        "compositorAgeSamples": ages,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn dxgi_desktop_fps_excludes_cursor_polls_and_cached_textures() {
        let start = Instant::now();
        let elapsed = Duration::from_millis(500);
        let before = DxgiStats {
            frames: 10,
            desktop_frames: 10,
            ..Default::default()
        };
        let after = DxgiStats {
            frames: 40,
            desktop_frames: 16,
            cursor_only_frames: 4,
            repeated_frames: 20,
            acquired_desktop_frames: 6,
            timeouts: 20,
            accumulated_frames: 8,
            coalesced_frames: 2,
            protected_masked_frames: 3,
        };
        let snap = |at, counts| Stats {
            dxgi: Some((at, counts)),
            ..Default::default()
        };
        let interval = CaptureInterval::new(snap(start, before), snap(start + elapsed, after), 0.6);
        assert_eq!(interval.desktop_update_fps(), Some(12.0));
        let mut sample = json!({});
        interval.add_to(&mut sample);
        assert_eq!(
            sample["dxgi"],
            json!({
                "frames":30, "desktopFrames":6, "cursorOnlyFrames":4, "repeatedFrames":20,
                "acquiredDesktopFrames":6, "timeouts":20, "accumulatedFrames":8, "coalescedFrames":2,
                "protectedMaskedFrames":3, "desktopUpdateFps":12.0, "intervalMs":500.0,
            })
        );
        let idle = CaptureInterval::new(snap(start, after), snap(start + elapsed, after), 0.5);
        assert_eq!(idle.desktop_update_fps(), Some(0.0));
        let reset = CaptureInterval::new(snap(start, after), snap(start + elapsed, before), 0.5);
        assert_eq!(reset.desktop_update_fps(), None);
    }

    #[test]
    fn stage_means_use_matched_frames_and_distinguish_idle_from_zero_time() {
        let before = PipelineStats {
            encoder_in: 101,
            encode: StageTime {
                samples: 99,
                total_us: 900_000,
            },
            ..Default::default()
        };
        let after = PipelineStats {
            encoder_in: 106,
            encode: StageTime {
                samples: 103,
                total_us: 910_000,
            },
            handoff_wait: StageTime {
                samples: 3,
                total_us: 0,
            },
            ..Default::default()
        };
        let stats = pipeline(before, after, 0.5);
        assert_eq!(stats["encoderInFps"], 10.0);
        assert_eq!(
            stats["encoderResidence"],
            json!({"samples":4, "meanMs":2.5})
        );
        assert_eq!(stats["handoffWait"], json!({"samples":3, "meanMs":0.0}));
        assert_eq!(stats["sourceAge"], json!({"samples":0, "meanMs":null}));
    }

    #[test]
    fn native_intervals_use_their_own_clock_and_skip_stale_or_reset_samples() {
        let start = Instant::now();
        let end = start + Duration::from_millis(1250);
        let before = WgcStats {
            frames: 21,
            arrivals: 24,
            ..Default::default()
        };
        let after = WgcStats {
            frames: 31,
            arrivals: 39,
            superseded: 5,
            wait_us: 25_000,
            frame_age_us: 10_500,
            age_samples: 3,
            ..before
        };
        let stats = wgc((start, before), (end, after)).unwrap();
        assert_eq!(stats["frames"], 10);
        assert_eq!(stats["arrivalFps"], 12.0);
        assert_eq!(stats["sourceFps"], 8.0);
        assert_eq!(stats["superseded"], 5);
        assert_eq!(stats["frameWaitMs"], 2.5);
        assert_eq!(stats["compositorAgeMs"], 3.5);
        assert!(wgc((start, before), (start, before)).is_none());
        assert!(wgc((start, after), (end, before)).is_none());
        let idle = wgc((start, after), (end, after)).unwrap();
        assert_eq!(idle["arrivalFps"], 0.0);
        assert!(idle["frameWaitMs"].is_null());
        assert!(idle["compositorAgeMs"].is_null());
    }
}
