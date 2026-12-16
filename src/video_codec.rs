use serde::{Deserialize, Serialize};
use webrtc::api::media_engine::{MIME_TYPE_H264, MIME_TYPE_HEVC};

// Both the assembler and player recycle one ordinary frame allocation.
// Do not retain the peak size of a large keyframe between pictures.
pub(crate) const MAX_SPARE: usize = 1024 * 1024;

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum VideoCodec {
    #[default]
    H264,
    H265,
}

impl VideoCodec {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::H264 => "H.264",
            Self::H265 => "H.265",
        }
    }

    pub(crate) fn mime(self) -> &'static str {
        match self {
            Self::H264 => MIME_TYPE_H264,
            Self::H265 => MIME_TYPE_HEVC,
        }
    }
}
