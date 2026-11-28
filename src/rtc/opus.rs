use crate::audio;
use webrtc::{
    api::media_engine::{MIME_TYPE_OPUS, MediaEngine},
    peer_connection::sdp::session_description::RTCSessionDescription,
    rtp_transceiver::rtp_codec::{RTCRtpCodecCapability, RTCRtpCodecParameters, RTPCodecType},
};

pub(crate) const PAYLOAD_TYPE: u8 = 111;

pub(crate) fn register(media: &mut MediaEngine) -> webrtc::error::Result<RTCRtpCodecCapability> {
    let codec = RTCRtpCodecCapability {
        mime_type: MIME_TYPE_OPUS.into(),
        clock_rate: audio::RATE,
        channels: audio::CHANNELS,
        sdp_fmtp_line: "minptime=10;stereo=1;sprop-stereo=1".into(),
        ..Default::default()
    };
    media.register_codec(
        RTCRtpCodecParameters {
            capability: codec.clone(),
            payload_type: PAYLOAD_TYPE,
            ..Default::default()
        },
        RTPCodecType::Audio,
    )?;
    Ok(codec)
}

pub(crate) fn accepted(answer: &RTCSessionDescription) -> webrtc::error::Result<bool> {
    let description = answer.unmarshal()?;
    for media in description.media_descriptions {
        if media.media_name.media != "audio"
            || media.media_name.port.value == 0
            || media.attribute("sendonly").is_some()
            || media.attribute("inactive").is_some()
        {
            continue;
        }
        for value in media
            .attributes
            .iter()
            .filter(|a| a.key == "rtpmap")
            .filter_map(|a| a.value.as_deref())
        {
            let mut map = value.split_ascii_whitespace();
            if let (Some(pt), Some(codec)) = (map.next(), map.next())
                && codec.eq_ignore_ascii_case("opus/48000/2")
                && media.media_name.formats.iter().any(|f| f == pt)
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
}
