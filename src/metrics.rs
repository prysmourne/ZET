use crate::{player::PlayerStats, rtc::RtcStats};
use chrono::{DateTime, SecondsFormat, Utc};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
    time::Instant,
};
use tempfile::NamedTempFile;

mod diagnostics;
pub(crate) use diagnostics::{debug_text, display_rows};

pub struct Baseline {
    at: Instant,
    network: RtcStats,
    player: PlayerStats,
}

impl Baseline {
    pub fn new(network: RtcStats, player: PlayerStats) -> Self {
        Self {
            at: Instant::now(),
            network,
            player,
        }
    }
    pub fn sample(&mut self, network: RtcStats, player: PlayerStats) -> Value {
        let now = Instant::now();
        let seconds = (now - self.at).as_secs_f64();
        let mean = |sum: f64, count: u64| (count > 0).then(|| sum / count as f64);
        let frames = network.frames_received - self.network.frames_received;
        let decoded = player.decoded - self.player.decoded;
        let shown = player.presented - self.player.presented;
        #[cfg(target_os = "macos")]
        let presentation_drops = Some(player.presentation_drops);
        #[cfg(not(target_os = "macos"))]
        let presentation_drops: Option<()> = None;
        let mut sample = json!({
            "width": player.width, "height": player.height, "codec":network.codec.map(|codec| codec.mime()),
            "receivedFrames": network.frames_received, "receivedFps": frames as f64/seconds,
            "fps": decoded as f64/seconds, "renderedFps": shown as f64/seconds,
            "decodedFrames":player.decoded, "presentedFrames":player.presented,
            "framesDropped":player.dropped, "presentationDrops":presentation_drops,
            "packetsLost":network.packets_lost,
            "nackRequestedPackets":network.nack_requested_packets, "filledAfterNack":network.filled_after_nack,
            "fecRecoveredPackets": network.fec_recovered_packets, "fecConfirmedPackets":network.fec_confirmed_packets, "repairPercent": network.repair_percent,
            "audio": network.audio, "hostAudioState":network.host_audio_state,"hostAudioError":network.host_audio_error,
            "controlStatus": network.control_status,
            "hostCaptureFps":network.host_capture_fps, "hostEncodedFps":network.host_encoded_fps,
            "windowsCaptureApi":network.windows_capture_api,
            "dxgiEventActive":network.dxgi_event_active,
            "wgcHighRateActive":network.wgc_high_rate_active,
            "hostSendQueueMs":network.host_send_queue_ms,
            "keyframeRequestsSent":network.recovery_requests, "rttMs":network.rtt_ms,
            "bitrateKbps":(network.received_bytes-self.network.received_bytes) as f64*0.008/seconds,
            "requestedBitrateCapKbps":network.requested_bitrate_cap_kbps,
            "decodeMs":mean((player.decode_us-self.player.decode_us) as f64/1000., decoded),
            "submitToPresentMs":mean((player.present_us-self.player.present_us) as f64/1000., shown),
            "presentationTiming": if cfg!(target_os = "macos") { "metal-presented-time" } else { "decoder-input-to-swap-return" },
            "bufferMs":mean(network.buffer_total_ms-self.network.buffer_total_ms,frames),
            "bufferMode":"native", "captureWidthLimit":network.capture_width_limit, "captureHeightLimit":network.capture_height_limit, "videoProfile":network.video_profile,
            "videoBitrateLimitMbps":network.video_bitrate_limit_mbps, "targetFps":network.target_fps
        });
        sample["transport"] = json!(if network.z1_active { "Z1" } else { "WebRTC" });
        sample["z1RttMs"] = json!(network.z1_rtt_ms);
        sample["z1AudioRecovered"] = json!(network.z1_audio_recovered);
        sample["z1MotionSent"] = json!(network.z1_motion_sent);
        sample["z1BoundariesSent"] = json!(network.z1_boundaries_sent);
        #[cfg(target_os = "macos")]
        {
            // A midpoint is visible output, but it does not represent a new
            // input sample. Keep latency and drop accounting on originals.
            let fg = player.generation;
            let previous = self.player.generation;
            let generated = fg.presented - previous.presented;
            sample["renderedFps"] = json!((shown + generated) as f64 / seconds);
            sample["presentedFrames"] = json!(player.presented + fg.presented);
            sample["originalPresentedFrames"] = json!(player.presented);
            sample["frameGenerationRequested"] = json!(fg.state != 0);
            sample["frameGenerationState"] = json!(match fg.state {
                0 => "off",
                1 => "active",
                3 => "bypass",
                4 => "unavailable",
                _ => "waiting",
            });
            sample["frameGenerationError"] = json!((fg.error != 0).then_some(fg.error));
            sample["interpolationWidth"] = json!(fg.width);
            sample["interpolationHeight"] = json!(fg.height);
            sample["interpolatedFrames"] = json!(fg.computed);
            sample["generatedFrames"] = json!(fg.presented);
            sample["generatedFps"] = json!(generated as f64 / seconds);
            sample["skippedGeneratedFrames"] = json!(fg.skipped);
            sample["interpolationMs"] = json!(mean(
                (fg.compute_us - previous.compute_us) as f64 / 1000.,
                fg.computed - previous.computed,
            ));
            sample["readyToCommitMs"] = json!(mean(
                (player.ready_to_commit_us - self.player.ready_to_commit_us) as f64 / 1000.,
                shown,
            ));
            sample["commitToPresentMs"] = json!(mean(
                (player.commit_to_present_us - self.player.commit_to_present_us) as f64 / 1000.,
                shown,
            ));
            let paired = player.gpu_end_to_present_count - self.player.gpu_end_to_present_count;
            sample["gpuEndToPresentFrames"] = json!(paired);
            sample["gpuEndToPresentMs"] = json!(mean(
                (player.gpu_end_to_present_us - self.player.gpu_end_to_present_us) as f64 / 1000.,
                paired,
            ));
            let gpu_frames = player.render_gpu_frames - self.player.render_gpu_frames;
            if player.render_revision == self.player.render_revision {
                sample["drawableWaitMs"] = json!(mean(
                    (player.drawable_wait_us - self.player.drawable_wait_us) as f64 / 1000.,
                    player.drawable_wait_count - self.player.drawable_wait_count,
                ));
                sample["renderGpuMs"] = json!(mean(
                    (player.render_gpu_us - self.player.render_gpu_us) as f64 / 1000.,
                    gpu_frames
                ));
            } else {
                sample["drawableWaitMs"] = Value::Null;
                sample["renderGpuMs"] = Value::Null;
            }
            sample["outputWidth"] = json!(player.output_width);
            sample["outputHeight"] = json!(player.output_height);
            sample["metalFxRequested"] = json!(player.metalfx_state != 0);
            sample["metalFxState"] = json!(match player.metalfx_state {
                0 => "off",
                1 => "active",
                2 => "no-upscale",
                3 => "unavailable",
                5 => "resizing",
                _ => "waiting",
            });
        }
        sample["encoderImplementation"] = json!(network.encoder_implementation);
        sample["hostCaptureToEncodedMs"] = json!(network.host_capture_to_encoded_ms);
        sample["hostRtpWriteMs"] = json!(network.host_rtp_write_ms);
        sample["hostEncodedToLastRtpMs"] = json!(network.host_encoded_to_last_rtp_ms);
        sample["hostEncodedToLastRtpP95Ms"] = json!(network.host_encoded_to_last_rtp_p95_ms);
        sample["hostPacerWaitMs"] = json!(network.host_pacer_wait_ms);
        *self = Self {
            at: now,
            network,
            player,
        };
        sample
    }
}

