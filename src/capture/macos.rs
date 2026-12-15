//! ScreenCaptureKit or AVFoundation holds the selected source; VideoToolbox delivers each compressed
//! sample on its encoder callback. Only owned Annex B bytes cross to the WebRTC task.
use super::{Config, Frame, Stats};
use crate::{resolution::Dimensions, video_codec::VideoCodec};
use serde::Deserialize;
use std::{
    ffi::{CStr, CString, c_char, c_void},
    fmt,
    ptr::NonNull,
    slice,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, watch};

#[repr(C)]
#[derive(Default)]
struct Counters {
    captured: u64,
    encoded: u64,
    timed: u64,
    encode_us: u64,
}

#[repr(C)]
struct ParameterSet {
    data: *const u8,
    size: usize,
}

unsafe extern "C" {
    fn nuv_capture_sources(devices: bool) -> *mut c_char;
    fn nuv_capture_select(
        display: u32,
        window: u32,
        pid: i32,
        device: bool,
        identity: *const c_char,
        error: *mut *mut c_char,
    ) -> *mut c_void;
    fn nuv_capture_choice_size(choice: *mut c_void, width: *mut u32, height: *mut u32);
    fn nuv_capture_probe_encoder(
        width: u32,
        height: u32,
        fps: u32,
        bitrate: u32,
        hevc: bool,
    ) -> bool;
    fn nuv_capture_thumbnail(
        choice: *mut c_void,
        width: u32,
        height: u32,
        rgb: *mut u8,
        size: usize,
    ) -> bool;
    fn nuv_capture_choice_drop(choice: *mut c_void);
    fn nuv_capture_string_drop(text: *mut c_char);
    fn nuv_capture_start(
        choice: *mut c_void,
        width: u32,
        height: u32,
        fps: u32,
        bitrate: u32,
        hevc: bool,
        ctx: *mut c_void,
        fit: extern "C" fn(*mut c_void, u32, u32, u32, u32, *mut u32, *mut u32) -> bool,
        frame: extern "C" fn(
            *mut c_void,
            *const u8,
            usize,
            *const ParameterSet,
            usize,
            u64,
            u64,
        ) -> bool,
        room: extern "C" fn(*mut c_void) -> usize,
        failure: extern "C" fn(*mut c_void, *const c_char),
        release: extern "C" fn(*mut c_void),
        error: *mut *mut c_char,
    ) -> *mut c_void;
    fn nuv_capture_stop(handle: *mut c_void);
    fn nuv_capture_keyframe(handle: *mut c_void);
    fn nuv_capture_bitrate(handle: *mut c_void, rate: u32);
    fn nuv_capture_geometry(handle: *mut c_void, w: *mut u32, h: *mut u32) -> bool;
    fn nuv_capture_dimensions(handle: *mut c_void, w: *mut u32, h: *mut u32);
    fn nuv_capture_stats(handle: *mut c_void, stats: *mut Counters);
}

fn take_string(ptr: *mut c_char) -> String {
    if ptr.is_null() {
        return "ScreenCaptureKit did not provide any error details.".into();
    }
    let value = unsafe { CStr::from_ptr(ptr) }
        .to_string_lossy()
        .into_owned();
    unsafe { nuv_capture_string_drop(ptr) };
    value
}

#[derive(Debug)]
struct Choice(NonNull<c_void>);
// A selection owns a fixed SCContentFilter or a specific AVFoundation device
// with serialized subscriptions. Worker threads can retain and release the selection.
unsafe impl Send for Choice {}
unsafe impl Sync for Choice {}
impl Drop for Choice {
    fn drop(&mut self) {
        unsafe { nuv_capture_choice_drop(self.0.as_ptr()) }
    }
}

#[derive(Clone, Debug, Deserialize)]
pub struct Source {
    label: String,
    #[serde(default)]
    display: u32,
    #[serde(default)]
    window: u32,
    #[serde(default)]
    pid: i32,
    #[serde(default)]
    device: bool,
    identity: String,
    #[serde(skip)]
    selected: Option<Arc<Choice>>,
}
impl Source {
    pub(crate) fn kind(&self) -> super::SourceKind {
        if self.device {
            super::SourceKind::Device
        } else if self.window == 0 {
            super::SourceKind::Display
        } else {
            super::SourceKind::Window
        }
    }

