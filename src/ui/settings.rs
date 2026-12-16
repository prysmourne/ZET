use crate::{
    address_book, direct,
    direct_sdp::FPS_RANGE,
    resolution::{Dimensions, Resolution, StreamSize},
};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    io::{BufReader, ErrorKind, Write},
    net::{IpAddr, SocketAddr},
    path::Path,
};
use tempfile::NamedTempFile;

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(default)]
pub(super) struct Settings {
    pub name: String,
    pub lookup_region: bool,
    pub host_preview_minutes: u16,
    pub share_previews: bool,
    pub client_fps: String,
    pub show_debug_info: bool,
    pub vsync: bool,
    pub prefer_z1: bool,
    pub video_codec: crate::video_codec::VideoCodec,
    #[cfg(target_os = "macos")]
    pub metalfx: bool,
    #[cfg(target_os = "macos")]
    pub frame_generation: bool,
    #[cfg(target_os = "macos")]
    pub metalfx_scale: u8,
    #[serde(alias = "height", deserialize_with = "Resolution::read_preference")]
    pub resolution: Resolution,
    pub host_fps: u16,
    pub bitrate: Option<u8>,
    pub game: bool,
    pub bind: String,
    pub port_mapping: bool,
}

impl Default for Settings {
    fn default() -> Self {
        let os_name = gethostname::gethostname();
        let name: String = os_name
            .to_string_lossy()
            .chars()
            .filter(|c| !c.is_control())
            .take(100)
            .collect();
        Self {
            name: if name.trim().is_empty() {
                "Computer".into()
            } else {
                name
            },
            lookup_region: true,
            host_preview_minutes: crate::preview::DEFAULT_MINUTES,
            share_previews: true,
            client_fps: String::new(),
            show_debug_info: false,
            vsync: true,
            prefer_z1: true,
            video_codec: Default::default(),
            #[cfg(target_os = "macos")]
            metalfx: false,
            #[cfg(target_os = "macos")]
            frame_generation: false,
            #[cfg(target_os = "macos")]
            metalfx_scale: 67,
            resolution: Resolution::Client,
            host_fps: 60,
            bitrate: None,
            game: true,
            bind: "0.0.0.0".into(),
            port_mapping: true,
        }
    }
}