pub struct Recording {
    role: &'static str,
    initial: Value,
    windows_capture: Option<Value>,
    started: DateTime<Utc>,
    clock: Instant,
    duration_ms: Option<u128>,
    samples: Vec<Value>,
    saved: bool,
}

impl Recording {
    pub fn new(initial: &Value) -> Self {
        Self::for_role("client", initial)
    }

    pub fn host(initial: &Value, windows_capture: Option<&Value>) -> Self {
        Self {
            windows_capture: windows_capture.cloned(),
            ..Self::for_role("host", initial)
        }
    }

    fn for_role(role: &'static str, initial: &Value) -> Self {
        Self {
            role,
            initial: initial.clone(),
            windows_capture: None,
            started: Utc::now(),
            clock: Instant::now(),
            duration_ms: None,
            samples: Vec::new(),
            saved: false,
        }
    }
    pub fn sample(&mut self, mut sample: Value) {
        if self.duration_ms.is_some() {
            return;
        }
        sample["elapsedMs"] = json!(self.clock.elapsed().as_millis());
        self.samples.push(sample);
    }
    pub fn save(&mut self, dir: &Path) -> Result<PathBuf, String> {
        if self.saved {
            return Err("The recording has already been saved.".into());
        }
        // Stop time and samples stay together if the destination fails and the
        // user retries the same recording after the session has ended.
        let duration_ms = *self
            .duration_ms
            .get_or_insert_with(|| self.clock.elapsed().as_millis());
        let last = self.samples.last().unwrap_or(&self.initial);
        let stamp = self.started.to_rfc3339_opts(SecondsFormat::Millis, true);
        let resolution = last["height"]
            .as_u64()
            .filter(|h| *h > 0)
            .or_else(|| last["captureHeightLimit"].as_u64())
            .map_or_else(|| "unknown".to_string(), |h| format!("{h}p"));
        let mode = |row: &Value| match row["bufferMode"].as_str() {
            Some("minimum") => Some("minimum"),
            Some("auto") => Some("auto"),
            Some("unsupported") => Some("unsupported"),
            Some("native") => Some("native"),
            _ if self.role == "client" => Some("native"),
            _ => None,
        };
        let initial = mode(&self.initial);
        let mut modes = initial
            .into_iter()
            .chain(self.samples.iter().filter_map(mode));
        let first = modes.next().unwrap_or("unknown");
        let buffer = if modes.any(|mode| mode != first) {
            "mixed"
        } else {
            first
        };
        let stem = format!(
            "zet-{}-{resolution}-{buffer}-{}",
            self.role,
            stamp.replace(':', "-")
        );
        let mut file = NamedTempFile::new_in(dir).map_err(|e| e.to_string())?;
        #[derive(Serialize)]
        struct Export<'a> {
            #[serde(flatten)]
            header: Value,
            #[serde(rename = "windowsCapture", skip_serializing_if = "Option::is_none")]
            windows_capture: Option<&'a Value>,
            samples: &'a [Value],
        }
        // The last sample alone would label a Z1 session with a late
        // fallback as WebRTC, hiding the switch in the recording header.
        let mut paths = std::iter::once(&self.initial)
            .chain(&self.samples)
            .filter_map(|row| row["transport"].as_str());
        let transport = paths.next().map(|first| {
            if paths.any(|path| path != first) {
                "mixed"
            } else {
                first
            }
        });
        let implementation = match (self.role, last["codec"].as_str()) {
            ("host", codec) => {
                let path = match transport {
                    Some("Z1") => "z1",
                    Some("mixed") => "mixed",
                    _ => "webrtc",
                };
                let codec = if codec == Some("video/H265") {
                    "h265"
                } else {
                    "h264"
                };
                format!("native-{path}-{codec}")
            }
            #[cfg(not(target_os = "macos"))]
            ("client", Some("video/H265")) => "native-gstreamer-opengl".to_owned(),
            _ => crate::player::IMPLEMENTATION.to_owned(),
        };
        let header = json!({
            "format":"nuvion-stats-v1", "implementation":implementation, "role":self.role,
            "transport":transport,
            "implementationVersion":env!("CARGO_PKG_VERSION"),
            "startedAt":stamp, "durationMs":duration_ms,
            "captureWidthLimit":last["captureWidthLimit"], "captureHeightLimit":last["captureHeightLimit"],"videoProfile":last["videoProfile"],"targetFps":last["targetFps"],
            "videoBitrateLimitMbps":last["videoBitrateLimitMbps"], "initialBufferMode":initial,
            "bufferMode":buffer, "codec":last["codec"]
        });
        let export = Export {
            header,
            windows_capture: self.windows_capture.as_ref(),
            samples: &self.samples,
        };
        let mut out = std::io::BufWriter::new(&mut file);
        serde_json::to_writer_pretty(&mut out, &export).map_err(|e| e.to_string())?;
        out.write_all(b"\n")
            .and_then(|()| out.flush())
            .map_err(|e| e.to_string())?;
        drop(out);
        // Independent windows can start recording in the same millisecond.
        // Keep the serialized temporary file and atomically claim an unused name.
        let mut path = dir.join(format!("{stem}.json"));
        let mut copy = 1;
        loop {
            match file.persist_noclobber(&path) {
                Ok(_) => {
                    self.saved = true;
                    return Ok(path);
                }
                Err(e) if e.error.kind() == ErrorKind::AlreadyExists => {
                    file = e.file;
                    copy += 1;
                    path = dir.join(format!("{stem}-{copy}.json"));
                }
                Err(e) => return Err(format!("Could not save the statistics recording: {e}")),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "macos")]
    #[test]
    fn interpolation_increases_output_but_does_not_dilute_original_latency() {
        let mut baseline = Baseline::new(RtcStats::default(), PlayerStats::default());
        let mut player = PlayerStats {
            decoded: 2,
            presented: 2,
            present_us: 60000,
            generation: crate::player::GenerationStats {
                state: 1,
                computed: 2,
                presented: 1,
                skipped: 1,
                compute_us: 7000,
                ..Default::default()
            },
            ..Default::default()
        };
        let active = baseline.sample(RtcStats::default(), player);
        assert_eq!(active["frameGenerationState"], "active");
        assert_eq!(active["presentedFrames"], 3);
        assert_eq!(active["originalPresentedFrames"], 2);
        assert_eq!(active["generatedFrames"], 1);
        assert_eq!(active["framesDropped"], 0);
        assert_eq!(active["interpolationMs"], 3.5);
        assert_eq!(active["submitToPresentMs"], 30.0);
        player.generation.state = 0;
        let idle = baseline.sample(RtcStats::default(), player);
        assert_eq!(idle["frameGenerationRequested"], false);
        assert_eq!(idle["renderedFps"], 0.0);
        assert!(idle["interpolationMs"].is_null() && idle["submitToPresentMs"].is_null());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn gpu_time_only_compares_frames_from_the_same_render_mode() {
        let mut baseline = Baseline::new(RtcStats::default(), PlayerStats::default());
        let net = RtcStats {
            codec: Some(crate::video_codec::VideoCodec::H265),
            ..Default::default()
        };
        let mut player = PlayerStats {
            metalfx_state: 1,
            render_revision: 1,
            output_width: 2560,
            output_height: 1440,
            render_gpu_frames: 3,
            render_gpu_us: 1500,
            ..Default::default()
        };
        let switched = baseline.sample(net.clone(), player);
        assert_eq!(switched["codec"], "video/H265");
        assert_eq!(switched["metalFxState"], "active");
        assert!(switched["renderGpuMs"].is_null());
        player.render_gpu_frames += 2;
        player.render_gpu_us += 3000;
        assert_eq!(baseline.sample(net.clone(), player)["renderGpuMs"], 1.5);
        player.metalfx_state = 2;
        player.render_revision += 1;
        let native = baseline.sample(net, player);
        assert_eq!(native["metalFxState"], "no-upscale");
        assert_eq!(native["metalFxRequested"], true);
        assert!(native["renderGpuMs"].is_null());
    }

    #[test]
    fn simultaneous_recordings_each_keep_their_own_samples() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = Recording::new(&Value::Null);
        let mut b = Recording::new(&Value::Null);
        b.started = a.started;
        a.sample(json!({"height":720, "renderedFps":30}));
        b.sample(json!({"height":720, "renderedFps":60}));
        let (one, two) = std::thread::scope(|threads| {
            let one = threads.spawn(|| a.save(dir.path()).unwrap());
            (b.save(dir.path()).unwrap(), one.join().unwrap())
        });
        assert_ne!(one, two);
        for (path, fps) in [(one, 60), (two, 30)] {
            let data: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
            assert_eq!(data["samples"][0]["renderedFps"], fps);
        }
    }

