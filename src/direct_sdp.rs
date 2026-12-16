//! Constrain both peers to the same BUNDLE transport while preserving the SDP's
//! DTLS fingerprint and ICE credentials. Encoded invitations keep the manual format.
use crate::{direct_media::IceCredentials, resolution::StreamSize};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use std::ops::RangeInclusive;
use uuid::Uuid;

pub(crate) const FPS_RANGE: RangeInclusive<u16> = 30..=240;
pub(crate) const MAX_CODE: usize = 128 * 1024;

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
pub(crate) struct ClientVideo {
    #[serde(rename = "maxFps", skip_serializing_if = "Option::is_none")]
    pub fps: Option<u16>,
    // Local preferences only. The answer carries the negotiated codec in
    // SDP and includes an ephemeral key only when both sides support Z1.
    #[serde(skip)]
    pub prefer_z1: bool,
    #[serde(skip)]
    pub codec: crate::video_codec::VideoCodec,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolution: Option<StreamSize>,
}

impl ClientVideo {
    pub fn validate(self) -> Result<(), &'static str> {
        if self.fps.is_some_and(|n| !FPS_RANGE.contains(&n)) {
            return Err("Enter a whole number from 30 to 240 FPS.");
        }
        if let Some(StreamSize::Fit(size)) = self.resolution {
            size.validate()?;
        }
        Ok(())
    }
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Invitation {
    version: u8,
    pub(crate) id: Uuid,
    #[serde(rename = "type")]
    kind: String,
    sdp: String,
    #[serde(rename = "z1v1", default, skip_serializing_if = "Option::is_none")]
    pub(crate) z1: Option<[u8; 32]>,
    #[serde(flatten)]
    pub(crate) video: ClientVideo,
}

impl Invitation {
    pub(crate) fn new(id: Uuid, kind: &str, sdp: String, video: ClientVideo) -> Self {
        Self {
            version: 1,
            z1: None,
            id,
            kind: kind.to_owned(),
            sdp,
            video,
        }
    }

    pub(crate) fn sdp(&self) -> &str {
        &self.sdp
    }

    pub(crate) fn encoded(&self) -> Result<String, String> {
        let bytes = serde_json::to_vec(self).map_err(|e| e.to_string())?;
        if bytes.len() > MAX_CODE * 3 / 4 {
            return Err("The WebRTC session description is too large.".into());
        }
        Ok(URL_SAFE_NO_PAD.encode(bytes))
    }

    pub(crate) fn read(input: &str, kind: &str) -> Result<Self, String> {
        let invalid = || "Invalid WebRTC session description.".to_owned();
        if input.len() > MAX_CODE {
            return Err(invalid());
        }
        let raw = URL_SAFE_NO_PAD
            .decode(input.trim())
            .map_err(|_| invalid())?;
        let value: Self = serde_json::from_slice(&raw).map_err(|_| invalid())?;
        if value.version != 1
            || value.kind != kind
            || value.video.validate().is_err()
            || !value.sdp.lines().any(|line| line.starts_with("m="))
            || !value.sdp.lines().any(sha256_fingerprint)
        {
            return Err(invalid());
        }
        Ok(value)
    }

    pub(crate) fn ice(&self) -> Result<IceCredentials, String> {
        let mut ufrag = None;
        let mut password = None;
        for line in self.sdp.lines() {
            if let Some(user) = line.strip_prefix("a=ice-ufrag:")
                && ufrag.replace(user).is_some_and(|old| old != user)
            {
                return Err("Direct IP connections require a single BUNDLE transport.".into());
            }
            if let Some(pwd) = line.strip_prefix("a=ice-pwd:")
                && password.replace(pwd).is_some_and(|old| old != pwd)
            {
                return Err("The media sections use different ICE credentials.".into());
            }
        }
        match (ufrag, password) {
            (Some(u), Some(p)) if !u.is_empty() && !p.is_empty() => Ok(IceCredentials {
                ufrag: u.to_owned(),
                password: p.to_owned(),
            }),
            _ => Err("The peer did not provide ICE credentials.".into()),
        }
    }

    pub(crate) fn routed(mut self, endpoint: SocketAddr) -> Self {
        // Use a numeric address selected by the local launcher. One candidate per
        // active media section keeps discarded interfaces out of ICE nomination.
        let mut revised = String::with_capacity(self.sdp.len());
        let candidate = format!(
            "a=candidate:nuvion 1 UDP 2130706431 {} {} typ host\r\na=end-of-candidates\r\n",
            endpoint.ip(),
            endpoint.port()
        );
        let mut active = false;
        for line in self.sdp.lines() {
            if let Some(m) = line.strip_prefix("m=") {
                if active {
                    revised.push_str(&candidate);
                }
                active = m
                    .split_ascii_whitespace()
                    .nth(1)
                    .is_some_and(|port| port != "0");
            }
            if line.starts_with("a=candidate:")
                || line == "a=end-of-candidates"
                || line.starts_with("a=remote-candidates:")
            {
                continue;
            }
            if line.starts_with("c=IN IP") {
                revised.push_str(if endpoint.is_ipv4() {
                    "c=IN IP4 0.0.0.0"
                } else {
                    "c=IN IP6 ::"
                });
            } else {
                revised.push_str(line);
            }
            revised.push_str("\r\n");
        }
        if active {
            revised.push_str(&candidate);
        }
        self.sdp = revised;
        self
    }
}

