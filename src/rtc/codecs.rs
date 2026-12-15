use crate::video_codec::VideoCodec;
use webrtc::{
    api::media_engine::MediaEngine,
    peer_connection::sdp::{sdp_type::RTCSdpType, session_description::RTCSessionDescription},
    rtp_transceiver::rtp_codec::{RTCRtpCodecCapability, RTCRtpCodecParameters, RTPCodecType},
    sdp::description::session::SessionDescription,
};

const HEVC_PT: u8 = 102;
const HEVC_LEVEL: u8 = 183;
const AVC_PROFILES: [&str; 5] = ["42e0", "4200", "4d00", "640c", "6400"];

// A one-byte hint on the penultimate packet. Only sent when the marker
// packet follows in the very same pacing group. The picture still uses
// the normal RTP sequence space and marker, including with older peers.
pub(crate) const TAIL_URI: &str = "urn:zet:rtp-hdrext:tail-v1";

pub(crate) fn register_tail(media: &mut MediaEngine) -> webrtc::error::Result<()> {
    media.register_header_extension(
        webrtc::rtp_transceiver::rtp_codec::RTCRtpHeaderExtensionCapability {
            uri: TAIL_URI.into(),
        },
        RTPCodecType::Video,
        None,
    )
}

pub(crate) struct Tail;

impl webrtc::util::marshal::MarshalSize for Tail {
    fn marshal_size(&self) -> usize {
        1
    }
}

impl webrtc::util::marshal::Marshal for Tail {
    fn marshal_to(&self, out: &mut [u8]) -> webrtc::util::Result<usize> {
        *out.first_mut().ok_or(webrtc::util::Error::ErrBufferShort)? = 1;
        Ok(1)
    }
}

pub(crate) fn register(
    media: &mut MediaEngine,
    codec: VideoCodec,
    receiver: bool,
) -> webrtc::error::Result<()> {
    let register = |media: &mut MediaEngine, pt, fmtp| {
        media.register_codec(
            RTCRtpCodecParameters {
                capability: RTCRtpCodecCapability {
                    mime_type: codec.mime().into(),
                    clock_rate: 90_000,
                    sdp_fmtp_line: fmtp,
                    ..Default::default()
                },
                payload_type: pt,
                ..Default::default()
            },
            RTPCodecType::Video,
        )
    };
    match codec {
        VideoCodec::H264 => {
            let profiles = if receiver {
                &AVC_PROFILES[..]
            } else {
                &AVC_PROFILES[..1]
            };
            for (i, profile) in profiles.iter().enumerate() {
                register(
                    media,
                    96 + i as u8,
                    format!(
                        "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id={profile}34"
                    ),
                )?;
            }
        }
        VideoCodec::H265 => {
            // The encoders choose their actual PTL after the viewer selects a
            // size. VideoToolbox emits Main tier 6.1 at 100 Mbit/s. High-tier
            // decoders also accept Main tier, and other encoders may use High.
            register(
                media,
                HEVC_PT,
                format!("profile-id=1;tier-flag=1;level-id={HEVC_LEVEL}"),
            )?;
        }
    }
    Ok(())
}

// Both endpoints use one screen transceiver. Only payloads listed in an active
// receiving video m-line of the answer can be used by the sender.
pub(crate) fn accepted(
    answer: &RTCSessionDescription,
    hevc_available: bool,
) -> webrtc::error::Result<Option<(VideoCodec, RTCRtpCodecParameters)>> {
    Ok(accepted_video(&answer.unmarshal()?, hevc_available))
}

pub(crate) fn accepted_video(
    answer: &SessionDescription,
    hevc_available: bool,
) -> Option<(VideoCodec, RTCRtpCodecParameters)> {
    parameters(answer, RTCSdpType::Answer, |codec, fmtp| {
        codec == VideoCodec::H264
            || (hevc_available
            // Tier is symmetric (RFC 7798 §8.3.2). An answerer can negotiate
            // a lower level, but this sender cannot enforce that lower ceiling.
            && parameter(fmtp, "tier-flag") == Some("1")
            && parameter(fmtp, "level-id").and_then(|id| id.parse::<u8>().ok()) == Some(HEVC_LEVEL))
    })
}

pub(super) fn permits(
    sdp: &RTCSessionDescription,
    codec: VideoCodec,
) -> webrtc::error::Result<bool> {
    Ok(parameters(&sdp.unmarshal()?, sdp.sdp_type, |candidate, _| {
        candidate == codec
    })
    .is_some())
}

fn parameter<'a>(fmtp: &'a str, key: &str) -> Option<&'a str> {
    fmtp.split(';')
        .filter_map(|field| field.trim().split_once('='))
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, value)| value)
}