    #[test]
    fn averages_use_their_own_frame_counters() {
        let mut base = Baseline::new(RtcStats::default(), PlayerStats::default());
        base.at -= std::time::Duration::from_secs(1);
        let net = RtcStats {
            frames_received: 4,
            buffer_total_ms: 16.0,
            target_fps: Some(144),
            ..Default::default()
        };
        let player = PlayerStats {
            decoded: 3,
            decode_us: 3000,
            presented: 2,
            present_us: 42000,
            #[cfg(target_os = "macos")]
            presentation_drops: crate::player::PresentationDrops {
                replaced_before_draw: 1,
                ..Default::default()
            },
            dropped: 1,
            ..Default::default()
        };
        let sample = base.sample(net.clone(), player);
        assert_eq!(sample["receivedFrames"], 4);
        assert_eq!(sample["targetFps"], 144);
        assert!(sample["receivedFps"].as_f64().unwrap() > sample["fps"].as_f64().unwrap());
        assert_eq!(sample["bufferMs"], 4.0);
        assert_eq!(sample["decodeMs"], 1.0);
        assert_eq!(sample["submitToPresentMs"], 21.0);
        let idle = base.sample(net, player);
        assert_eq!(idle["receivedFps"], 0.0);
        assert!(idle["decodeMs"].is_null() && idle["submitToPresentMs"].is_null());
        assert_eq!(idle["renderedFps"], 0.0);
        assert_eq!(idle["framesDropped"], 1);
        #[cfg(target_os = "macos")]
        assert_eq!(
            idle["presentationDrops"],
            json!({"replacedBeforeDraw":1,"staleTimestamp":0,"drawableUnavailable":0,"notPresented":0})
        );
        #[cfg(not(target_os = "macos"))]
        assert!(idle["presentationDrops"].is_null());
    }