fn sha256_fingerprint(line: &str) -> bool {
    let Some((algorithm, digest)) = line
        .strip_prefix("a=fingerprint:")
        .and_then(|f| f.split_once(' '))
    else {
        return false;
    };
    algorithm.eq_ignore_ascii_case("sha-256")
        && digest.len() == 95
        && digest
            .split(':')
            .all(|byte| byte.len() == 2 && byte.bytes().all(|d| d.is_ascii_hexdigit()))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn candidates_are_replaced_without_changing_keys_or_reactivating_rejected_media() {
        let desc = Invitation {
            version: 1,
            z1: None,
            id: Uuid::new_v4(),
            kind: "offer".into(),
            video: ClientVideo::default(),
            sdp: concat!(
                "v=0\r\n",
                "m=video 9 UDP/TLS/RTP/SAVPF 96\r\n",
                "c=IN IP4 192.0.2.2\r\n",
                "a=ice-ufrag:abcd\r\n",
                "a=ice-pwd:secret-password-test\r\n",
                "a=fingerprint:sha-256 01:01:01:01:01:01:01:01:01:01:01:01:01:01:01:01:01:01:01:01:01:01:01:01:01:01:01:01:01:01:01:01\r\n",
                "a=candidate:old 1 UDP 1 old.local 48888 typ host\r\n",
                "a=end-of-candidates\r\n",
                "m=audio 0 UDP/TLS/RTP/SAVPF 111\r\n",
            )
            .into(),
        };
        let id = desc.id;
        let new = desc.routed("203.0.113.1:47990".parse().unwrap());
        assert_eq!(new.id, id);
        assert!(!new.sdp.contains("old.local"));
        assert!(new.sdp.contains("a=fingerprint:sha-256 01:01:01:01:01:01:01:01:01:01:01:01:01:01:01:01:01:01:01:01:01:01:01:01:01:01:01:01:01:01:01:01"));
        assert_eq!(new.sdp.matches("a=candidate:").count(), 1);
        assert_eq!(new.ice().unwrap().ufrag, "abcd");
    }

    #[test]
    fn routing_preserves_a_clients_optional_frame_limit() {
        let answer = |fps| {
            let json = serde_json::json!({
                "version": 1, "type": "answer", "id": Uuid::new_v4(), "sdp": concat!("m=video 9\r\n", "a=fingerprint:sha-256 02:02:02:02:02:02:02:02:02:02:02:02:02:02:02:02:02:02:02:02:02:02:02:02:02:02:02:02:02:02:02:02\r\n"), "maxFps": fps,
            });
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(&json).unwrap())
        };
        let parsed = Invitation::read(&answer(165), "answer").unwrap();
        assert!(parsed.z1.is_none());
        let routed = parsed.routed("127.0.0.1:5555".parse().unwrap());
        assert_eq!(routed.video.fps, Some(165));
        assert_eq!(routed.video.resolution, None);
        assert!(Invitation::read(&answer(241), "answer").is_err());
    }

    #[test]
    fn z1_preference_is_local_and_only_explicit_capability_travels() {
        let video = ClientVideo {
            prefer_z1: true,
            ..Default::default()
        };
        let mut offer = Invitation::new(Uuid::new_v4(), "offer", String::new(), video);
        let legacy = serde_json::to_value(&offer).unwrap();
        assert!(legacy.get("z1v1").is_none());
        assert!(legacy.get("prefer_z1").is_none());
        offer.z1 = Some([7; 32]);
        let mut value = serde_json::to_value(offer).unwrap();
        let other: Invitation = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(other.z1, Some([7; 32]));
        assert!(!other.video.prefer_z1);
        value["z1v1"] = serde_json::json!([7]);
        assert!(serde_json::from_value::<Invitation>(value).is_err());
    }

    #[test]
    fn untrusted_invitations_require_a_complete_dtls_fingerprint() {
        for digest in ["", "01", "00:zz", &"0".repeat(95)] {
            let sdp =
                format!("m=video 9 UDP/TLS/RTP/SAVPF 96\r\na=fingerprint:sha-256 {digest}\r\n");
            let code = Invitation::new(Uuid::new_v4(), "offer", sdp, ClientVideo::default())
                .encoded()
                .unwrap();
            assert!(Invitation::read(&code, "offer").is_err());
        }
    }

    #[test]
    fn source_size_and_bounding_box_survive_routing_and_invalid_boxes_are_rejected() {
        use crate::resolution::Dimensions;
        let address = "127.0.0.1:1337".parse().unwrap();
        for size in [
            None,
            Some(StreamSize::Host),
            Some(StreamSize::Fit(Dimensions {
                width: 1080,
                height: 2400,
            })),
            Some(StreamSize::Fit(Dimensions {
                width: 0,
                height: 1080,
            })),
        ] {
            let video = ClientVideo {
                fps: Some(120),
                resolution: size,
                ..Default::default()
            };
            let fp = ["ab"; 32].join(":");
            let code = Invitation::new(
                Uuid::new_v4(),
                "answer",
                format!("m=video 9\r\na=fingerprint:sha-256 {fp}\r\n"),
                video,
            )
            .encoded()
            .unwrap();
            let result = Invitation::read(&code, "answer");
            if matches!(size, Some(StreamSize::Fit(Dimensions { width: 0, .. }))) {
                assert!(result.is_err());
            } else {
                assert_eq!(result.unwrap().routed(address).video.resolution, size);
            }
        }
    }
}