fn parameters(
    description: &SessionDescription,
    sdp_type: RTCSdpType,
    select: impl Fn(VideoCodec, &str) -> bool,
) -> Option<(VideoCodec, RTCRtpCodecParameters)> {
    let direction = |a: &&webrtc::sdp::description::common::Attribute| {
        matches!(
            a.key.as_str(),
            "sendonly" | "recvonly" | "sendrecv" | "inactive"
        )
    };
    let session_direction = description.attributes.iter().find(direction);
    let incompatible = if sdp_type == RTCSdpType::Offer {
        "recvonly"
    } else {
        "sendonly"
    };
    for media in &description.media_descriptions {
        if media.media_name.media != "video" || media.media_name.port.value == 0 {
            continue;
        }
        let media_direction = media
            .attributes
            .iter()
            .find(direction)
            .or(session_direction);
        if media_direction.is_some_and(|a| a.key == "inactive" || a.key == incompatible) {
            continue;
        }
        for pt in &media.media_name.formats {
            let attribute = |key| {
                media
                    .attributes
                    .iter()
                    .filter(|a| a.key == key)
                    .filter_map(|a| a.value.as_deref()?.split_once(char::is_whitespace))
                    .find(|(id, _)| id == pt)
                    .map(|(_, value)| value.trim())
            };
            let Some(map) = attribute("rtpmap") else {
                continue;
            };
            let fmtp = attribute("fmtp").unwrap_or_default();
            let parameter = |key| parameter(fmtp, key);
            let codec = if map.eq_ignore_ascii_case("H264/90000")
                && parameter("packetization-mode") == Some("1")
            {
                VideoCodec::H264
            } else if map.eq_ignore_ascii_case("H265/90000")
                && parameter("profile-space").is_none_or(|v| v == "0")
                && parameter("profile-id").is_none_or(|v| v == "1")
                && parameter("tier-flag").is_none_or(|v| matches!(v, "0" | "1"))
                && parameter("level-id")
                    .is_none_or(|v| v.parse::<u8>().is_ok_and(|n| n <= HEVC_LEVEL))
                && parameter("sprop-max-don-diff").is_none_or(|v| v == "0")
                && parameter("tx-mode").is_none_or(|v| v.eq_ignore_ascii_case("SRST"))
            {
                VideoCodec::H265
            } else {
                continue;
            };
            if select(codec, fmtp)
                && let Ok(payload_type) = pt.parse::<u8>()
                && payload_type < 128
            {
                return Some((
                    codec,
                    RTCRtpCodecParameters {
                        capability: RTCRtpCodecCapability {
                            mime_type: codec.mime().into(),
                            clock_rate: 90_000,
                            sdp_fmtp_line: fmtp.to_owned(),
                            ..Default::default()
                        },
                        payload_type,
                        ..Default::default()
                    },
                ));
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn description(lines: &str) -> RTCSessionDescription {
        RTCSessionDescription::answer(format!(
            "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\n{lines}"
        ))
        .unwrap()
    }

    #[test]
    fn only_advertised_compatible_payloads_in_the_active_direction_count() {
        for lines in [
            "m=video 0 RTP/AVP 110\r\na=rtpmap:110 H265/90000\r\n",
            "m=video 9 RTP/AVP 96\r\na=rtpmap:110 H265/90000\r\n",
            "m=video 9 RTP/AVP 110\r\na=sendonly\r\na=rtpmap:110 H265/90000\r\n",
            "a=inactive\r\nm=video 9 RTP/AVP 110\r\na=rtpmap:110 H265/90000\r\n",
            "m=video 9 RTP/AVP 110\r\na=rtpmap:110 H265/90000\r\na=fmtp:110 sprop-max-don-diff=1\r\n",
        ] {
            assert!(
                !permits(&description(lines), VideoCodec::H265).unwrap(),
                "{lines:?}"
            );
        }
        let choice = description(
            "a=inactive\r\nm=video 9 RTP/AVP 110 96\r\na=recvonly\r\na=rtpmap:96 H264/90000\r\na=fmtp:96 packetization-mode=1\r\na=rtpmap:110 H265/90000\r\na=fmtp:110 profile-id=1;tier-flag=1;level-id=183\r\n",
        );
        let (codec, params) = accepted(&choice, true).unwrap().unwrap();
        assert_eq!((codec, params.payload_type), (VideoCodec::H265, 110));
        let offer = RTCSessionDescription::offer(choice.sdp.clone()).unwrap();
        assert!(!permits(&offer, VideoCodec::H265).unwrap());
        let lower_tier =
            RTCSessionDescription::answer(choice.sdp.replace("tier-flag=1", "tier-flag=0"))
                .unwrap();
        assert_eq!(
            accepted(&lower_tier, true).unwrap().unwrap().0,
            VideoCodec::H264
        );
        assert!(permits(&lower_tier, VideoCodec::H265).unwrap());
        let lower_level =
            RTCSessionDescription::answer(choice.sdp.replace("level-id=183", "level-id=153"))
                .unwrap();
        assert_eq!(
            accepted(&lower_level, true).unwrap().unwrap().0,
            VideoCodec::H264
        );
    }
}
