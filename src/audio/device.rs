#[cfg(any(windows, target_os = "linux"))]
#[path = "device/gst.rs"]
mod platform;
#[cfg(target_os = "macos")]
#[path = "device/macos.rs"]
mod platform;

pub(super) use platform::{Capture, Speaker};
