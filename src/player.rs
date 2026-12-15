//! Native presentation and input. Both backends stamp events with the local
//! capture grant; RTC checks that grant again before sending them to the host.
mod event_queue;
mod frame_queue;
use event_queue::EventSender;
pub(crate) use event_queue::merge_motion;
use frame_queue::FrameQueue;
#[cfg(not(target_os = "macos"))]
use frame_queue::{MAX_FRAME, slice_kind};

#[cfg(target_os = "macos")]
#[repr(C)]
#[derive(Default, Copy, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PresentationDrops {
    pub stale_timestamp: u64,
    pub replaced_before_draw: u64,
    pub drawable_unavailable: u64,
    pub not_presented: u64,
}

#[cfg(target_os = "macos")]
#[repr(C)]
#[derive(Default, Copy, Clone, serde::Serialize, serde::Deserialize)]
pub struct GenerationStats {
    pub computed: u64,
    pub compute_us: u64,
    pub presented: u64,
    pub skipped: u64,
    pub state: u32,
    pub width: u32,
    pub height: u32,
    pub error: i32,
}

#[repr(C)]
#[derive(Default, Copy, Clone, serde::Serialize, serde::Deserialize)]
pub struct PlayerStats {
    pub decoded: u64,
    pub presented: u64,
    pub dropped: u64,
    pub decode_us: u64,
    pub present_us: u64,
    pub width: u32,
    pub height: u32,
    #[cfg(target_os = "macos")]
    #[serde(default)]
    pub presentation_drops: PresentationDrops,
    #[cfg(target_os = "macos")]
    #[serde(default)]
    pub metalfx_state: u32,
    #[cfg(target_os = "macos")]
    #[serde(default)]
    pub output_width: u32,
    #[cfg(target_os = "macos")]
    #[serde(default)]
    pub output_height: u32,
    #[cfg(target_os = "macos")]
    #[serde(default)]
    pub render_revision: u64,
    #[cfg(target_os = "macos")]
    #[serde(default)]
    pub render_gpu_us: u64,
    #[cfg(target_os = "macos")]
    #[serde(default)]
    pub render_gpu_frames: u64,
    #[cfg(target_os = "macos")]
    #[serde(default)]
    pub generation: GenerationStats,
    #[cfg(target_os = "macos")]
    #[serde(default)]
    pub drawable_wait_us: u64,
    #[cfg(target_os = "macos")]
    #[serde(default)]
    pub drawable_wait_count: u64,
    #[cfg(target_os = "macos")]
    #[serde(default)]
    pub ready_to_commit_us: u64,
    #[cfg(target_os = "macos")]
    #[serde(default)]
    pub commit_to_present_us: u64,
    #[cfg(target_os = "macos")]
    #[serde(default)]
    pub gpu_end_to_present_us: u64,
    #[cfg(target_os = "macos")]
    #[serde(default)]
    pub gpu_end_to_present_count: u64,
}

pub enum Event {
    InputNotice(String),
    Input {
        grant: String,
        event: serde_json::Value,
    },
    Keyframe,
}

#[cfg(target_os = "macos")]
#[path = "player/cocoa.rs"]
mod cocoa;
#[cfg(target_os = "macos")]
pub use cocoa::Player;
#[cfg(target_os = "macos")]
pub const IMPLEMENTATION: &str = "native-videotoolbox-metal";

#[cfg(not(target_os = "macos"))]
#[path = "player/portable.rs"]
mod portable;
#[cfg(not(target_os = "macos"))]
pub use portable::{Player, game_main};
#[cfg(not(target_os = "macos"))]
pub const IMPLEMENTATION: &str = "native-openh264-opengl";