    #[cfg(feature = "qa")]
    pub(crate) fn synthetic() -> Self {
        Self::synthetic_size(1920, 1080)
    }
    #[cfg(feature = "qa")]
    pub(crate) fn synthetic_size(width: u32, height: u32) -> Self {
        unsafe extern "C" {
            fn nuv_capture_test_choice(width: u32, height: u32) -> *mut c_void;
        }
        let choice =
            NonNull::new(unsafe { nuv_capture_test_choice(width, height) }).expect("QA choice");
        Self {
            label: format!("Generated {width} × {height} pixels"),
            display: 0,
            window: 0,
            pid: 0,
            device: false,
            identity: String::new(),
            selected: Some(Arc::new(Choice(choice))),
        }
    }
    #[cfg(feature = "qa")]
    pub(crate) fn fixture(&self, pid: i32, title: &str) -> bool {
        self.window != 0 && self.pid == pid && self.label.ends_with(&format!(" · {title}"))
    }
    pub fn label(&self) -> &str {
        &self.label
    }
    pub async fn select(mut self) -> Result<Self, String> {
        tokio::task::spawn_blocking(move || {
            let id = CString::new(self.identity.as_str()).map_err(|e| e.to_string())?;
            let mut reason = std::ptr::null_mut();
            let choice = unsafe {
                nuv_capture_select(
                    self.display,
                    self.window,
                    self.pid,
                    self.device,
                    id.as_ptr(),
                    &mut reason,
                )
            };
            self.selected = Some(Arc::new(Choice(
                NonNull::new(choice).ok_or_else(|| take_string(reason))?,
            )));
            Ok(self)
        })
        .await
        .map_err(|e| e.to_string())?
    }
}
pub async fn sources() -> Result<Vec<Source>, String> {
    enumerate(false, false).await
}
pub async fn request_screen_sources() -> Result<Vec<Source>, String> {
    enumerate(false, true).await
}
pub async fn devices() -> Result<Vec<Source>, String> {
    enumerate(true, false).await
}
async fn enumerate(devices: bool, request_screen_access: bool) -> Result<Vec<Source>, String> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Reply {
        Sources { sources: Vec<Source> },
        Error { error: String },
    }
    tokio::task::spawn_blocking(move || {
        if !devices && !core_graphics::access::ScreenCaptureAccess.preflight() {
            if !request_screen_access {
                return Err("Use Refresh sources to request Screen Recording access.".into());
            }
            if !core_graphics::access::ScreenCaptureAccess.request() {
                return Err("Allow Zet in System Settings → Privacy & Security → Screen Recording, then refresh.".into());
            }
        }
        let text = take_string(unsafe { nuv_capture_sources(devices) });
        match serde_json::from_str::<Reply>(&text).map_err(|e| e.to_string())? {
            Reply::Sources { sources } => Ok(sources),
            Reply::Error { error } => Err(error),
        }
    })
    .await
    .map_err(|e| e.to_string())?
}

pub(crate) fn thumbnail(source: &Source) -> Option<image::RgbImage> {
    let choice = source.selected.as_ref()?.0.as_ptr();
    let (mut width, mut height) = (0, 0);
    unsafe { nuv_capture_choice_size(choice, &mut width, &mut height) };
    let (w, h) = crate::preview::fit(width, height)?;
    let mut image = image::RgbImage::new(w, h);
    unsafe { nuv_capture_thumbnail(choice, w, h, image.as_mut_ptr(), image.len()) }.then_some(image)
}

pub(crate) async fn supports_hevc(source: &Source, fps: u16) -> bool {
    let Some(choice) = source.selected.clone() else {
        return false;
    };
    // The client's requested resolution is unknown until the answer. Submit a
    // generated frame of the source's aspect ratio without starting screen/camera capture.
    tokio::task::spawn_blocking(move || {
        let (mut w, mut h) = (0, 0);
        unsafe { nuv_capture_choice_size(choice.0.as_ptr(), &mut w, &mut h) };
        let config = Config {
            codec: VideoCodec::H265,
            limit: Some(Dimensions::HD),
            fps,
            bitrate_bps: 2_000_000,
        };
        config
            .fit(w, h)
            .is_ok_and(|size| probe_encoder(config, size))
    })
    .await
    .unwrap_or(false)
}

