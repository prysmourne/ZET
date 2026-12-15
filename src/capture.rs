//! Locally selected video sources and encoded video access units.
use crate::{resolution::Dimensions, video_codec::VideoCodec};
use std::time::Instant;

#[cfg(any(target_os = "linux", test))]
#[path = "capture/desktop_layout.rs"]
mod desktop_layout;
#[cfg(any(windows, target_os = "linux"))]
#[path = "capture/gst.rs"]
mod gst;
#[cfg(target_os = "macos")]
#[path = "capture/macos.rs"]
mod platform;
#[cfg(target_os = "linux")]
#[path = "capture/linux.rs"]
mod platform;
#[cfg(windows)]
#[path = "capture/windows.rs"]
mod platform;
#[cfg(any(windows, target_os = "linux"))]
#[path = "capture/runtime.rs"]
pub(crate) mod runtime;
#[cfg(any(test, all(windows, feature = "qa")))]
mod slices;

#[cfg(any(windows, target_os = "linux"))]
pub use gst::Stream;
#[cfg(any(windows, target_os = "linux"))]
pub(crate) use gst::{supports_hevc, thumbnail};
pub use platform::{Source, devices, sources};
#[cfg(target_os = "macos")]
pub use platform::{Stream, request_screen_sources};
#[cfg(target_os = "macos")]
pub(crate) use platform::{supports_hevc, thumbnail};

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) enum SourceKind {
    Display,
    Window,
    Device,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum WindowsCaptureApi {
    Dxgi,
    DxgiComposite,
    Wgc,
    MediaFoundation,
}

impl WindowsCaptureApi {
    pub(crate) fn from_report(value: &serde_json::Value) -> Option<Self> {
        serde::Deserialize::deserialize(value).ok()
    }
}

pub(crate) fn active_display_count() -> Option<usize> {
    #[cfg(windows)]
    {
        platform::active_display_count()
    }
    #[cfg(target_os = "macos")]
    {
        core_graphics::display::CGDisplay::active_display_count()
            .ok()
            .map(|n| n as usize)
    }
    #[cfg(target_os = "linux")]
    None
}

#[derive(Clone, Copy, Debug)]
pub struct Config {
    pub codec: VideoCodec,
    pub limit: Option<Dimensions>,
    pub fps: u16,
    pub bitrate_bps: u32,
}

impl Config {
    pub(super) fn check(self) -> Result<(), String> {
        if self.limit.is_some_and(|size| size.validate().is_err())
            || !(30..=240).contains(&self.fps)
            || self.bitrate_bps == 0
        {
            return Err("Check the stream resolution, frame rate and bitrate.".into());
        }
        Ok(())
    }

    /// Fit the source into the selected bounding box; 4:2:0 encoders require
    /// even dimensions. This also preserves portrait and ultrawide desktops.
    pub fn fit(self, width: u32, height: u32) -> Result<(u32, u32), String> {
        self.fit_pixels(width, height, 1, 1)
    }

    /// Normalize non-square camera pixels without enlarging either source axis.
    fn fit_pixels(
        self,
        width: u32,
        height: u32,
        par_n: u32,
        par_d: u32,
    ) -> Result<(u32, u32), String> {
        Self::fit_to(self.limit, self.fps, (width, height), (par_n, par_d))
    }

    fn fit_to(
        limit: Option<Dimensions>,
        fps: u16,
        (width, height): (u32, u32),
        (par_n, par_d): (u32, u32),
    ) -> Result<(u32, u32), String> {
        if width < 2 || height < 2 || par_n == 0 || par_d == 0 {
            return Err("The selected source has no image yet.".into());
        }
        // Both codecs use the same raster for a given source, frame rate and limit.
        // H.264 Level 5.2 is the ceiling shared with the OpenH264 decoder.
        // Annex A limits the frame, macroblocks/second, and either axis to sqrt(8*MaxFS) MBs.
        const MAX_FS: u32 = 36_864;
        const MAX_MBPS: u32 = 2_073_600;
        const MAX_EDGE: u32 = 543 * 16;
        let max_blocks = MAX_FS.min(MAX_MBPS / u32::from(fps.max(1)));
        let bound = limit.unwrap_or(Dimensions { width, height });
        let cap_w = width.min(bound.width).min(MAX_EDGE);
        let cap_h = height.min(bound.height).min(MAX_EDGE);
        if cap_w < 2 || cap_h < 2 {
            return Err("The frame size limit must be at least 2 × 2 pixels.".into());
        }
        let aspect_w = u128::from(width) * u128::from(par_n);
        let aspect_h = u128::from(height) * u128::from(par_d);
        let even = |v: u128| (v as u32 & !1).max(2);
        let fit = |w: u32| {
            let (w, h) = (u128::from(w), u128::from(cap_h));
            if w * aspect_h <= h * aspect_w {
                (even(w), even(w * aspect_h / aspect_w))
            } else {
                (even(h * aspect_w / aspect_h), even(h))
            }
        };
        let fits = |(w, h): (u32, u32)| w.div_ceil(16) * h.div_ceil(16) <= max_blocks;
        let size = fit(cap_w);
        if fits(size) {
            return Ok(size);
        }
        // Search just at stream negotiation. The padded block count is monotonic.
        let (mut lo, mut hi) = (2, cap_w);
        while lo < hi {
            let mid = lo + (hi - lo).div_ceil(2);
            if fits(fit(mid)) {
                lo = mid;
            } else {
                hi = mid - 1;
            }
        }
        Ok(fit(lo))
    }
}

pub struct Frame {
    pub annex_b: Vec<u8>,
    /// False only for a complete group of NAL units preceding the last slice.
    /// All groups of an access unit share the exact same capture timestamp.
    pub end_of_picture: bool,
    pub captured_at: Instant,
    /// Encoder output for this access unit, when its timestamp can be matched.
    pub encoded_at: Option<Instant>,
}

#[derive(Clone, Copy, Default, Debug)]
pub struct StageTime {
    pub samples: u64,
    pub total_us: u64,
}

#[derive(Clone, Copy, Default, Debug)]
pub struct PipelineStats {
    pub queue_in: u64,
    pub queue_out: u64,
    pub encoder_in: u64,
    pub encoder_out: u64,
    pub queue_overruns: u64,
    pub source_age: StageTime,
    pub queue_wait: StageTime,
    pub conversion: StageTime,
    pub encode: StageTime,
    pub output_wait: StageTime,
    pub handoff_wait: StageTime,
}

#[derive(Clone, Copy, Default, Debug)]
pub struct WgcStats {
    pub arrivals: u64,
    pub frames: u64,
    pub superseded: u64,
    pub clock_us: u64,
    pub pool_us: u64,
    pub wait_us: u64,
    pub device_lock_us: u64,
    pub copy_submit_us: u64,
    pub frame_age_us: u64,
    pub age_samples: u64,
}

#[derive(Clone, Copy, Default, Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DxgiStats {
    pub frames: u64,
    pub desktop_frames: u64,
    pub cursor_only_frames: u64,
    pub repeated_frames: u64,
    pub timeouts: u64,
    pub acquired_desktop_frames: u64,
    pub accumulated_frames: u64,
    pub coalesced_frames: u64,
    pub protected_masked_frames: u64,
}

