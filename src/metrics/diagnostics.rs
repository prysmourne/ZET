use crate::{capture::WindowsCaptureApi, input::ControlStatus, session::Snapshot};
use serde_json::Value;
use std::fmt::Write;

pub(crate) fn display_rows(s: &Value, host: bool) -> Vec<(&'static str, String)> {
    let number = |key: &str, unit: &str| {
        s[key]
            .as_f64()
            .map_or_else(|| "—".into(), |n| format!("{n:.1} {unit}"))
    };
    let rate = |key: &str| {
        s[key]
            .as_f64()
            .map_or_else(|| "—".into(), |kbps| format!("{:.2} Mbit/s", kbps / 1000.))
    };
    let size = match (s["width"].as_u64(), s["height"].as_u64()) {
        (Some(w), Some(h)) if w > 0 && h > 0 => format!("{w} × {h}"),
        _ => "—".into(),
    };
    let mut rows = Vec::with_capacity(22);
    rows.push(("Resolution", size));
    if let Some(path) = s["transport"].as_str() {
        rows.push(("Transport", path.to_owned()));
    }
    if let Some(codec) = s["codec"].as_str() {
        rows.push((
            "Video codec",
            match codec {
                "video/H264" => "H.264",
                "video/H265" => "H.265",
                _ => codec,
            }
            .into(),
        ));
    }
    if let Some(state) = s["metalFxState"].as_str() {
        let scaler = match state {
            "active" => "MetalFX Spatial",
            "no-upscale" => "Native / downscale",
            "unavailable" => "Linear · MetalFX unavailable",
            "waiting" => "MetalFX pending",
            "resizing" => "Linear · resizing",
            _ => "Linear",
        };
        let output = match (s["outputWidth"].as_u64(), s["outputHeight"].as_u64()) {
            (Some(w), Some(h)) if w > 0 && h > 0 => format!("{scaler} · {w} × {h}"),
            _ => scaler.into(),
        };
        rows.push(("Output", output));
    }
    rows.push(("Target", number("targetFps", "FPS")));
    let api = WindowsCaptureApi::from_report(&s["windowsCaptureApi"]);
    let fps_label = match api {
        Some(WindowsCaptureApi::Dxgi) => "Desktop updates",
        Some(WindowsCaptureApi::DxgiComposite) => "Compositor output",
        _ => "Host capture",
    };
    let fps_key = if !host {
        "hostCaptureFps"
    } else if api == Some(WindowsCaptureApi::Dxgi) {
        "desktopUpdateFps"
    } else {
        "sourceFps"
    };
    rows.push((fps_label, number(fps_key, "FPS")));
    let interval = s["wgcHighRateActive"].as_bool();
    let capture = match api {
        Some(WindowsCaptureApi::Dxgi) => Some(match s["dxgiEventActive"].as_bool() {
            Some(true) => "DXGI · Event-driven",
            Some(false) => "DXGI · Periodic",
            None => "DXGI Desktop Duplication",
        }),
        Some(WindowsCaptureApi::DxgiComposite) => Some("DXGI Desktop Duplication"),
        Some(WindowsCaptureApi::MediaFoundation) => Some("Media Foundation"),
        Some(WindowsCaptureApi::Wgc) => Some(match interval {
            Some(true) => "WGC · High frame rate",
            Some(false) => "WGC · Standard interval",
            None => "WGC",
        }),
        None => interval.map(|high| {
            if high {
                "High frame rate"
            } else {
                "Standard interval"
            }
        }),
    };
    if let Some(capture) = capture {
        rows.push(("Windows capture", capture.into()));
    }
    rows.push((
        "Encoded",
        number(if host { "fps" } else { "hostEncodedFps" }, "FPS"),
    ));
    if !host {
        rows.push(("Displayed", number("renderedFps", "FPS")));
        if s["frameGenerationRequested"] == true {
            let status = match s["frameGenerationState"].as_str() {
                Some("active") => format!(
                    "{} · {}",
                    number("generatedFps", "FPS"),
                    number("interpolationMs", "ms")
                ),
                Some("bypass") => "Bypassed · frame rate".into(),
                Some("unavailable") => "Unavailable".into(),
                _ => "Waiting".into(),
            };
            rows.push(("Frame Generation", status));
        }
    }
    if s["z1RttMs"].is_number() {
        rows.push(("Z1 RTT", number("z1RttMs", "ms")));
        rows.push(("Control RTT", number("rttMs", "ms")));
    } else {
        rows.push(("RTT", number("rttMs", "ms")));
    }
    if host || s["hostCaptureToEncodedMs"].is_number() {
        rows.push((
            "Host capture to encode",
            number(
                if host {
                    "captureToEncodedMs"
                } else {
                    "hostCaptureToEncodedMs"
                },
                "ms",
            ),
        ));
    }
    if !host {
        rows.push(("Decode time", number("decodeMs", "ms")));
        if s["drawableWaitMs"].is_number() {
            rows.push(("Metal drawable wait", number("drawableWaitMs", "ms")));
        }
        if s["renderGpuMs"].is_number() {
            rows.push(("GPU render", number("renderGpuMs", "ms")));
        }
        if s["gpuEndToPresentMs"].is_number() {
            rows.push(("GPU end to display", number("gpuEndToPresentMs", "ms")));
        }
        if s["submitToPresentMs"].is_number() {
            rows.push(("Submit to present", number("submitToPresentMs", "ms")));
        }
    }
    if host || s["hostRtpWriteMs"].is_number() {
        rows.push((
            if s["transport"] == "Z1" {
                "Host Z1 write"
            } else {
                "Host RTP write"
            },
            number(if host { "rtpWriteMs" } else { "hostRtpWriteMs" }, "ms"),
        ));
    } else if s["hostSendQueueMs"].is_number() {
        rows.push(("Host send queue", number("hostSendQueueMs", "ms")));
    }
    let (send, tail, wait) = if host {
        ("encodedToLastRtpMs", "encodedToLastRtpP95Ms", "pacerWaitMs")
    } else {
        (
            "hostEncodedToLastRtpMs",
            "hostEncodedToLastRtpP95Ms",
            "hostPacerWaitMs",
        )
    };
    if s[send].is_number() {
        let mut latency = number(send, "ms");
        if s[tail].is_number() {
            let _ = write!(latency, " · p95 {}", number(tail, "ms"));
        }
        rows.push((
            if s["transport"] == "Z1" {
                "Encoded to last packet"
            } else {
                "Encoded to last RTP"
            },
            latency,
        ));
    }
    if s[wait].is_number() {
        rows.push(("Host pacer wait", number(wait, "ms")));
    }
    rows.push((
        if host { "Video sent" } else { "Video received" },
        rate("bitrateKbps"),
    ));
    rows.push(("Encoder target", rate("requestedBitrateCapKbps")));
    if let Some(encoder) = s["encoderImplementation"].as_str() {
        rows.push(("Host encoder", encoder.to_owned()));
    }
    let (error, state) = if host {
        (
            s["systemAudio"]["error"].as_str(),
            s["systemAudio"]["state"].as_str(),
        )
    } else {
        (
            s["audio"]["error"]
                .as_str()
                .or(s["hostAudioError"].as_str()),
            s["hostAudioState"].as_str(),
        )
    };
    let audio = match (error, state) {
        (Some(message), _) => message,
        (_, Some("ready")) => "Starting…",
        (_, Some("streaming")) if host || s["audio"]["played"].as_u64().unwrap_or(0) != 0 => {
            "Opus stereo"
        }
        (_, Some("streaming")) => "Waiting for audio…",
        _ => "Off",
    };
    rows.push(("Computer audio", audio.to_owned()));
    if !host && s["transport"] == "Z1" {
        if let Some(count) = s["z1AudioRecovered"].as_u64() {
            rows.push(("Audio blocks recovered", count.to_string()));
        }
        if let Some(count) = s["z1MotionSent"].as_u64() {
            rows.push(("Direct mouse updates", count.to_string()));
        }
    }
    if !host && let Some(count) = s["fecConfirmedPackets"].as_u64() {
        rows.push(("Recovered by FEC", count.to_string()));
    }
    rows
}

