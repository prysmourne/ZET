//! Two separately paired loopback PCs in one receiving process, using only generated pixels.
use super::*;
use crate::{
    address_book::Computer,
    direct::{self, Identity, RequestKind},
    preview::SourcePreview,
};
use std::sync::Arc;
use uuid::Uuid;

async fn approve(host: &Host, kind: RequestKind) -> Result<(), String> {
    let request = poll(|| Ok(active(host)?.requests.into_iter().find(|r| r.kind == kind))).await?;
    if !request.ip.is_loopback() || request.identity.name != "QA viewer" {
        return Err("Unexpected viewer requesting the fixture".into());
    }
    host.approve(request.ip, request.id);
    Ok(())
}

async fn connect(
    dir: &Path,
    name: &str,
    width: u32,
    height: u32,
    fps: u16,
) -> Result<(Host, Arc<Session>), String> {
    let host = Host::start_named(
        capture::Source::synthetic_size(width, height),
        HostOptions {
            fps,
            limit: None,
            bitrate_mbps: Some(8),
            game: true,
            system_audio: false,
            bind: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            port_mapping: false,
        },
        Identity { name: name.into() },
        false,
        Arc::new(SourcePreview::new(None, 5)),
    )?;
    let (address, key) = poll(|| {
        let s = active(&host)?;
        Ok(s.bound.map(|address| (address, s.key)))
    })
    .await?;
    let id = Uuid::new_v4();
    let viewer = Identity {
        name: "QA viewer".into(),
    };
    if direct::pair(address, &key, id, &viewer).await?.is_some() {
        return Err("Unexpected unapproved pairing".into());
    }
    approve(&host, RequestKind::Pair).await?;
    let paired = loop {
        if let Some(pc) = direct::pair(address, &key, id, &viewer).await? {
            break pc;
        }
        sleep(Duration::from_millis(50)).await;
    };
    let pc = Computer {
        address,
        name: paired.name,
        credential: Some(paired.credential),
    };
    let session = Session::connect(
        &pc,
        viewer,
        ClientVideo {
            prefer_z1: env::var_os("ZET_QA_UDP_VIDEO").is_some(),
            fps: None,
            resolution: Some(StreamSize::Host),
            ..Default::default()
        },
        None,
        dir.to_owned(),
    )?;
    approve(&host, RequestKind::View).await?;
    Ok((host, session))
}

async fn video(session: &Session, size: (u32, u32), min_frames: u64) -> Result<u64, String> {
    poll(|| {
        let s = session.snapshot();
        if s.finished || s.control {
            return Err(s.message);
        }
        let frames = s.stats["decodedFrames"].as_u64().unwrap_or(0);
        if frames < min_frames {
            return Ok(None);
        }
        if s.stats["width"] != size.0 || s.stats["height"] != size.1 {
            return Err(format!(
                "Unexpected resolution in session for {} × {}",
                size.0, size.1
            ));
        }
        if s.stats["transport"] != expected_path() {
            return Err("The paired viewer selected the wrong media path.".into());
        }
        Ok(Some(frames))
    })
    .await
}

fn expected_path() -> &'static str {
    if env::var_os("ZET_QA_UDP_VIDEO").is_some() {
        "Z1"
    } else {
        "WebRTC"
    }
}

pub(super) async fn exercise(dir: &Path) -> Result<Value, String> {
    let (host_a, a) = connect(dir, "Studio", 640, 360, 30).await?;
    let (host_b, b) = connect(dir, "Gaming PC", 1280, 720, 60).await?;
    let (a_first, b_first) = tokio::try_join!(video(&a, (640, 360), 1), video(&b, (1280, 720), 1))?;
    for s in [&a, &b] {
        s.set_debug_info(true);
        s.record()?;
    }
    let (a_last, b_before) = tokio::try_join!(
        video(&a, (640, 360), a_first + 60),
        video(&b, (1280, 720), b_first + 120)
    )?;
    b.set_debug_info(false);
    a.stop(String::new());
    a.completion()
        .wait_for(|done| *done)
        .await
        .map_err(|e| e.to_string())?;
    let b_after = video(&b, (1280, 720), b_before + 90).await?;
    b.set_debug_info(true);
    b.stop(String::new());
    b.completion()
        .wait_for(|done| *done)
        .await
        .map_err(|e| e.to_string())?;
    for (s, h, width) in [(&a, &host_a, 640), (&b, &host_b, 1280)] {
        h.stop();
        h.completion()
            .wait_for(|done| *done)
            .await
            .map_err(|e| e.to_string())?;
        let s = s.snapshot();
        if s.phase != "closed" {
            return Err(s.message);
        }
        let log = fs::read(s.saved_log.ok_or("Session did not save its recording")?)
            .map_err(|e| e.to_string())?;
        let log: Value = serde_json::from_slice(&log).map_err(|e| e.to_string())?;
        let samples = log["samples"].as_array().ok_or("No samples")?;
        if samples.is_empty() || samples.iter().any(|row| row["width"] != width) {
            return Err("Recording does not belong to its own window".into());
        }
    }
    Ok(
        json!({"transport":expected_path(),"firstFrames":a_last,"secondBeforeDisconnect":b_before,"secondAfterDisconnect":b_after}),
    )
}