    #[test]
    fn host_exports_rate_and_buffer_transitions() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = Recording::host(&json!({"bufferMode": "minimum"}), None);
        log.sample(json!({"height":720,"targetFps":144,"bufferMode":"minimum"}));
        log.sample(json!({"height":720,"targetFps":144,"bufferMode":"auto"}));
        let path = log.save(dir.path()).unwrap();
        assert!(
            path.file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with("zet-host-720p-mixed-")
        );
        let export: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(
            (
                export["role"].as_str(),
                export["initialBufferMode"].as_str(),
                export["targetFps"].as_u64()
            ),
            (Some("host"), Some("minimum"), Some(144))
        );
    }

    #[test]
    fn recordings_identify_z1_and_preserve_fallback_on_both_ends() {
        let dir = tempfile::tempdir().unwrap();
        for (start, end, path, implementation) in [
            ("Z1", "Z1", "Z1", "native-z1-h265"),
            ("Z1", "WebRTC", "mixed", "native-mixed-h265"),
            ("WebRTC", "WebRTC", "WebRTC", "native-webrtc-h265"),
        ] {
            let first = json!({"transport":start,"codec":"video/H265"});
            for mut recording in [Recording::host(&first, None), Recording::new(&first)] {
                recording.sample(json!({"transport":end,"codec":"video/H265"}));
                let file = recording.save(dir.path()).unwrap();
                let log: Value = serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap();
                assert_eq!(log["transport"], path);
                assert_eq!(log["samples"][0]["transport"], end);
                if recording.role == "host" {
                    assert_eq!(log["implementation"], implementation);
                }
            }
        }
    }

    #[test]
    fn early_host_stop_keeps_the_profile_and_unreported_buffer_is_not_a_mode_change() {
        let dir = tempfile::tempdir().unwrap();
        let initial = json!({"captureHeightLimit":1080, "targetFps":165});
        let windows_capture = json!({"source": {"kind": "display"}, "adapters": null});
        let mut short = Recording::host(&initial, Some(&windows_capture));
        let path = short.save(dir.path()).unwrap();
        let log: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(log["captureHeightLimit"], 1080);
        assert_eq!(log["targetFps"], 165);
        assert_eq!(log["bufferMode"], "unknown");
        assert_eq!(log["samples"], json!([]));
        assert_eq!(log["windowsCapture"], windows_capture);

        let mut recording = Recording::host(&initial, Some(&windows_capture));
        recording.sample(json!({"captureHeightLimit":1080, "bufferMode":null}));
        recording.sample(json!({"captureHeightLimit":1080, "bufferMode":"minimum"}));
        let path = recording.save(dir.path()).unwrap();
        let log: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert!(log["initialBufferMode"].is_null());
        assert_eq!(log["bufferMode"], "minimum");
        assert_eq!(log["windowsCapture"], windows_capture);
        assert!(log["samples"][0].get("windowsCapture").is_none());
    }

    #[test]
    fn log_preserves_the_resolution_and_identifies_the_native_presenter() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = Recording::new(&Value::Null);
        log.sample(
            json!({"height":1080,"renderedFps":58.0,"captureHeightLimit":1080, "targetFps": 59}),
        );
        let file = log.save(dir.path()).unwrap();
        assert!(
            file.file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .contains("1080p-native")
        );
        let saved: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        assert_eq!(saved["format"], "nuvion-stats-v1");
        assert_eq!(saved["targetFps"], 59);
        assert_eq!(saved["implementation"], crate::player::IMPLEMENTATION);
        assert_eq!(saved["samples"][0]["renderedFps"], 58.0);
        assert!(log.save(dir.path()).is_err());
    }
}