fn client_control_hint(s: &Snapshot) -> &'static str {
    if s.control {
        if cfg!(target_os = "macos") {
            "Click to control · ⌘⇧M switches mouse mode · Shift+Esc releases"
        } else {
            "Click to control · Ctrl+Shift+M switches mouse mode · Shift+Esc releases"
        }
    } else {
        ControlStatus::from_report(&s.stats["controlStatus"]).map_or(
            "View only · Check Grant control on the host.",
            |status| {
                status
                    .reason()
                    .unwrap_or("To enable input, click Grant control on the host.")
            },
        )
    }
}

pub(crate) fn debug_text(s: &Snapshot) -> String {
    let mut text = String::new();
    if !s.stats.is_null() {
        for (label, value) in display_rows(&s.stats, false) {
            if !text.is_empty() {
                text.push_str("  ·  ");
            }
            write!(text, "{label} {value}").unwrap();
        }
        text.push('\n');
    }
    text.push_str(&s.message);
    if s.phase == "connected" {
        text.push_str("  ·  ");
        text.push_str(client_control_hint(s));
    }
    if s.recording {
        text.push_str("  ·  Recording statistics");
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn client_explains_view_only_for_current_and_legacy_hosts() {
        let mut s = Snapshot::default();
        assert!(client_control_hint(&s).contains("Grant control"));
        s.stats = json!({"controlStatus": "display-unavailable"});
        assert_eq!(
            Some(client_control_hint(&s)),
            ControlStatus::DisplayUnavailable.reason()
        );
        s.stats["controlStatus"] = "ready".into();
        assert!(client_control_hint(&s).contains("Grant control"));
        s.control = true;
        assert!(client_control_hint(&s).starts_with("Click to control"));
    }

    #[test]
    fn dxgi_identifies_desktop_updates_separately_from_encoder_cadence() {
        let host =
            json!({"windowsCaptureApi":"dxgi","sourceFps":60,"desktopUpdateFps":13,"fps":60});
        let client = json!({"windowsCaptureApi":"dxgi","hostCaptureFps":13,"hostEncodedFps":60});
        for (stats, on_host) in [(&host, true), (&client, false)] {
            let rows = display_rows(stats, on_host);
            assert!(rows.contains(&("Windows capture", "DXGI Desktop Duplication".into())));
            assert!(rows.contains(&("Desktop updates", "13.0 FPS".into())));
            assert!(rows.contains(&("Encoded", "60.0 FPS".into())));
            for (active, label) in [(true, "DXGI · Event-driven"), (false, "DXGI · Periodic")] {
                let mut stats = stats.clone();
                stats["dxgiEventActive"] = json!(active);
                assert!(display_rows(&stats, on_host).contains(&("Windows capture", label.into())));
            }
        }
        let composite = json!({"windowsCaptureApi":"dxgi-composite","hostCaptureFps":60});
        let rows = display_rows(&composite, false);
        assert!(rows.contains(&("Compositor output", "60.0 FPS".into())));
        assert!(!rows.iter().any(|r| r.0 == "Desktop updates"));
    }

    #[test]
    fn debug_bar_keeps_current_and_legacy_session_measurements() {
        let mut s = Snapshot {
            stats: json!({"width":3420,"height":2148,"hostCaptureFps":46,"hostEncodedFps":45,
                "renderedFps":44,"rttMs":8.3,"decodeMs":2.5,"bitrateKbps":1160,"targetFps":60,
                "requestedBitrateCapKbps":2500,"wgcHighRateActive":false,"fecConfirmedPackets":0,
                "hostAudioState":"streaming","audio":{"played":2},"encoderImplementation":"NVENC",
                "hostCaptureToEncodedMs":10,"hostRtpWriteMs":2,"hostSendQueueMs":12,
                "hostEncodedToLastRtpMs":9.25,"hostEncodedToLastRtpP95Ms":14,"hostPacerWaitMs":0,"drawableWaitMs":0.4}),
            phase: "connected",
            control: true,
            recording: true,
            message: "Game window connected.".into(),
            ..Default::default()
        };
        let text = debug_text(&s);
        for field in [
            "Resolution 3420 × 2148",
            "Target 60.0 FPS",
            "Host capture 46.0 FPS",
            "Encoded 45.0 FPS",
            "Displayed 44.0 FPS",
            "RTT 8.3 ms",
            "Decode time 2.5 ms",
            "Video received 1.16 Mbit/s",
            "Encoder target 2.50 Mbit/s",
            "Windows capture Standard interval",
            "Recovered by FEC 0",
            "Computer audio Opus stereo",
            "Host encoder NVENC",
            "Host capture to encode 10.0 ms",
            "Host RTP write 2.0 ms",
            "Encoded to last RTP 9.2 ms · p95 14.0 ms",
            "Host pacer wait 0.0 ms",
            "Metal drawable wait 0.4 ms",
            "Game window connected.",
            "Shift+Esc releases",
            "Recording statistics",
        ] {
            assert!(text.contains(field), "missing {field}");
        }
        assert!(!text.contains("Host send queue"));
        s.stats = json!({"hostSendQueueMs":12});
        let text = debug_text(&s);
        assert!(text.contains("Host send queue 12.0 ms") && text.contains("RTT —"));
        assert!(!text.contains("Host RTP write"));
    }
}