#[derive(Clone, Copy, Default, Debug)]
pub struct Stats {
    pub captured_frames: u64,
    pub encoded_frames: u64,
    pub timed_frames: u64,
    pub capture_to_encoded_us: u64,
    pub wgc_high_rate_active: Option<bool>,
    pub pipeline: Option<PipelineStats>,
    pub wgc: Option<(Instant, WgcStats)>,
    pub dxgi: Option<(Instant, DxgiStats)>,
    pub dxgi_event_active: Option<bool>,
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn chroma_size_fits_portrait_ultrawide_and_small_sources() {
        let c = Config {
            codec: VideoCodec::H264,
            limit: Some(Dimensions {
                width: 1920,
                height: 1080,
            }),
            fps: 60,
            bitrate_bps: 8_000_000,
        };
        assert_eq!(c.fit(3440, 1440).unwrap(), (1920, 802));
        assert_eq!(c.fit(1080, 1920).unwrap(), (606, 1080));
        assert_eq!(c.fit(801, 603).unwrap(), (800, 602));
        assert!(c.fit(0, 1).is_err());
        let native = Config { limit: None, ..c };
        assert_eq!(native.fit(3840, 2160).unwrap(), (3840, 2160));
        assert_eq!(native.fit(2560, 1440).unwrap(), (2560, 1440));
        assert_eq!(native.fit_pixels(720, 576, 16, 15).unwrap(), (720, 540));
        assert_eq!(native.fit_pixels(720, 480, 8, 9).unwrap(), (640, 480));
        for fps in [30, 60, 120, 240] {
            let cap = Config { fps, ..native };
            for (w, h) in [
                (7680, 4320),
                (u32::MAX, u32::MAX),
                (4096, 100_000),
                (1280, 240),
            ] {
                let (x, y) = cap.fit(w, h).unwrap();
                let blocks = x.div_ceil(16) * y.div_ceil(16);
                assert!(x <= w && y <= h && x % 2 == 0 && y % 2 == 0);
                assert!(blocks <= 36_864 && blocks * u32::from(fps) <= 2_073_600);
            }
        }
    }
}
