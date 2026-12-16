// Only present in the QA build. Exercise the ordinary IP/approval/recording path
// on loopback against one explicitly identified synthetic window. Never grant input.
use crate::{
    capture,
    direct_sdp::ClientVideo,
    host::{Host, HostOptions, HostPhase},
    input::ControlStatus,
    resolution::{Dimensions, StreamSize},
    session::Session,
};
use eframe::egui::{Context, ViewportCommand};
use serde_json::{Value, json};
use std::{
    env, fs,
    net::{Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::time::{sleep, timeout};

mod multi;

pub fn start_if_requested(ctx: &Context) {
    let Some(dir) = env::var_os("NUVION_QA_DIR").map(PathBuf::from) else {
        return;
    };
    let ctx = ctx.clone();
    tokio::spawn(async move {
        let result = timeout(Duration::from_secs(55), exercise(&dir)).await;
        let report = match result {
            Ok(Ok(data)) => data,
            Ok(Err(e)) => json!({"error":e}),
            Err(_) => json!({"error":"Timeout waiting for native loopback"}),
        };
        fs::write(dir.join("result.json"), report.to_string()).expect("write native QA result");
        ctx.send_viewport_cmd(ViewportCommand::Close);
        ctx.request_repaint();
    });
}

async fn poll<T>(mut probe: impl FnMut() -> Result<Option<T>, String>) -> Result<T, String> {
    loop {
        if let Some(v) = probe()? {
            return Ok(v);
        }
        sleep(Duration::from_millis(50)).await;
    }
}

fn active(host: &Host) -> Result<crate::host::HostSnapshot, String> {
    let s = host.snapshot();
    if matches!(s.phase, HostPhase::Closed | HostPhase::Failed) {
        return Err(s.message);
    }
    if s.control || s.control_status == ControlStatus::Ready {
        return Err("Window capture unexpectedly offered input".into());
    }
    Ok(s)
}

async fn exercise(dir: &Path) -> Result<Value, String> {
    use core_graphics::access::ScreenCaptureAccess;
    if env::var_os("ZET_QA_TWO_CLIENTS").is_some() {
        return multi::exercise(dir).await;
    }
    let codec: crate::video_codec::VideoCodec = env::var("ZET_QA_CODEC")
        .ok()
        .map(|s| serde_json::from_value(Value::String(s)))
        .transpose()
        .map_err(|e| e.to_string())?
        .unwrap_or_default();
    let frame_generation = env::var_os("ZET_QA_FRAME_GENERATION").is_some();
    let metalfx = env::var_os("ZET_QA_METALFX").is_some();
    let fps = env::var("ZET_QA_FPS")
        .map_or(Ok(60), |s| s.parse::<u16>())
        .map_err(|e| format!("Invalid QA frame rate: {e}"))?;
    let bitrate_mbps = env::var("ZET_QA_BITRATE")
        .map_or(Ok(Some(8)), |s| serde_json::from_str::<Option<u8>>(&s))
        .map_err(|e| format!("Invalid QA bitrate: {e}"))?;
    let motion_size = env::var("ZET_QA_MOTION_SIZE")
        .ok()
        .map(|s| serde_json::from_str::<Dimensions>(&s))
        .transpose()
        .map_err(|e| format!("Invalid QA source size: {e}"))?;
    let synthetic = motion_size.is_some() || env::var_os("NUVION_QA_PIXELS").is_some();
    let udp = env::var_os("ZET_QA_UDP_VIDEO").is_some();
    let trial = synthetic && env::var_os("NUVION_QA_EXTERNAL_PLAY").is_none();
    if udp && !trial {
        return Err("Z1 measurement requires a synthetic fixture.".into());
    }
    if trial {
        crate::rtc::udp::setup()?;
    }
    let source = if let Some(size) = motion_size {
        size.validate()?;
        capture::Source::synthetic_size(size.width, size.height)
    } else if synthetic {
        capture::Source::synthetic()
    } else {
        if !ScreenCaptureAccess.preflight() {
            return Err("No existing screen recording permission for the fixture".into());
        }
        let pid = env::var("NUVION_QA_PID")
            .map_err(|e| e.to_string())?
            .parse()
            .map_err(|_| "Invalid fixture PID")?;
        let id = env::var("NUVION_QA_SCENE")
            .map_err(|e| e.to_string())?
            .parse::<uuid::Uuid>()
            .map_err(|e| e.to_string())?;
        let title = format!("Nuvion-test-{id}");
        capture::sources()
            .await?
            .into_iter()
            .find(|s| s.fixture(pid, &title))
            .ok_or("Fixture window not found")?
            .select()
            .await?
    };
    eprintln!("QA selected fixture window");
    let host = Host::start(
        source,
        HostOptions {
            limit: Some(Dimensions::FULL_HD),
            fps,
            bitrate_mbps,
            game: true,
            system_audio: env::var_os("ZET_QA_AUDIO_TONE").is_some(),
            bind: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            port_mapping: false,
        },
    )?;
    let (mut address, key) = poll(|| {
        let s = active(&host)?;
        Ok(s.addresses.first().map(|a| (a.to_string(), s.key)))
    })
    .await?;
    let shaped = env::var_os("NUVION_QA_LINK").is_some();
    if shaped {
        let local: SocketAddr = address.parse().map_err(|_| "Invalid host bind")?;
        let tmp = dir.join("host-port.tmp");
        fs::write(&tmp, local.port().to_string()).map_err(|e| e.to_string())?;
        fs::rename(tmp, dir.join("host.port")).map_err(|e| e.to_string())?;
        let port = poll(|| match fs::read_to_string(dir.join("proxy.port")) {
            Ok(s) => s.parse::<u16>().map(Some).map_err(|e| e.to_string()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.to_string()),
        })
        .await?;
        address = SocketAddr::from((Ipv4Addr::LOCALHOST, port)).to_string();
    }
    eprintln!("QA host ready");
    let legacy = env::var_os("NUVION_QA_EXTERNAL_PLAY").is_some();
    let size = env::var("ZET_QA_RESOLUTION")
        .ok()
        .map(|s| serde_json::from_str::<StreamSize>(&s))
        .transpose()
        .map_err(|e| e.to_string())?
        .unwrap_or(StreamSize::Fit(Dimensions::FULL_HD));
    let session = if legacy {
        // The archived Play test binary reads its one-use key from this private
        // directory. Only the final recording/measurements leave that directory.
        let tmp = dir.join("request.tmp");
        fs::write(
            &tmp,
            json!({"address":address,"key":key,"maxFps":fps,"decodeOnly":true}).to_string(),
        )
        .map_err(|e| e.to_string())?;
        fs::rename(tmp, dir.join("request.json")).map_err(|e| e.to_string())?;
        None
    } else {
        Some(Session::start(
            &address,
            "Zet QA host".into(),
            key,
            ClientVideo {
                prefer_z1: udp,
                codec,
                fps: Some(fps),
                resolution: Some(size),
            },
            None,
            dir.to_owned(),
        )?)
    };
    if let Some(client) = session.as_ref() {
        client.set_vsync(env::var_os("ZET_QA_NO_VSYNC").is_none());
        client.set_video_effects(metalfx, frame_generation);
    }
    let (ip, id) = poll(|| Ok(active(&host)?.requests.first().map(|r| (r.ip, r.id)))).await?;
    if !ip.is_loopback() {
        return Err("Unexpected non-loopback request".into());
    }
    if session
        .as_ref()
        .is_some_and(|s| !s.snapshot().stats.is_null())
    {
        return Err("Video arrived before approval".into());
    }
    eprintln!("QA approving local viewer");
    host.approve(ip, id);
    poll(|| {
        if let Some(ref session) = session {
            let v = session.snapshot();
            if v.finished {
                return Err(v.message);
            }
        }
        Ok((active(&host)?.phase == HostPhase::Connected).then_some(()))
    })
    .await?;
    eprintln!("QA capture and data channel running");
    host.record(dir.to_owned());
    let client = if let Some(ref session) = session {
        let mut last_diag = std::time::Instant::now();
        poll(|| {
            let h = active(&host)?;
            if last_diag.elapsed() >= Duration::from_secs(3) {
                let s = session.snapshot();
                eprintln!(
                    "QA host encoded={} target={} kbit/s loss={} client received={} decoded={} shown={}",
                    h.stats["encodedFrames"],
                    h.stats["requestedBitrateCapKbps"],
                    h.stats["fractionLost"],
                    s.stats["receivedFrames"],
                    s.stats["decodedFrames"],
                    s.stats["presentedFrames"]
                );
                last_diag = std::time::Instant::now();
            }
            let s = session.snapshot();
            if s.finished || s.control {
                return Err(s.message);
            }
            let key = if synthetic {
                "decodedFrames"
            } else {
                "presentedFrames"
            };
            Ok((s.stats[key].as_u64().unwrap_or(0) > 0).then_some(()))
        })
        .await?;
        session.record()?;
        let seconds = if shaped {
            fs::write(dir.join("measure"), []).map_err(|e| e.to_string())?;
            match env::var("NUVION_QA_LINK").as_deref() {
                Ok("limited" | "transition") => 28,
                Ok("repair") => 26, // also exercise turning protection off after the last loss
                _ => 14,
            }
        } else if motion_size.is_some() {
            // Include several rate-control feedback intervals after startup.
            24
        } else {
            8
        };
        sleep(Duration::from_secs(seconds)).await;
        session.record()?;
        let s = session.snapshot();
        if s.saved_log.is_none() || s.control {
            return Err("Client recording failed".into());
        }
        s.stats
    } else {
        poll(|| {
            active(&host)?;
            if !dir.join("decoded.json").is_file() {
                return Ok(None);
            }
            let bytes = fs::read(dir.join("decoded.json")).map_err(|e| e.to_string())?;
            serde_json::from_slice(&bytes)
                .map(Some)
                .map_err(|e| e.to_string())
        })
        .await?
    };
    eprintln!("QA client measured");
    let stats = poll(|| {
        let s = active(&host)?.stats;
        Ok((s["encodedFrames"].as_u64().unwrap_or(0) > 0).then_some(s))
    })
    .await?;
    let cap_kbps = stats["requestedBitrateCapKbps"]
        .as_f64()
        .filter(|rate| *rate > 0.)
        .ok_or("Missing host encoder bitrate target")?;
    let reserved = stats["audioBudgetKbps"].as_f64().unwrap_or(0.)
        + stats["repairBudgetKbps"].as_f64().unwrap_or(0.);
    let total = stats["mediaBudgetKbps"]
        .as_f64()
        .ok_or("Missing media budget")?;
    if stats["targetFps"] != fps
        || stats["videoBitrateLimitMbps"] != json!(bitrate_mbps)
        || (cap_kbps + reserved - total).abs() > 0.001
        || bitrate_mbps.is_some_and(|rate| {
            total > f64::from(rate) * 1000. || (!shaped && total != f64::from(rate) * 1000.)
        })
    {
        return Err(format!("Unexpected host rate settings: {stats}"));
    }
    if !legacy {
        if stats["codec"] != codec.mime()
            || client["codec"] != codec.mime()
            || client["metalFxRequested"] != metalfx
        {
            return Err(format!(
                "Wrong codec or scaler: host {}, client {}, requested MetalFX {}",
                stats["codec"], client["codec"], client["metalFxRequested"]
            ));
        }
        if client["frameGenerationRequested"] != frame_generation
            || (frame_generation
                && fps == 30
                && (client["generatedFrames"].as_u64().unwrap_or_default() == 0
                    || client["originalPresentedFrames"]
                        .as_u64()
                        .unwrap_or_default()
                        == 0))
        {
            return Err(format!("Unexpected frame generation output: {client}"));
        }
        if metalfx
            && let (Some(w), Some(h), Some(ow), Some(oh)) = (
                client["width"].as_u64(),
                client["height"].as_u64(),
                client["outputWidth"].as_u64(),
                client["outputHeight"].as_u64(),
            )
            && ow > 0
            && oh > 0
        {
            let expected = if !crate::player::Player::metalfx_supported() {
                "unavailable"
            } else if ow >= w && oh >= h && (ow > w || oh > h) {
                "active"
            } else {
                "no-upscale"
            };
            if client["metalFxState"] != expected {
                return Err(format!(
                    "Expected MetalFX {expected} for {w}×{h} to {ow}×{oh}, got {}.",
                    client["metalFxState"]
                ));
            }
        }
        let client_cap = client["requestedBitrateCapKbps"]
            .as_f64()
            .filter(|rate| *rate > 0.)
            .ok_or("Client did not receive the host encoder bitrate target")?;
        if client["targetFps"] != fps
            || client.get("videoBitrateLimitMbps") != stats.get("videoBitrateLimitMbps")
            || bitrate_mbps.is_some_and(|rate| {
                client_cap > f64::from(rate) * 1000. || (!shaped && client_cap != cap_kbps)
            })
        {
            return Err(format!("Unexpected client rate settings: {client}"));
        }
        if stats["width"] != client["width"] || stats["height"] != client["height"] {
            return Err("Decoded frame dimensions disagree with the host encoder.".into());
        }
        if env::var_os("ZET_QA_AUDIO_TONE").is_some()
            && (stats["systemAudio"]["state"] != "streaming"
                || client["audio"]["testStereoVerified"] != true
                || client["audio"]["played"].as_u64().unwrap_or(0) < 200)
        {
            return Err(format!(
                "Stereo tone did not reach both output channels: {}",
                client["audio"]
            ));
        }
        if synthetic {
            let config = capture::Config {
                codec,
                limit: size.limit(),
                fps,
                bitrate_bps: (cap_kbps * 1000.) as u32,
            };
            let native = motion_size.unwrap_or(Dimensions::FULL_HD);
            let (w, h) = config.fit(native.width, native.height)?;
            if stats["width"] != w || stats["height"] != h {
                return Err(format!(
                    "Expected the negotiated stream to be {w} × {h}, got {} × {}.",
                    stats["width"], stats["height"]
                ));
            }
        }
    }
    host.stop();
    host.completion()
        .wait_for(|v| *v)
        .await
        .map_err(|e| e.to_string())?;
    eprintln!("QA host stopped");
    if let Some(session) = session {
        session
            .completion()
            .wait_for(|v| *v)
            .await
            .map_err(|e| e.to_string())?;
        let s = session.snapshot();
        if !s.finished || s.phase == "failed" {
            return Err(s.message);
        }
    }
    if host.snapshot().saved_log.is_none() {
        return Err("Host recording failed".into());
    }
    let fixture = if motion_size.is_some() {
        "generated-panning-nv12"
    } else if synthetic {
        "generated-nv12"
    } else {
        "screen-captured-window"
    };
    let mut result = json!({"source":fixture, "host":stats.as_ref(), "client":client});
    if motion_size.is_some() && env::var_os("ZET_QA_MEASURE_PSNR").is_some() {
        unsafe extern "C" {
            fn nuv_quality_read(totals: *mut u64);
        }
        let mut totals = [0u64; 5];
        // The native fixture copies exactly five counters under the sample lock.
        unsafe { nuv_quality_read(totals.as_mut_ptr()) };
        let [samples, y_count, y_error, uv_count, uv_error] = totals;
        if samples == 0 || y_count == 0 || uv_count == 0 {
            return Err("No decoded frames matched the motion reference.".into());
        }
        let psnr = |n: u64, squared: u64| 10. * (255. * 255. * n as f64 / squared as f64).log10();
        result["quality"] = json!({"samples":samples, "lumaPsnrDb":psnr(y_count,y_error),
            "chromaPsnrDb":psnr(uv_count,uv_error)});
    }
    if trial {
        result["delivery"] = crate::rtc::udp::report()?;
    }
    Ok(result)
}