impl Settings {
    pub fn endpoint(&self) -> Result<SocketAddr, String> {
        let ip = self
            .bind
            .trim()
            .parse::<IpAddr>()
            .map_err(|_| "Enter a valid IPv4 or IPv6 address for the host interface.")?;
        Ok(SocketAddr::new(ip, 0))
    }
    pub fn client_limit(&self) -> Result<Option<u16>, String> {
        let text = self.client_fps.trim();
        if text.is_empty() {
            return Ok(None);
        }
        text.parse::<u16>()
            .ok()
            .filter(|n| FPS_RANGE.contains(n))
            .map(Some)
            .ok_or_else(|| {
                "Client FPS must be a whole number from 30 to 240, or blank to follow the host."
                    .into()
            })
    }
    pub fn identity(&self) -> direct::Identity {
        direct::Identity {
            name: self.name.trim().to_owned(),
        }
    }
    fn validate(&self) -> Result<(), String> {
        self.identity().validate()?;
        if self.host_preview_minutes == 0 {
            return Err("The preview interval must be at least one minute.".into());
        }
        if let Resolution::Fixed(size) = self.resolution {
            size.validate()?;
        }
        if !FPS_RANGE.contains(&self.host_fps)
            || self
                .bitrate
                .is_some_and(|b| !crate::host::BITRATE_PRESETS.contains(&b))
        {
            return Err("Check the video resolution, FPS and bitrate.".into());
        }
        #[cfg(target_os = "macos")]
        if !(50..=100).contains(&self.metalfx_scale) {
            return Err("The MetalFX render scale must be from 50 to 100%.".into());
        }
        self.client_limit()?;
        self.endpoint()?;
        Ok(())
    }
    /// The size to request when a session starts, given the client display.
    pub fn stream_size(&self, display: Option<Dimensions>) -> Result<StreamSize, &'static str> {
        let size = self.resolution.request(display)?;
        #[cfg(target_os = "macos")]
        if self.metalfx {
            // MetalFX upscales a smaller stream to the window.
            return Ok(size.scaled(self.metalfx_scale));
        }
        Ok(size)
    }
    // A profile copied from another Mac must not request a smaller stream
    // when this device cannot upscale it. Skip probing the GPU when disabled.
    #[cfg(target_os = "macos")]
    pub fn with_video_support(
        mut self,
        upscale: impl FnOnce() -> bool,
        interpolate: impl FnOnce() -> bool,
    ) -> Self {
        self.metalfx = self.metalfx && upscale();
        self.frame_generation = self.frame_generation && interpolate();
        self
    }
    fn read(dir: &Path) -> Result<Self, String> {
        let file = match File::open(dir.join("settings.json")) {
            Ok(f) => f,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e.to_string()),
        };
        let value: Self = serde_json::from_reader(BufReader::new(file))
            .map_err(|e| format!("Could not read settings: {e}"))?;
        value.validate()?;
        Ok(value)
    }
    fn write(&self, dir: &Path) -> Result<(), String> {
        self.validate()?;
        fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        let mut tmp = NamedTempFile::new_in(dir).map_err(|e| e.to_string())?;
        serde_json::to_writer_pretty(&mut tmp, self).map_err(|e| e.to_string())?;
        tmp.write_all(b"\n")
            .and_then(|_| tmp.as_file().sync_all())
            .map_err(|e| e.to_string())?;
        tmp.persist(dir.join("settings.json"))
            .map_err(|e| e.to_string())?;
        Ok(())
    }
    pub async fn load() -> Result<Self, String> {
        tokio::task::spawn_blocking(|| Self::read(&address_book::directory()?))
            .await
            .map_err(|e| e.to_string())?
    }
    pub async fn save(self) -> Result<Self, String> {
        tokio::task::spawn_blocking(move || {
            self.write(&address_book::directory()?)?;
            Ok(self)
        })
        .await
        .map_err(|e| e.to_string())?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resolution::Dimensions;

    #[cfg(target_os = "macos")]
    #[test]
    fn metalfx_only_scales_a_requested_client_or_fixed_size() {
        let mut settings = Settings {
            frame_generation: true,
            ..Default::default()
        };
        let screen = Some(Dimensions::FULL_HD);
        assert_eq!(
            settings.stream_size(screen),
            Ok(StreamSize::Fit(Dimensions::FULL_HD))
        );
        settings.metalfx = true;
        let unsupported = settings.clone().with_video_support(|| false, || true);
        assert!(!unsupported.metalfx && unsupported.frame_generation);
        assert_eq!(
            unsupported.stream_size(screen),
            Ok(StreamSize::Fit(Dimensions::FULL_HD))
        );
        settings = settings.with_video_support(|| true, || false);
        assert!(!settings.frame_generation && settings.metalfx);
        assert_eq!(
            settings.stream_size(screen),
            Ok(StreamSize::Fit(Dimensions {
                width: 1286,
                height: 724
            }))
        );
        settings.resolution = Resolution::Fixed(Dimensions::HD);
        settings.metalfx_scale = 50;
        assert_eq!(
            settings.stream_size(None),
            Ok(StreamSize::Fit(Dimensions {
                width: 640,
                height: 360
            }))
        );
        settings.resolution = Resolution::Host;
        assert_eq!(settings.stream_size(None), Ok(StreamSize::Host));
    }

    #[test]
    fn existing_settings_keep_video_size_and_use_automatic_ports() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        assert_eq!(
            Settings::read(dir.path()).unwrap().resolution,
            Resolution::Client
        );
        for (height, size) in [(720, Dimensions::HD), (1080, Dimensions::FULL_HD)] {
            fs::write(
                &path,
                format!(r#"{{"height":{height},"port":47990,"bind":"127.0.0.1"}}"#),
            )
            .unwrap();
            let mut old = Settings::read(dir.path()).unwrap();
            assert_eq!(old.endpoint().unwrap(), "127.0.0.1:0".parse().unwrap());
            assert_eq!(old.resolution, Resolution::Fixed(size));
            assert!(!old.show_debug_info);
            assert!(old.vsync && old.port_mapping && old.prefer_z1);
            assert_eq!(old.video_codec, crate::video_codec::VideoCodec::H264);
            #[cfg(target_os = "macos")]
            assert!(!old.metalfx && old.metalfx_scale == 67 && !old.frame_generation);
            for choice in [
                Resolution::Client,
                Resolution::Host,
                Resolution::Fixed(size),
            ] {
                old.resolution = choice;
                old.write(dir.path()).unwrap();
                assert_eq!(Settings::read(dir.path()).unwrap().resolution, choice);
            }
            let saved: serde_json::Value =
                serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            assert!(saved.get("port").is_none() && saved.get("height").is_none());
        }
    }

    #[test]
    fn old_client_preview_interval_is_separate_from_the_host_policy() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        fs::write(&path, r#"{"preview_minutes":1}"#).unwrap();
        let mut preferences = Settings::read(dir.path()).unwrap();
        assert_eq!(preferences.host_preview_minutes, 5);
        preferences.host_preview_minutes = 11;
        preferences.write(dir.path()).unwrap();
        let saved: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert!(saved.get("preview_minutes").is_none());
        assert_eq!(saved["host_preview_minutes"], 11);
        assert_eq!(Settings::read(dir.path()).unwrap().host_preview_minutes, 11);
    }

    #[test]
    fn bitrate_presets_survive_save_and_reload() {
        let dir = tempfile::tempdir().unwrap();
        let mut settings = Settings::default();
        for value in
            std::iter::once(None).chain(crate::host::BITRATE_PRESETS.iter().copied().map(Some))
        {
            settings.bitrate = value;
            settings.write(dir.path()).unwrap();
            assert_eq!(Settings::read(dir.path()).unwrap().bitrate, value);
        }
    }

    #[test]
    fn preferences_round_trip_and_invalid_update_preserves_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut p = Settings::read(dir.path()).unwrap();
        assert_eq!(p.host_preview_minutes, 5);
        assert!(p.prefer_z1);
        assert!(!p.show_debug_info);
        p.show_debug_info = true;
        p.vsync = false;
        p.prefer_z1 = false;
        p.port_mapping = false;
        p.video_codec = crate::video_codec::VideoCodec::H265;
        #[cfg(target_os = "macos")]
        {
            p.metalfx = true;
            p.frame_generation = true;
            p.metalfx_scale = 50;
        }
        p.host_preview_minutes = 12;
        p.name = "Studio".into();
        p.client_fps = "165".into();
        p.write(dir.path()).unwrap();
        let mut bad = p.clone();
        bad.client_fps = "241".into();
        assert!(bad.write(dir.path()).is_err());
        #[cfg(target_os = "macos")]
        {
            let mut bad = p.clone();
            bad.metalfx_scale = 49;
            assert!(bad.write(dir.path()).is_err());
        }
        assert_eq!(Settings::read(dir.path()).unwrap(), p);
    }
}
