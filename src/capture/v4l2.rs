//! Enumerate udev's per-node VIDIOC_QUERYCAP result without opening a camera.
//! Only an explicitly selected video node is opened by the capture pipeline.
use super::{Input, Item, Source};
use crate::resolution::Dimensions;
use std::{
    fs::{self, File},
    io::ErrorKind,
    os::unix::fs::{FileTypeExt, MetadataExt},
    path::{Path, PathBuf},
    sync::Arc,
};

#[derive(Debug)]
pub(in crate::capture) struct Device {
    pub(super) gate: crate::capture::gst::DeviceGate,
    node: String,
    sysfs: PathBuf,
    identity: (u64, u64),
    dev: u64,
    // Keep the kernfs inode alive from listing to capture. A freshly plugged
    // camera may reuse the same /dev/videoN, including the same USB port.
    _instance: File,
}

fn capture_capable(properties: &str) -> bool {
    properties
        .lines()
        .find_map(|line| line.strip_prefix("E:ID_V4L_CAPABILITIES="))
        .is_some_and(|caps| {
            caps.split(':').any(|c| c == "capture")
                && !caps.split(':').any(|c| c == "video_m2m" || c == "touch")
        })
}

pub(super) fn devices() -> Result<Vec<Source>, String> {
    let entries = match fs::read_dir("/sys/class/video4linux") {
        Ok(entries) => entries,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("Could not list video devices: {e}")),
    };
    let mut sources = Vec::new();
    let mut missing_capabilities = false;
    for entry in entries {
        let entry = entry.map_err(|e| e.to_string())?;
        let Some(node) = entry
            .file_name()
            .to_str()
            .and_then(|s| s.strip_prefix("video"))
            .and_then(|suffix| suffix.parse::<u32>().ok())
        else {
            continue;
        };
        let node = format!("video{node}");
        let sysfs = entry.path();
        let Ok(instance) = File::open(&sysfs) else {
            continue;
        };
        let sys = instance.metadata().map_err(|e| e.to_string())?;
        let Ok(devnum) = fs::read_to_string(sysfs.join("dev")) else {
            continue;
        };
        let Ok(dev) = fs::metadata(Path::new("/dev").join(&node)) else {
            continue;
        };
        if !dev.file_type().is_char_device() {
            continue;
        }
        let Ok(props) = fs::read_to_string(format!("/run/udev/data/c{}", devnum.trim())) else {
            missing_capabilities = true;
            continue;
        };
        if !capture_capable(&props) {
            continue;
        }
        let name = fs::read_to_string(sysfs.join("name")).map_err(|e| e.to_string())?;
        let device = Device {
            gate: Default::default(),
            node: node.clone(),
            sysfs,
            identity: (sys.dev(), sys.ino()),
            dev: dev.rdev(),
            _instance: instance,
        };
        sources.push(Source {
            label: format!("{} · /dev/{node}", name.trim()),
            item: Item::Device(Arc::new(device)),
        });
    }
    if sources.is_empty() && missing_capabilities {
        return Err(
            "The video nodes are present, but their udev capture capabilities are unavailable."
                .into(),
        );
    }
    sources.sort_by(|a, b| a.label.cmp(&b.label));
    Ok(sources)
}

impl Device {
    pub(in crate::capture) fn verify(&self) -> Result<(), String> {
        let sys = fs::metadata(&self.sysfs)
            .map_err(|e| format!("The selected camera or capture card is unavailable: {e}"))?;
        let dev = fs::metadata(Path::new("/dev").join(&self.node)).map_err(|e| e.to_string())?;
        if (sys.dev(), sys.ino()) != self.identity
            || !dev.file_type().is_char_device()
            || self.dev != dev.rdev()
        {
            return Err("The video device changed. Refresh and select it again.".into());
        }
        Ok(())
    }

    pub(super) fn select(self: Arc<Self>) -> Result<Arc<Self>, String> {
        self.verify()?;
        let path = Path::new("/dev").join(&self.node);
        // This is a permissions check after the user has selected the camera.
        File::open(&path).map_err(|e| format!("Could not open {}: {e}", path.display()))?;
        self.verify()?;
        Ok(self)
    }

    pub(super) fn input(
        self: &Arc<Self>,
        fps: u16,
        limit: Option<Dimensions>,
    ) -> Result<Input, String> {
        self.verify()?;
        let caps = crate::capture::gst::device_caps(fps, limit);
        Ok(Input {
            description: format!(
                "v4l2src name=source device=/dev/{} do-timestamp=true ! capsfilter caps=\"{caps}\" ! decodebin",
                self.node
            ),
            geometry: None,
            drawable: None,
            device: Some(self.clone()),
            _fd: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    #[ignore = "requires an isolated Linux vivid camera specified with ZET_VIVID_NODE"]
    async fn selected_kernel_camera_produces_a_preview_and_h264() {
        use crate::capture::{Config, SourceKind, Stream};
        let node = std::env::var("ZET_VIVID_NODE").expect("specify only a disposable vivid node");
        let candidates = devices().unwrap();
        let selected = candidates
            .into_iter()
            .find(|source| match &source.item {
                Item::Device(device) if device.node == node => {
                    fs::canonicalize(device.sysfs.join("device/driver"))
                        .is_ok_and(|p| p.ends_with("vivid"))
                }
                _ => false,
            })
            .expect("the named video capture node must belong to the vivid test driver");
        assert_eq!(selected.kind(), SourceKind::Device);
        let selected = selected.select().await.unwrap();
        assert_eq!(selected.kind(), SourceKind::Device);
        assert!(selected.control_geometry().is_none());
        let image = {
            let source = selected.clone();
            tokio::task::spawn_blocking(move || crate::capture::thumbnail(&source))
                .await
                .unwrap()
                .unwrap()
        };
        assert!(image.pixels().any(|p| p != image.get_pixel(0, 0)));
        tokio::time::timeout(std::time::Duration::from_secs(12), async {
            let mut stream = Stream::start(
                selected.clone(),
                Config {
                    codec: crate::video_codec::VideoCodec::H264,
                    limit: Some(Dimensions::HD),
                    fps: 30,
                    bitrate_bps: 2_000_000,
                },
            )
            .await
            .unwrap();
            for _ in 0..3 {
                assert!(!stream.next_frame().await.unwrap().annex_b.is_empty());
            }
            let camera = selected.clone();
            assert!(
                tokio::task::spawn_blocking(move || crate::capture::thumbnail(&camera))
                    .await
                    .unwrap()
                    .is_none()
            );
            assert!(!stream.next_frame().await.unwrap().annex_b.is_empty());
        })
        .await
        .unwrap();
    }

    #[test]
    fn list_video_capture_nodes_but_skip_metadata_codecs_and_outputs() {
        let props = |caps| format!("E:ID_V4L_CAPABILITIES=:{caps}:\n");
        assert!(capture_capable(&props("capture:streaming")));
        assert!(capture_capable(&props("video_output:capture:mplane")));
        for caps in [
            "meta_capture",
            "sdr_capture",
            "video_output",
            "capture:video_m2m",
            "touch:capture",
        ] {
            assert!(!capture_capable(&props(caps)));
        }
    }
}