fn probe_encoder(config: Config, (w, h): (u32, u32)) -> bool {
    unsafe {
        nuv_capture_probe_encoder(
            w,
            h,
            config.fps.into(),
            config.bitrate_bps,
            config.codec == VideoCodec::H265,
        )
    }
}

fn hardware_size(config: Config, (width, height): (u32, u32)) -> Result<(u32, u32), String> {
    // M4 H.264 accepts 4096 on either axis but rejects 4098 in the first
    // asynchronous output callback. Other encoders may support wider pictures.
    const EDGE: u32 = 4096;
    if width.max(height) <= EDGE || probe_encoder(config, (width, height)) {
        return Ok((width, height));
    }
    Config {
        limit: Some(Dimensions {
            width: EDGE,
            height: EDGE,
        }),
        ..config
    }
    .fit(width, height)
}

struct Sink {
    tx: mpsc::Sender<Frame>,
    failure: watch::Sender<Option<String>>,
    config: Config,
}
extern "C" fn fit_camera(
    ctx: *mut c_void,
    w: u32,
    h: u32,
    pn: u32,
    pd: u32,
    out_w: *mut u32,
    out_h: *mut u32,
) -> bool {
    let config = unsafe { &*ctx.cast::<Sink>() }.config;
    let Ok((w, h)) = config
        .fit_pixels(w, h, pn, pd)
        .and_then(|size| hardware_size(config, size))
    else {
        return false;
    };
    unsafe {
        *out_w = w;
        *out_h = h;
    }
    true
}
extern "C" fn release(ctx: *mut c_void) {
    drop(unsafe { Box::from_raw(ctx.cast::<Sink>()) });
}
extern "C" fn failure(ctx: *mut c_void, msg: *const c_char) {
    let sink = unsafe { &*ctx.cast::<Sink>() };
    sink.failure.send_replace(Some(
        unsafe { CStr::from_ptr(msg) }
            .to_string_lossy()
            .into_owned(),
    ));
}
// Both VT codecs deliver four-byte NAL lengths. Copy each NAL once,
// including all out-of-band parameter sets attached to a sync frame.
fn annex_b<'a>(payload: &[u8], sets: impl Iterator<Item = &'a [u8]> + Clone) -> Option<Vec<u8>> {
    const START: &[u8] = &[0, 0, 0, 1];
    let set_bytes = sets
        .clone()
        .map(|nal| START.len() + nal.len())
        .sum::<usize>();
    let mut result = Vec::with_capacity(payload.len() + set_bytes);
    for nal in sets {
        result.extend_from_slice(START);
        result.extend_from_slice(nal);
    }
    let mut rest = payload;
    while !rest.is_empty() {
        let (n, body) = rest.split_first_chunk::<4>()?;
        let size = u32::from_be_bytes(*n) as usize;
        if size == 0 {
            return None;
        }
        let (nal, next) = body.split_at_checked(size)?;
        result.extend_from_slice(START);
        result.extend_from_slice(nal);
        rest = next;
    }
    Some(result)
}
extern "C" fn frame(
    ctx: *mut c_void,
    p: *const u8,
    n: usize,
    sets: *const ParameterSet,
    count: usize,
    capture_age_us: u64,
    encoded_age_us: u64,
) -> bool {
    let now = Instant::now();
    let sink = unsafe { &*ctx.cast::<Sink>() };
    let Ok(slot) = sink.tx.try_reserve() else {
        return false;
    };
    if p.is_null() || n == 0 {
        return false;
    }
    // The native callback holds the format description and set array until return.
    let sets = unsafe { slice::from_raw_parts(sets, count) }
        .iter()
        .filter(|set| set.size != 0)
        .map(|set| unsafe { slice::from_raw_parts(set.data, set.size) });
    let Some(bytes) = annex_b(unsafe { slice::from_raw_parts(p, n) }, sets) else {
        return false;
    };
    slot.send(Frame {
        annex_b: bytes,
        end_of_picture: true,
        captured_at: now
            .checked_sub(Duration::from_micros(capture_age_us))
            .unwrap_or(now),
        encoded_at: now.checked_sub(Duration::from_micros(encoded_age_us)),
    });
    true
}
// Encoded frames are the only senders, so a free slot stays free until the encoder fills it.
extern "C" fn room(ctx: *mut c_void) -> usize {
    unsafe { &*ctx.cast::<Sink>() }.tx.capacity()
}
pub struct Stream {
    codec: VideoCodec,
    handle: NonNull<c_void>,
    rx: mpsc::Receiver<Frame>,
    failure: watch::Receiver<Option<String>>,
}
impl fmt::Debug for Stream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("VideoToolbox stream")
    }
}
// Native capture owns its serial queue, uses atomics for counters and takes
// references for queued control operations. Only one task receives samples.
unsafe impl Send for Stream {}
unsafe impl Sync for Stream {}
impl Stream {
    pub async fn start(source: Source, config: Config) -> Result<Self, String> {
        config.check()?;
        let choice = source
            .selected
            .ok_or("Choose a source on the host first.")?;
        tokio::task::spawn_blocking(move || {
            let (mut width, mut height) = (0, 0);
            unsafe { nuv_capture_choice_size(choice.0.as_ptr(), &mut width, &mut height) };
            let (width, height) = if source.device {
                config
                    .limit
                    .map_or((width, height), |size| (size.width, size.height))
            } else {
                hardware_size(config, config.fit(width, height)?)?
            };
            let (tx, rx) = mpsc::channel(2);
            let (errors, failure_rx) = watch::channel(None);
            let sink = Box::into_raw(Box::new(Sink {
                tx,
                failure: errors,
                config,
            }))
            .cast();
            let mut reason = std::ptr::null_mut();
            let handle = unsafe {
                nuv_capture_start(
                    choice.0.as_ptr(),
                    width,
                    height,
                    config.fps.into(),
                    config.bitrate_bps,
                    config.codec == VideoCodec::H265,
                    sink,
                    fit_camera,
                    frame,
                    room,
                    failure,
                    release,
                    &mut reason,
                )
            };
            Ok(Self {
                codec: config.codec,
                handle: NonNull::new(handle).ok_or_else(|| take_string(reason))?,
                rx,
                failure: failure_rx,
            })
        })
        .await
        .map_err(|e| e.to_string())?
    }
    pub async fn next_frame(&mut self) -> Result<Frame, String> {
        tokio::select! {biased;
            reason=self.failure.wait_for(Option::is_some)=>Err(reason.ok().and_then(|v|v.clone()).unwrap_or_else(||"Capture stopped.".into())),
            sample=self.rx.recv()=>sample.ok_or_else(||"Capture stopped.".into()),
        }
    }
    pub fn request_keyframe(&self) {
        unsafe { nuv_capture_keyframe(self.handle.as_ptr()) }
    }
    pub fn set_bitrate(&self, bps: u32) {
        unsafe { nuv_capture_bitrate(self.handle.as_ptr(), bps) }
    }
    pub fn control_geometry(&self) -> Option<(u32, u32)> {
        let (mut w, mut h) = (0, 0);
        unsafe { nuv_capture_geometry(self.handle.as_ptr(), &mut w, &mut h) }.then_some((w, h))
    }
    pub fn dimensions(&self) -> (u32, u32) {
        let (mut w, mut h) = (0, 0);
        unsafe { nuv_capture_dimensions(self.handle.as_ptr(), &mut w, &mut h) };
        (w, h)
    }
    pub fn codec(&self) -> VideoCodec {
        self.codec
    }
    pub fn encoder(&self) -> &str {
        match self.codec {
            VideoCodec::H264 => "VideoToolbox H.264",
            VideoCodec::H265 => "VideoToolbox H.265",
        }
    }
    pub fn stats(&self) -> Stats {
        let mut s = Counters::default();
        unsafe { nuv_capture_stats(self.handle.as_ptr(), &mut s) };
        Stats {
            captured_frames: s.captured,
            encoded_frames: s.encoded,
            timed_frames: s.timed,
            capture_to_encoded_us: s.encode_us,
            ..Stats::default()
        }
    }
}
impl Drop for Stream {
    fn drop(&mut self) {
        unsafe { nuv_capture_stop(self.handle.as_ptr()) }
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "qa")]
    #[test]
    #[ignore = "uses the Metal compositor with generated display surfaces"]
    fn entire_desktop_composites_mixed_density_displays_and_gaps_in_quartz_coordinates() {
        unsafe extern "C" {
            fn ZetTestDesktopComposite() -> bool;
        }
        assert!(unsafe { ZetTestDesktopComposite() });
    }

    #[cfg(feature = "qa")]
    #[tokio::test]
    #[ignore = "requires Screen Recording permission and an active macOS display"]
    async fn selected_entire_desktop_previews_and_encodes_the_live_surface() {
        let source = sources()
            .await
            .unwrap()
            .into_iter()
            .find(|s| s.identity == "entire-screen")
            .expect("ScreenCaptureKit needs an unlocked desktop with at least one display");
        assert_eq!(source.kind(), super::super::SourceKind::Display);
        let source = source.select().await.unwrap();
        let preview = thumbnail(&source).unwrap();
        assert!(preview.width() > 0 && preview.height() > 0);
        let mut stream = Stream::start(
            source,
            Config {
                codec: VideoCodec::H264,
                limit: Some(Dimensions::HD),
                fps: 30,
                bitrate_bps: 4_000_000,
            },
        )
        .await
        .unwrap();
        let frame = tokio::time::timeout(Duration::from_secs(5), stream.next_frame())
            .await
            .unwrap()
            .unwrap();
        assert!(frame.annex_b.starts_with(&[0, 0, 0, 1]));
        let (w, h) = stream.dimensions();
        assert!(w <= Dimensions::HD.width && h <= Dimensions::HD.height);
    }

    #[cfg(feature = "qa")]
    #[tokio::test]
    #[ignore = "uses the macOS hardware H.264 encoder with generated screen buffers"]
    async fn ultrawide_and_portrait_sources_produce_frames_on_the_current_hardware() {
        for (native, fallback, fps) in [
            ((5120, 1440), (4096, 1152), 30),
            ((1440, 5120), (1152, 4096), 30),
            ((32, 18), (32, 18), 240),
        ] {
            let config = Config {
                codec: VideoCodec::H264,
                limit: None,
                fps,
                bitrate_bps: 8_000_000,
            };
            let source = Source::synthetic_size(native.0, native.1);
            let mut stream = Stream::start(source, config).await.unwrap();
            let frame = tokio::time::timeout(Duration::from_secs(5), stream.next_frame())
                .await
                .unwrap()
                .unwrap();
            assert!(frame.annex_b.starts_with(&[0, 0, 0, 1]));
            assert!(stream.dimensions() == native || stream.dimensions() == fallback);
        }
    }

    #[cfg(feature = "qa")]
    #[test]
    fn fixed_rate_camera_preserves_fractional_frame_cadence() {
        unsafe extern "C" {
            fn nuv_capture_test_camera_rate(source: u32, target: u32) -> u32;
        }
        for (source, target) in [
            (60, 50),
            (50, 30),
            (120, 90),
            (240, 144),
            (60, 30),
            (30, 60),
        ] {
            let count = unsafe { nuv_capture_test_camera_rate(source, target) };
            assert_eq!(count, source.min(target), "{source} Hz at {target} FPS");
        }
    }

    #[cfg(feature = "qa")]
    #[tokio::test]
    #[ignore = "uses the macOS hardware H.264 encoder with generated camera buffers"]
    async fn camera_preview_during_video_uses_the_selected_source_without_granting_input() {
        unsafe extern "C" {
            fn nuv_capture_test_camera() -> *mut c_void;
        }
        let choice = NonNull::new(unsafe { nuv_capture_test_camera() }).unwrap();
        let camera = Source {
            label: "Test capture card".into(),
            display: 0,
            window: 0,
            pid: 0,
            device: true,
            identity: "fixture".into(),
            selected: Some(Arc::new(Choice(choice))),
        };
        assert_eq!(camera.kind(), super::super::SourceKind::Device);
        // The fixture advertises 1280×720 but actually delivers 640×360.
        for (limit, expected) in [
            (None, (640, 360)),
            (
                Some(crate::resolution::Dimensions {
                    width: 321,
                    height: 555,
                }),
                (320, 180),
            ),
        ] {
            let mut live = Stream::start(
                camera.clone(),
                Config {
                    codec: VideoCodec::H264,
                    limit,
                    fps: 30,
                    bitrate_bps: 2_000_000,
                },
            )
            .await
            .unwrap();
            for _ in 0..2 {
                let frame = tokio::time::timeout(Duration::from_secs(5), live.next_frame())
                    .await
                    .unwrap()
                    .unwrap();
                assert!(frame.annex_b.starts_with(&[0, 0, 0, 1]));
                assert_eq!(live.dimensions(), expected);
                assert_eq!(live.control_geometry(), None);
                let image = thumbnail(&camera).unwrap();
                assert_eq!(image.dimensions(), (256, 144));
                let [r, g, b] = image.get_pixel(128, 72).0;
                assert!(r < 50 && (65..90).contains(&g) && b > 170);
            }
        }
        assert!(thumbnail(&camera).is_some());
    }

    #[cfg(feature = "qa")]
    #[tokio::test]
    #[ignore = "requires a hardware H.264 encoder; uses generated pixels"]
    async fn full_output_queue_stops_encoding_until_the_consumer_resumes() {
        unsafe extern "C" {
            fn nuv_capture_test_pause(handle: *mut c_void);
        }
        let config = Config {
            codec: VideoCodec::H264,
            limit: None,
            fps: 60,
            bitrate_bps: 4_000_000,
        };
        let mut stream = Stream::start(Source::synthetic_size(640, 360), config)
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let stats = stream.stats();
                if stats.captured_frames >= 20 && stats.encoded_frames >= 2 {
                    assert_eq!(stats.encoded_frames, 2);
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            // No new capture can rescue the last update or supply the requested IDR.
            unsafe { nuv_capture_test_pause(stream.handle.as_ptr()) };
            let captured = stream.stats().captured_frames;
            for _ in 0..3 {
                stream.next_frame().await.unwrap();
            }
            stream.request_keyframe();
            let key = stream.next_frame().await.unwrap();
            assert!(
                key.annex_b
                    .windows(5)
                    .any(|nal| { nal.starts_with(&[0, 0, 0, 1]) && nal[4] & 0x1f == 5 })
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
            let stats = stream.stats();
            assert_eq!(stats.captured_frames, captured);
            assert_eq!(stats.encoded_frames, 4, "an idle desktop must stay idle");
        })
        .await
        .expect("an idle desktop must recover its last update and answer a keyframe request");
    }

    #[cfg(feature = "qa")]
    #[tokio::test]
    #[ignore = "requires a hardware HEVC encoder; uses generated pixels"]
    async fn hardware_hevc_emits_parameter_sets_on_start_and_requested_keyframes() {
        let source = Source::synthetic_size(640, 360);
        assert!(supports_hevc(&source, 60).await);
        let config = Config {
            codec: VideoCodec::H265,
            limit: None,
            fps: 60,
            bitrate_bps: 4_000_000,
        };
        let mut stream = Stream::start(source, config).await.unwrap();
        assert_eq!(stream.codec(), VideoCodec::H265);
        assert_eq!(stream.dimensions(), (640, 360));
        tokio::time::timeout(Duration::from_secs(2), async {
            for initial in [true, false] {
                if !initial {
                    stream.request_keyframe();
                }
                loop {
                    let frame = stream.next_frame().await.unwrap();
                    let types: Vec<_> = frame
                        .annex_b
                        .windows(5)
                        .filter(|nal| nal.starts_with(&[0, 0, 0, 1]))
                        .map(|nal| (nal[4] >> 1) & 0x3f)
                        .collect();
                    if types.iter().any(|t| matches!(t, 16..=21)) {
                        for required in [32, 33, 34] {
                            assert!(
                                types.contains(&required),
                                "missing parameter set {required}: {types:?}"
                            );
                        }
                        break;
                    }
                    assert!(
                        !initial,
                        "the first picture must be independently decodable"
                    );
                }
                if initial {
                    stream.set_bitrate(2_000_000);
                    stream.next_frame().await.unwrap();
                }
            }
        })
        .await
        .expect("no HEVC keyframe from VideoToolbox");
    }

    #[test]
    fn hardware_samples_include_exact_parameter_sets_and_nal_bytes() {
        assert_eq!(
            annex_b(
                &[0, 0, 0, 3, 0x65, 0, 0],
                [&[0x67, 1][..], &[0x68]].into_iter()
            )
            .unwrap(),
            [
                0, 0, 0, 1, 0x67, 1, 0, 0, 0, 1, 0x68, 0, 0, 0, 1, 0x65, 0, 0
            ]
        );
        assert!(annex_b(&[0, 0, 0, 3, 1], std::iter::empty()).is_none());
    }
}
