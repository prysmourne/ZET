#[cfg(all(windows, feature = "qa"))]
use super::slices::Slices;
use super::{
    Config, Frame, Source, Stats,
    runtime::{Api, Obj, Object},
};
use crate::{resolution::Dimensions, video_codec::VideoCodec};
use std::{
    ffi::{CStr, CString},
    ptr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, oneshot};

#[path = "gst_timing.rs"]
mod timing;

pub(super) struct Input {
    pub description: String,
    pub geometry: Option<(u32, u32)>,
    #[cfg(windows)]
    pub device: Option<CString>,
    #[cfg(target_os = "linux")]
    pub drawable: Option<Arc<super::platform::Drawable>>,
    #[cfg(target_os = "linux")]
    pub device: Option<Arc<super::platform::DeviceSelection>>,
    #[cfg(target_os = "linux")]
    pub _fd: Option<std::os::fd::OwnedFd>,
}

/// Most camera drivers give a single pipeline exclusive use. Display/window
/// inputs never acquire this gate. Hold it across encoder retries and teardown.
#[derive(Debug, Default)]
pub(super) struct DeviceGate(tokio::sync::Mutex<()>);

impl DeviceGate {
    fn stream(&self) -> Result<tokio::sync::MutexGuard<'_, ()>, String> {
        if let Ok(guard) = self.0.try_lock() {
            return Ok(guard);
        }
        // A one-shot preview can already be in flight when the viewer connects.
        tokio::runtime::Handle::current().block_on(async {
            tokio::time::timeout(Duration::from_secs(5), self.0.lock())
                .await
                .map_err(|_| "The selected video device is busy; try connecting again.".into())
        })
    }
}

pub(super) fn device_caps(fps: u16, limit: Option<Dimensions>) -> String {
    // Try a native camera mode at the requested size/rate before asking the
    // downstream scaler and videorate to fit available hardware modes.
    let mut caps = String::new();
    if let Some(size) = limit.filter(|s| s.width <= i32::MAX as u32 && s.height <= i32::MAX as u32)
    {
        let size = format!("width={},height={}", size.width, size.height);
        let exact = format!("{size},framerate={fps}/1");
        caps.push_str(&format!(
            "video/x-raw,{exact};image/jpeg,{exact};video/x-raw,{size};image/jpeg,{size};"
        ));
    }
    format!(
        "{caps}video/x-raw,framerate={fps}/1;image/jpeg,framerate={fps}/1;video/x-raw;image/jpeg"
    )
}

struct State {
    stop: AtomicBool,
    live: AtomicBool,
    keyframe: AtomicBool,
    bitrate: AtomicU32,
    stats: Mutex<Stats>,
}

impl State {
    fn new(bitrate: u32) -> Self {
        Self {
            stop: AtomicBool::new(false),
            live: AtomicBool::new(false),
            keyframe: AtomicBool::new(false),
            bitrate: AtomicU32::new(bitrate),
            stats: Mutex::default(),
        }
    }
}

struct Stop(Arc<State>);
impl Drop for Stop {
    fn drop(&mut self) {
        self.0.stop.store(true, Ordering::Release);
    }
}

pub struct Stream {
    life: Stop,
    started: Started,
    codec: VideoCodec,
    frames: mpsc::Receiver<Result<Frame, String>>,
}

impl Stream {
    pub async fn start(source: Source, config: Config) -> Result<Self, String> {
        config.check()?;
        let state = Arc::new(State::new(config.bitrate_bps));
        let life = Stop(state.clone());
        let (ready, started) = oneshot::channel();
        let (tx, frames) = mpsc::channel(1);
        tokio::task::spawn_blocking(move || {
            let mut ready = Some(ready);
            let result = produce(source, config, &state, &mut ready, &tx);
            state.live.store(false, Ordering::Release);
            if let Err(error) = result {
                if let Some(r) = ready {
                    let _ = r.send(Err(error));
                } else {
                    let _ = tx.blocking_send(Err(error));
                }
            }
        });
        let started = started
            .await
            .map_err(|_| "Capture stopped before the first frame.".to_string())??;
        Ok(Self {
            life,
            started,
            codec: config.codec,
            frames,
        })
    }

    pub async fn next_frame(&mut self) -> Result<Frame, String> {
        self.frames
            .recv()
            .await
            .ok_or("The selected source stopped streaming.")?
    }

    pub fn request_keyframe(&self) {
        self.life.0.keyframe.store(true, Ordering::Release);
    }
    pub fn set_bitrate(&self, bps: u32) {
        if bps != 0 {
            self.life.0.bitrate.store(bps, Ordering::Release);
        }
    }
    pub fn codec(&self) -> VideoCodec {
        self.codec
    }
    pub fn encoder(&self) -> &str {
        self.started.encoder
    }
    pub fn dimensions(&self) -> (u32, u32) {
        self.started.size
    }
    #[cfg(windows)]
    pub(crate) fn capture_description(&self) -> serde_json::Value {
        self.started.source.capture_description()
    }
    #[cfg(windows)]
    pub(crate) fn adapter_description(&self) -> &serde_json::Value {
        &self.started.adapters
    }
    #[cfg(windows)]
    pub(crate) fn capture_backend(&self) -> Option<super::WindowsCaptureApi> {
        self.started.capture.as_ref().map(WindowsCapture::backend)
    }
    pub fn control_geometry(&self) -> Option<(u32, u32)> {
        if self.life.0.live.load(Ordering::Acquire) {
            self.started.source.control_geometry()
        } else {
            None
        }
    }
    pub fn stats(&self) -> Stats {
        let mut s = *self.life.0.stats.lock().unwrap();
        {
            let timing = self.started.timing.lock().unwrap();
            s.captured_frames = timing.captured;
            s.pipeline = Some(timing.totals);
        }
        #[cfg(windows)]
        match &self.started.capture {
            Some(WindowsCapture::Dxgi(source)) => {
                if let Some((counts, event_active)) = source.api.dxgi_stats(source.raw()) {
                    s.dxgi = Some((Instant::now(), counts));
                    s.dxgi_event_active = event_active;
                }
            }
            Some(WindowsCapture::Wgc(source)) => {
                s.wgc = source
                    .api
                    .wgc_stats(source.raw())
                    .map(|v| (Instant::now(), v));
            }
            _ => {}
        }
        s
    }
}

#[cfg(windows)]
enum WindowsCapture {
    Dxgi(Object),
    Wgc(Object),
    MediaFoundation,
}
// GstObject reference counting is thread-safe. These strong references keep
// the source alive during teardown; cross-thread reads use its published counters.
#[cfg(windows)]
unsafe impl Send for WindowsCapture {}
#[cfg(windows)]
unsafe impl Sync for WindowsCapture {}

#[cfg(windows)]
impl WindowsCapture {
    fn after_first_frame(source: Object, camera: bool) -> Option<Self> {
        if camera {
            return Some(Self::MediaFoundation);
        }
        // A live boxed snapshot identifies the backend that delivered the
        // frame. The capture-api setting alone may describe an attempted API.
        let api = source.api;
        if api.capture_stats_active(source.raw(), c"dxgi-capture-stats") {
            return Some(Self::Dxgi(source));
        }
        if api.capture_stats_active(source.raw(), c"wgc-capture-stats") {
            return Some(Self::Wgc(source));
        }
        None
    }

    fn backend(&self) -> super::WindowsCaptureApi {
        use super::WindowsCaptureApi;
        match self {
            Self::Dxgi(_) => WindowsCaptureApi::Dxgi,
            Self::Wgc(_) => WindowsCaptureApi::Wgc,
            Self::MediaFoundation => WindowsCaptureApi::MediaFoundation,
        }
    }
}

struct Started {
    source: Source,
    encoder: &'static str,
    size: (u32, u32),
    timing: timing::Shared,
    #[cfg(windows)]
    adapters: serde_json::Value,
    #[cfg(windows)]
    capture: Option<WindowsCapture>,
}

type Ready = oneshot::Sender<Result<Started, String>>;

fn produce(
    source: Source,
    config: Config,
    state: &Arc<State>,
    ready: &mut Option<Ready>,
    tx: &mpsc::Sender<Result<Frame, String>>,
) -> Result<(), String> {
    #[cfg(windows)]
    let source = source.bind_for_capture()?;
    let _device = source.device_gate().map(DeviceGate::stream).transpose()?;
    let api = Api::get()?;
    let mut failures = Vec::new();
    let standard = encoders(config.codec).iter().copied();
    #[cfg(all(windows, feature = "qa"))]
    let standard = Some("zetnvenc")
        .filter(|_| {
            std::env::var("ZET_QA_NVENC_SLICES").as_deref() == Ok("1")
                && source.kind() == super::SourceKind::Display
        })
        .into_iter()
        .chain(standard);
    for encoder in standard {
        if state.stop.load(Ordering::Acquire) {
            return Ok(());
        }
        if !has_encoder(api, encoder) {
            continue;
        }
        let input = source.input(config.fps, config.limit)?;
        match Pipeline::new(api, input, config, encoder).and_then(|mut p| {
            let Some(first) = p.first_frame(state)? else {
                return Ok(());
            };
            #[cfg(windows)]
            source.check_capture_selection()?;
            #[cfg(windows)]
            let source_element = p.pipeline.named(c"source")?;
            #[cfg(windows)]
            let adapters = api.capture_adapter_info(source_element.raw(), p.encoder.raw(), encoder);
            #[cfg(windows)]
            let capture =
                WindowsCapture::after_first_frame(source_element, p.input.device.is_some());
            #[cfg(windows)]
            match &capture {
                Some(WindowsCapture::Dxgi(screen))
                    if api.has_property(screen.raw(), c"dxgi-refresh") =>
                {
                    p.dxgi_refresh = Some(p.pipeline.named(c"source")?);
                }
                Some(WindowsCapture::Wgc(screen)) => {
                    state.stats.lock().unwrap().wgc_high_rate_active =
                        api.wgc_high_rate_active(screen.raw());
                }
                _ => {}
            }
            state.live.store(true, Ordering::Release);
            if ready
                .take()
                .unwrap()
                .send(Ok(Started {
                    source: source.clone(),
                    encoder,
                    size: first.size,
                    timing: p.timing.clone(),
                    #[cfg(windows)]
                    adapters,
                    #[cfg(windows)]
                    capture,
                }))
                .is_err()
            {
                return Ok(());
            }
            p.stream(first, encoder, config.bitrate_bps, state, tx, &source)
        }) {
            Ok(()) => return Ok(()),
            Err(e) if ready.is_none() => return Err(e),
            Err(e) => failures.push(format!("{encoder}: {e}")),
        }
    }
    if failures.is_empty() {
        return Err(format!(
            "GStreamer could not find an encoder for {}. Check the plugins for your GPU.",
            config.codec.label()
        ));
    }
    Err(format!(
        "Could not start {} capture. {}",
        config.codec.label(),
        failures.join(" · ")
    ))
}

fn encoders(codec: VideoCodec) -> &'static [&'static str] {
    #[cfg(windows)]
    match codec {
        VideoCodec::H264 => &[
            "nvd3d11h264enc",
            "qsvh264enc",
            "amfh264enc",
            "mfh264enc",
            "openh264enc",
        ],
        VideoCodec::H265 => &["nvd3d11h265enc", "qsvh265enc", "amfh265enc", "mfh265enc"],
    }
    #[cfg(target_os = "linux")]
    match codec {
        VideoCodec::H264 => &["vah264enc", "nvh264enc", "x264enc", "openh264enc"],
        VideoCodec::H265 => &["vah265enc", "nvh265enc", "x265enc"],
    }
}

fn has_encoder(api: &'static Api, encoder: &str) -> bool {
    let name = CString::new(encoder).unwrap();
    Object::new(api, unsafe {
        (api.gst_element_factory_find)(name.as_ptr())
    })
    .is_some()
}

pub(crate) async fn supports_hevc(source: &Source, fps: u16) -> bool {
    let device = source.kind() == super::SourceKind::Device;
    tokio::task::spawn_blocking(move || probe_hevc(device, fps))
        .await
        .unwrap_or(false)
}

fn probe_hevc(device: bool, fps: u16) -> bool {
    let Ok(api) = Api::get() else { return false };
    let config = Config {
        codec: VideoCodec::H265,
        limit: None,
        fps,
        bitrate_bps: 2_000_000,
    };
    // A cached registry entry can outlive a working driver. Exercise the encoder
    // and parser with one generated BGRx frame, leaving the selected source idle.
    let (width, height) = (320, 192);
    let bytes = width * height * 4;
    let raw = format!(
        "fakesrc num-buffers=1 sizetype=fixed sizemax={bytes} filltype=zero format=time is-live=true do-timestamp=true ! video/x-raw,format=BGRx,width={width},height={height},framerate={fps}/1,pixel-aspect-ratio=1/1,interlace-mode=progressive"
    );
    #[cfg(windows)]
    let raw = if device {
        raw
    } else {
        format!("{raw} ! d3d11upload ! video/x-raw(memory:D3D11Memory)")
    };
    encoders(config.codec).iter().any(|encoder| {
        if !has_encoder(api, encoder) {
            return false;
        }
        let Ok(pipeline) = Object::parse(api, pipeline(&raw, device, config, encoder)) else {
            return false;
        };
        let Ok(out) = pipeline.named(c"out") else {
            return false;
        };
        if let Ok(enc) = pipeline.named(c"enc") {
            configure(encoder, &enc, config);
        }
        let started = unsafe { (api.gst_element_set_state)(pipeline.raw(), 4) != 0 };
        let sample = if started {
            unsafe { (api.gst_app_sink_try_pull_sample)(out.raw(), 3_000_000_000) }
        } else {
            ptr::null_mut()
        };
        if !sample.is_null() {
            unsafe { (api.gst_mini_object_unref)(sample) };
        }
        unsafe { (api.gst_element_set_state)(pipeline.raw(), 1) };
        !sample.is_null()
    })
}

fn bitrate_value(encoder: &str, bps: u32) -> u32 {
    // NVENC and Media Foundation multiply this property by 1024 internally.
    // VA, QSV, AMF, x264 and x265 use decimal kbit/s. Round down to the encoder's precision.
    let unit = match encoder {
        "nvd3d11h264enc" | "nvh264enc" | "mfh264enc" | "nvd3d11h265enc" | "nvh265enc"
        | "mfh265enc" => 1024,
        "vah264enc" | "x264enc" | "vah265enc" | "x265enc" | "qsvh264enc" | "qsvh265enc"
        | "amfh264enc" | "amfh265enc" => 1000,
        "openh264enc" | "zetnvenc" => 1,
        _ => unreachable!(),
    };
    (bps / unit).max(1)
}

/// Periodic IDR interval. Receivers request other keyframes on demand.
const KEYFRAME_SECONDS: u32 = 30;

fn gop(encoder: &str, fps: u16) -> u32 {
    let gop = u32::from(fps) * KEYFRAME_SECONDS;
    match encoder {
        // VA caps key-int-max at 1024 and AMF documents an IDR period of up to 1000.
        "vah264enc" | "vah265enc" => gop.min(1024),
        "amfh264enc" | "amfh265enc" => gop.min(1000),
        _ => gop,
    }
}

/// Rate-control buffer of two frames, at least 20 ms.
fn vbv_ms(fps: u16) -> u32 {
    (2000 / u32::from(fps)).max(20)
}

fn pipeline(source: &str, _device: bool, config: Config, encoder: &str) -> String {
    let kb = bitrate_value(encoder, config.bitrate_bps);
    let gop = gop(encoder, config.fps);
    let enc = match encoder {
        #[cfg(all(windows, feature = "qa"))]
        "zetnvenc" => format!(
            "zetnvenc name=enc hevc={} fps={} bitrate={kb}",
            config.codec == VideoCodec::H265,
            config.fps,
        ),
        // NVENC defaults to zero B-frames. Older GPUs that cannot generate
        // them do not expose a bframes property at all. NVENC keeps its VBV
        // default: a new vbv-buffer-size restarts the session, a bitrate does not.
        "nvd3d11h264enc" | "nvd3d11h265enc" => format!(
            "{encoder} name=enc preset=p1 tune=ultra-low-latency rc-mode=cbr zerolatency=true gop-size={gop} bitrate={kb}"
        ),
        "qsvh264enc" | "qsvh265enc" => format!(
            "{encoder} name=enc target-usage=7 low-latency=true b-frames=0 rate-control=cbr gop-size={gop} bitrate={kb}"
        ),
        // AMF defaults to zero B-frames and exposes b-frames only on capable GPUs.
        "amfh264enc" | "amfh265enc" => format!(
            "{encoder} name=enc usage=ultra-low-latency rate-control=cbr gop-size={gop} bitrate={kb}"
        ),
        "mfh264enc" | "mfh265enc" => format!("{encoder} name=enc bitrate={kb}"),
        "vah264enc" | "vah265enc" => {
            format!("{encoder} name=enc b-frames=0 key-int-max={gop} bitrate={kb}")
        }
        // low-latency-hp exists in both the legacy and the CUDA NVENC elements.
        "nvh264enc" | "nvh265enc" => format!(
            "{encoder} name=enc preset=low-latency-hp zerolatency=true rc-mode=cbr gop-size={gop} bitrate={kb}"
        ),
        // option-string is fixed while playing. A VBV sized for the first
        // bitrate would cap later increases, so x265 has none.
        "x265enc" => format!(
            "{encoder} name=enc tune=zerolatency speed-preset=ultrafast option-string=open-gop=0 key-int-max={gop} bitrate={kb}"
        ),
        // x264enc sizes the VBV in milliseconds and rescales it on bitrate changes.
        "x264enc" => format!(
            "{encoder} name=enc tune=zerolatency speed-preset=ultrafast bframes=0 key-int-max={gop} vbv-buf-capacity={} bitrate={kb}",
            vbv_ms(config.fps)
        ),
        // The OpenH264 default is a single slice, which limits a whole frame
        // to one worker even when the library detects multiple CPUs.
        "openh264enc" => format!(
            "{encoder} name=enc rate-control=bitrate complexity=low slice-mode=auto gop-size={gop} bitrate={kb}"
        ),
        _ => unreachable!(),
    };
    #[cfg(windows)]
    let conversion = {
        let d3d = "d3d11convert ! video/x-raw(memory:D3D11Memory),format=NV12,pixel-aspect-ratio=1/1 ! capsfilter name=bounds";
        // Some Media Foundation transforms accept only system-memory NV12.
        // d3d11download passes textures through when their input supports D3D11.
        let transfer = if matches!(encoder, "mfh264enc" | "mfh265enc") {
            " ! d3d11download"
        } else {
            ""
        };
        if _device {
            let rate = format!("videorate drop-only=true max-rate={}", config.fps);
            if encoder == "openh264enc" {
                format!(
                    "{rate} ! videoconvertscale n-threads=0 ! video/x-raw,format=I420,pixel-aspect-ratio=1/1 ! capsfilter name=bounds"
                )
            } else {
                format!("{rate} ! videoconvert n-threads=0 ! d3d11upload ! {d3d}{transfer}")
            }
        } else if encoder == "openh264enc" {
            format!("{d3d} ! d3d11download ! videoconvert n-threads=0 ! video/x-raw,format=I420")
        } else {
            format!("{d3d}{transfer}")
        }
    };
    #[cfg(target_os = "linux")]
    let conversion = {
        let format = if matches!(encoder, "openh264enc" | "x264enc" | "x265enc") {
            "I420"
        } else {
            "NV12"
        };
        // n-threads=0 uses every CPU for the system-memory conversion.
        format!(
            "videorate drop-only=true max-rate={} ! videoconvertscale n-threads=0 ! video/x-raw,format={format},pixel-aspect-ratio=1/1 ! capsfilter name=bounds",
            config.fps
        )
    };
    // The QA plugin emits byte-stream NAL groups. A parser with alignment=au
    // would undo subframe readback by waiting for the end of the picture.
    #[cfg(all(windows, feature = "qa"))]
    if encoder == "zetnvenc" {
        return format!(
            "{source} ! queue name=captured max-size-buffers=1 max-size-bytes=0 max-size-time=0 leaky=downstream ! {conversion} ! {enc} ! appsink name=out sync=false max-buffers=4 wait-on-eos=false"
        );
    }
    // Drop only raw frames before encoding. Dropping a compressed delta
    // picture here would poison the decoder's reference chain.
    let (codec, profile) = match config.codec {
        VideoCodec::H264 => ("h264", "constrained-baseline"),
        VideoCodec::H265 => ("h265", "main"),
    };
    format!(
        "{source} ! queue name=captured max-size-buffers=1 max-size-bytes=0 max-size-time=0 leaky=downstream ! {conversion} ! {enc} ! video/x-{codec},profile={profile} ! {codec}parse config-interval=-1 ! video/x-{codec},stream-format=byte-stream,alignment=au ! appsink name=out sync=false max-buffers=1 wait-on-eos=false"
    )
}

// gst_util_set_object_arg skips a property the element does not have.
fn set_arg(enc: &Object, name: &CStr, value: &str) {
    let value = CString::new(value).unwrap();
    unsafe { (enc.api.gst_util_set_object_arg)(enc.raw(), name.as_ptr(), value.as_ptr()) };
}

fn configure(encoder: &str, enc: &Object, config: Config) {
    if matches!(encoder, "mfh264enc" | "mfh265enc") {
        // Media Foundation exposes optional properties per transform, including
        // low-delay CBR and no reordering.
        set_arg(enc, c"rc-mode", "cbr");
        set_arg(enc, c"low-latency", "true");
        set_arg(enc, c"gop-size", &gop(encoder, config.fps).to_string());
        if encoder == "mfh265enc" {
            set_arg(enc, c"bframes", "0");
        }
    }
    set_buffer(encoder, enc, config.bitrate_bps, config.fps);
}

/// Buffers sized in bits follow the bitrate. Each element already restarts
/// its rate control when the bitrate changes.
fn set_buffer(encoder: &str, enc: &Object, bps: u32, fps: u16) {
    let (name, size) = match encoder {
        "mfh264enc" | "mfh265enc" => (
            c"vbv-buffer-size", // bytes
            u64::from(bps) * u64::from(vbv_ms(fps)) / 8000,
        ),
        // VA replaces a CPB under half a second of data with two seconds.
        "vah264enc" | "vah265enc" => (
            c"cpb-size", // kbit
            u64::from(bitrate_value(encoder, bps).div_ceil(2)),
        ),
        _ => return,
    };
    set_arg(enc, name, &size.to_string());
}

/// PipeWire reports logical coordinates and capture devices may change mode when opened.
/// Fit the actual raw CAPS before the first buffer reaches the scaler. This event-only
/// probe also observes resized Windows windows without copying a frame to the CPU.
fn configure_stream_size(pipeline: &Object, config: Config) -> Result<(), String> {
    struct Negotiation {
        config: Config,
        filter: Object,
        previous: AtomicU64,
    }
    unsafe extern "C" fn configure(_: Obj, info: Obj, data: Obj) -> i32 {
        let negotiation = unsafe { &*data.cast::<Negotiation>() };
        let api = negotiation.filter.api;
        unsafe {
            let event = (api.gst_pad_probe_info_get_event)(info);
            if (api.gst_event_has_name)(event, c"GstEventCaps".as_ptr()) == 0 {
                return 1; // GST_PAD_PROBE_OK
            }
            let mut caps = ptr::null_mut();
            (api.gst_event_parse_caps)(event, &mut caps);
            let fields = (api.gst_caps_get_structure)(caps, 0);
            let (mut w, mut h, mut pn, mut pd) = (0, 0, 0, 0);
            (api.gst_structure_get_int)(fields, c"width".as_ptr(), &mut w);
            (api.gst_structure_get_int)(fields, c"height".as_ptr(), &mut h);
            let has_aspect = (api.gst_structure_get_fraction)(
                fields,
                c"pixel-aspect-ratio".as_ptr(),
                &mut pn,
                &mut pd,
            );
            let (width, height) = (w.max(0) as u32, h.max(0) as u32);
            let dimensions = if has_aspect == 0 {
                negotiation.config.fit(width, height)
            } else {
                negotiation
                    .config
                    .fit_pixels(width, height, pn.max(0) as u32, pd.max(0) as u32)
            };
            let value = match dimensions {
                Ok((w, h)) => {
                    let key = (u64::from(w) << 32) | u64::from(h);
                    if negotiation.previous.swap(key, Ordering::Relaxed) == key {
                        return 1;
                    }
                    // ANY caps features retain D3D11 memory on the hardware path.
                    CString::new(format!("video/x-raw(ANY),width={w},height={h}")).unwrap()
                }
                Err(_) => {
                    negotiation.previous.store(0, Ordering::Relaxed);
                    c"EMPTY".to_owned()
                }
            };
            (api.gst_util_set_object_arg)(
                negotiation.filter.raw(),
                c"caps".as_ptr(),
                value.as_ptr(),
            );
        }
        1
    }
    unsafe extern "C" fn release(data: Obj) {
        drop(unsafe { Box::from_raw(data.cast::<Negotiation>()) });
    }
    let pad = pipeline.named(c"captured")?.pad()?;
    let negotiation = Box::new(Negotiation {
        config,
        filter: pipeline.named(c"bounds")?,
        previous: AtomicU64::new(0),
    });
    let data = Box::into_raw(negotiation).cast();
    if unsafe { (pipeline.api.gst_pad_add_probe)(pad.raw(), 1 << 6, configure, data, release) } == 0
    {
        unsafe {
            release(data);
        }
        return Err("Could not observe the selected source's video format.".into());
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn push_drawable(source: &Object, w: &super::platform::Drawable) -> Result<(), String> {
    let mut raw = Box::new(w.grab()?);
    let data = raw.as_mut_ptr().cast();
    let len = raw.len();
    let owner = Box::into_raw(raw).cast();
    unsafe extern "C" fn free_pixels(owner: Obj) {
        drop(unsafe { Box::from_raw(owner.cast::<Vec<u8>>()) });
    }
    let api = source.api;
    unsafe {
        // GStreamer owns the X11 reply's pixel allocation until the last
        // consumer releases this buffer. Avoid a full-frame copy per grab.
        let buf = (api.gst_buffer_new_wrapped_full)(0, data, len, 0, len, owner, free_pixels);
        if buf.is_null() {
            free_pixels(owner);
            return Err("Could not send the X11 frame.".into());
        }
        // appsrc takes ownership even on a failed push.
        if (api.gst_app_src_push_buffer)(source.raw(), buf) != 0 {
            return Err("The X11 stream is closed.".into());
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn open_device(pipeline: &Object, device: &super::platform::DeviceSelection) -> Result<(), String> {
    // v4l2src opens its fd on NULL -> READY. Verify the still-pinned sysfs
    // instance after opening and before allowing the pipeline to stream.
    if unsafe { (pipeline.api.gst_element_set_state)(pipeline.raw(), 2) } == 0 {
        return Err("Could not open the selected camera or capture card. Check device permissions and whether another program is using it.".into());
    }
    device.verify()
}

// Produce one small raw sample from the same restricted input used for the
// game stream. A preview never opens an encoder or changes the running stream.
pub(crate) fn thumbnail(source: &Source) -> Option<image::RgbImage> {
    #[cfg(windows)]
    let source = source.clone().bind_for_capture().ok()?;
    let _device = match source.device_gate() {
        Some(gate) => Some(gate.0.try_lock().ok()?),
        None => None,
    };
    let api = Api::get().ok()?;
    let input = source
        .input(
            1,
            Some(Dimensions {
                width: crate::preview::WIDTH,
                height: crate::preview::HEIGHT,
            }),
        )
        .ok()?;
    let (w, h) = match input.geometry {
        Some((w, h)) => crate::preview::fit(w, h)?,
        None => (crate::preview::WIDTH, crate::preview::HEIGHT),
    };
    #[cfg(windows)]
    let scale = if input.device.is_some() {
        "videoconvertscale add-borders=true".into()
    } else {
        format!(
            "d3d11convert ! video/x-raw(memory:D3D11Memory),format=BGRA,width={w},height={h},pixel-aspect-ratio=1/1 ! d3d11download ! videoconvert"
        )
    };
    #[cfg(target_os = "linux")]
    let scale = "videoconvertscale add-borders=true";
    let pipeline = Object::parse(api, format!(
        "{} ! {scale} ! video/x-raw,format=RGB,width={w},height={h},pixel-aspect-ratio=1/1 ! appsink name=out sync=false max-buffers=1 drop=true wait-on-eos=false",
        input.description
    )).ok()?;
    let out = pipeline.named(c"out").ok()?;
    let read = || {
        #[cfg(windows)]
        if let Some(device) = &input.device {
            api.set_capture_device(pipeline.named(c"source").ok()?.raw(), device)
                .ok()?;
        }
        #[cfg(target_os = "linux")]
        if let Some(device) = &input.device {
            open_device(&pipeline, device).ok()?;
        }
        if unsafe { (api.gst_element_set_state)(pipeline.raw(), 4) } == 0 {
            return None;
        }
        #[cfg(target_os = "linux")]
        if let Some(win) = &input.drawable {
            push_drawable(&pipeline.named(c"source").ok()?, win).ok()?;
        }
        let sample = unsafe { (api.gst_app_sink_try_pull_sample)(out.raw(), 3_000_000_000) };
        if sample.is_null() {
            return None;
        }
        let packed = w as usize * 3;
        // GStreamer's system-memory RGB rows are padded to four bytes.
        let stride = packed.next_multiple_of(4);
        let size = stride * h as usize;
        let mut pixels = vec![0; size];
        let copied = unsafe {
            let buffer = (api.gst_sample_get_buffer)(sample);
            let valid = !buffer.is_null()
                && (api.gst_buffer_get_size)(buffer) == size
                && (api.gst_buffer_extract)(buffer, 0, pixels.as_mut_ptr(), size) == size;
            (api.gst_mini_object_unref)(sample);
            valid
        };
        if !copied {
            return None;
        }
        #[cfg(windows)]
        source.check_capture_selection().ok()?;
        if stride != packed {
            for row in 1..h as usize {
                pixels.copy_within(row * stride..row * stride + packed, row * packed);
            }
            pixels.truncate(packed * h as usize);
        }
        image::RgbImage::from_raw(w, h, pixels)
    };
    let image = read();
    unsafe { (api.gst_element_set_state)(pipeline.raw(), 1) };
    image
}

struct Picture {
    frame: Frame,
    size: (u32, u32),
    delay: Option<Duration>,
}

struct Pipeline {
    pipeline: Object,
    out: Object,
    encoder: Object,
    bus: Object,
    encoder_pad: Object,
    timing: timing::Shared,
    #[allow(dead_code)] // owns any restricted PipeWire connection until after GST_STATE_NULL
    input: Input,
    fps: u16,
    #[cfg(all(windows, feature = "qa"))]
    slices: Option<Slices>,
    #[cfg(windows)]
    dxgi_refresh: Option<Object>,
    #[cfg(target_os = "linux")]
    grabber: Option<Grabber>,
}

impl Pipeline {
    fn new(api: &'static Api, input: Input, config: Config, encoder: &str) -> Result<Self, String> {
        let pipeline = Object::parse(
            api,
            pipeline(&input.description, input.device.is_some(), config, encoder),
        )?;
        configure_stream_size(&pipeline, config)?;
        let out = pipeline.named(c"out")?;
        let enc = pipeline.named(c"enc")?;
        configure(encoder, &enc, config);
        let source = pipeline.named(c"source")?;
        #[cfg(windows)]
        if let Some(device) = &input.device {
            api.set_capture_device(source.raw(), device)?;
        }
        let bus = Object::new(api, unsafe { (api.gst_element_get_bus)(pipeline.raw()) })
            .ok_or("Could not open the GStreamer bus.")?;
        let encoder_pad = enc.pad()?;
        let timing = timing::install(
            &source,
            &pipeline.named(c"captured")?,
            &enc,
            &encoder_pad,
            encoder == "zetnvenc",
        )?;
        let p = Self {
            pipeline,
            out,
            encoder: enc,
            bus,
            encoder_pad,
            timing,
            input,
            fps: config.fps,
            #[cfg(all(windows, feature = "qa"))]
            slices: (encoder == "zetnvenc").then(Slices::default),
            #[cfg(windows)]
            dxgi_refresh: None,
            #[cfg(target_os = "linux")]
            grabber: None,
        };
        #[cfg(target_os = "linux")]
        if let Some(device) = &p.input.device {
            open_device(&p.pipeline, device)?;
        }
        if unsafe { (api.gst_element_set_state)(p.pipeline.raw(), 4) } == 0 {
            // GST_STATE_PLAYING
            p.check_bus()?;
            return Err("Could not start the video pipeline.".into());
        }
        #[cfg(target_os = "linux")]
        let p = {
            let mut p = p;
            p.grabber = p
                .input
                .drawable
                .clone()
                .map(|drawable| Grabber::start(source, drawable, p.fps))
                .transpose()?;
            p
        };
        Ok(p)
    }

    fn check_bus(&self) -> Result<(), String> {
        self.bus.check_bus(
            "Video capture or encoding failed.",
            "The selected source stopped streaming.",
        )
    }

    fn first_frame(&mut self, state: &State) -> Result<Option<Picture>, String> {
        let until = Instant::now() + Duration::from_secs(4);
        while !state.stop.load(Ordering::Acquire) {
            if let Some(first) = self.pull()? {
                return Ok(Some(first));
            }
            if Instant::now() >= until {
                self.check_bus()?;
                let reason = self.timing.lock().unwrap().first_frame_timeout();
                #[cfg(windows)]
                if let Ok(source) = self.pipeline.named(c"source")
                    && let Some(detail) = self.pipeline.api.dxgi_startup(source.raw())
                {
                    return Err(format!("{reason} {detail}"));
                }
                return Err(reason);
            }
        }
        Ok(None)
    }

    fn stream(
        &mut self,
        first: Picture,
        encoder: &str,
        mut bitrate: u32,
        state: &State,
        tx: &mpsc::Sender<Result<Frame, String>>,
        _source: &Source,
    ) -> Result<(), String> {
        let size = first.size;
        let mut picture = Some(first);
        #[cfg(windows)]
        let mut next_layout_check = Default::default();
        while !state.stop.load(Ordering::Acquire) {
            #[cfg(windows)]
            _source.check_desktop_if_due(&mut next_layout_check)?;
            if let Some(p) = picture.take() {
                if p.size != size {
                    return Err("The stream resolution changed. Restart sharing.".into());
                }
                if p.frame.end_of_picture {
                    let mut s = state.stats.lock().unwrap();
                    s.encoded_frames += 1;
                    if let Some(elapsed) = p.delay {
                        s.capture_to_encoded_us += elapsed.as_micros() as u64;
                        s.timed_frames += 1;
                    }
                }
                let handoff = Instant::now();
                if tx.blocking_send(Ok(p.frame)).is_err() {
                    break;
                }
                let elapsed = handoff.elapsed();
                self.timing.lock().unwrap().handed_off(elapsed);
            }
            if state.keyframe.swap(false, Ordering::AcqRel) {
                self.keyframe();
            }
            let ceiling = state.bitrate.load(Ordering::Acquire);
            if ceiling != bitrate {
                self.bitrate(encoder, ceiling);
                bitrate = ceiling;
            }
            picture = self.pull()?;
        }
        Ok(())
    }

    fn pull(&mut self) -> Result<Option<Picture>, String> {
        self.check_bus()?;
        #[cfg(target_os = "linux")]
        if let Some(grabber) = &mut self.grabber {
            grabber.check()?;
        }
        let api = self.pipeline.api;
        let sample = unsafe { (api.gst_app_sink_try_pull_sample)(self.out.raw(), 25_000_000) };
        if sample.is_null() {
            return Ok(None);
        }
        // The sample owns its caps and buffer until mini_object_unref below.
        let result = unsafe { self.read_sample(sample) };
        unsafe { (api.gst_mini_object_unref)(sample) };
        result.map(Some)
    }

    unsafe fn read_sample(&mut self, sample: Obj) -> Result<Picture, String> {
        let api = self.pipeline.api;
        unsafe {
            let buffer = (api.gst_sample_get_buffer)(sample);
            let caps = (api.gst_sample_get_caps)(sample);
            if buffer.is_null() || caps.is_null() {
                return Err("GStreamer returned an empty video frame.".into());
            }
            let st = (api.gst_caps_get_structure)(caps, 0);
            let (mut w, mut h) = (0, 0);
            if st.is_null()
                || (api.gst_structure_get_int)(st, c"width".as_ptr(), &mut w) == 0
                || (api.gst_structure_get_int)(st, c"height".as_ptr(), &mut h) == 0
                || w < 2
                || h < 2
            {
                return Err("The encoder did not report valid video dimensions.".into());
            }
            let size = (api.gst_buffer_get_size)(buffer);
            if size == 0 || size > 16 * 1024 * 1024 {
                return Err("Unsupported video frame size.".into());
            }
            let mut annex_b = Vec::with_capacity(size);
            if (api.gst_buffer_extract)(buffer, 0, annex_b.as_mut_ptr(), size) != size {
                return Err("Incomplete video frame.".into());
            }
            // gst_buffer_extract initialized exactly size bytes in this allocation.
            annex_b.set_len(size);
            let segment = (api.gst_sample_get_segment)(sample);
            let pts = if (*buffer).pts != u64::MAX && !segment.is_null() {
                // Encoders can offset PTS in the output segment (e.g. x264).
                (api.gst_segment_to_running_time)(segment, 3, (*buffer).pts)
            } else {
                u64::MAX
            };
            let running = (api.gst_element_get_current_running_time)(self.pipeline.raw());
            let now = Instant::now();
            let delay = (running != u64::MAX && pts != u64::MAX)
                .then(|| running.checked_sub(pts))
                .flatten()
                .map(Duration::from_nanos)
                .filter(|t| now.checked_sub(*t).is_some());
            let captured_at = delay.map_or(now, |d| now - d);
            #[cfg(all(windows, feature = "qa"))]
            let (captured_at, end_of_picture) = match &mut self.slices {
                Some(parts) => {
                    let end = (*buffer).ends_picture();
                    (parts.accept(pts, captured_at, size, end)?, end)
                }
                None => (captured_at, true),
            };
            #[cfg(not(all(windows, feature = "qa")))]
            let end_of_picture = true;
            let encoded_at = if end_of_picture {
                self.timing
                    .lock()
                    .unwrap()
                    .pulled((pts != u64::MAX).then_some(pts), now)
            } else {
                None
            };
            Ok(Picture {
                frame: Frame {
                    annex_b,
                    end_of_picture,
                    captured_at,
                    encoded_at,
                },
                size: (w as u32, h as u32),
                delay,
            })
        }
    }

    fn keyframe(&self) {
        let api = self.pipeline.api;
        unsafe {
            let event = (api.gst_video_event_new_upstream_force_key_unit)(u64::MAX, 1, 0);
            let _accepted = (api.gst_pad_send_event)(self.encoder_pad.raw(), event) != 0;
            #[cfg(windows)]
            if _accepted && let Some(source) = &self.dxgi_refresh {
                // Request the cached desktop after the encoder accepts the IDR, even at idle.
                (api.gst_util_set_object_arg)(
                    source.raw(),
                    c"dxgi-refresh".as_ptr(),
                    c"true".as_ptr(),
                );
            }
        }
    }

    fn bitrate(&self, encoder: &str, bps: u32) {
        set_buffer(encoder, &self.encoder, bps, self.fps);
        set_arg(
            &self.encoder,
            c"bitrate",
            &bitrate_value(encoder, bps).to_string(),
        );
    }
}

impl Drop for Pipeline {
    fn drop(&mut self) {
        #[cfg(target_os = "linux")]
        drop(self.grabber.take());
        unsafe { (self.pipeline.api.gst_element_set_state)(self.pipeline.raw(), 1) };
    } // GST_STATE_NULL
}

/// Grabs X11 frames on a thread of their own, so a slow X server does not
/// hold back draining the encoder and the encoder does not delay grabs.
#[cfg(target_os = "linux")]
struct Grabber {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<Result<(), String>>>,
}

#[cfg(target_os = "linux")]
impl Grabber {
    fn start(
        appsrc: Object,
        drawable: Arc<super::platform::Drawable>,
        fps: u16,
    ) -> Result<Self, String> {
        // GstObject references and appsrc pushes are thread-safe.
        struct Source(Object);
        unsafe impl Send for Source {}
        let source = Source(appsrc);
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let interval = Duration::from_secs_f64(1.0 / f64::from(fps));
        let thread = std::thread::Builder::new()
            .name("x11-capture".into())
            .spawn(move || {
                let source = source;
                let mut next = Instant::now();
                while !stopped.load(Ordering::Acquire) {
                    let now = Instant::now();
                    if now < next {
                        std::thread::sleep(next - now);
                        continue;
                    }
                    next += interval;
                    if next < now {
                        next = now + interval;
                    }
                    push_drawable(&source.0, &drawable)?;
                }
                Ok(())
            })
            .map_err(|e| e.to_string())?;
        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }

    fn check(&mut self) -> Result<(), String> {
        if !self.thread.as_ref().is_some_and(|t| t.is_finished()) {
            return Ok(());
        }
        let thread = self.thread.take().unwrap();
        thread
            .join()
            .unwrap_or_else(|_| Err("X11 capture stopped.".into()))
    }
}

#[cfg(target_os = "linux")]
impl Drop for Grabber {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod camera_tests {
    use super::*;

    #[test]
    fn encoder_bitrate_properties_respect_decimal_mbps() {
        for (encoder, property) in [
            ("nvd3d11h264enc", 48_828),
            ("nvh264enc", 48_828),
            ("mfh264enc", 48_828),
            ("nvd3d11h265enc", 48_828),
            ("nvh265enc", 48_828),
            ("mfh265enc", 48_828),
            ("vah264enc", 50_000),
            ("x264enc", 50_000),
            ("x265enc", 50_000),
            ("vah265enc", 50_000),
            ("qsvh264enc", 50_000),
            ("qsvh265enc", 50_000),
            ("amfh264enc", 50_000),
            ("amfh265enc", 50_000),
            ("openh264enc", 50_000_000),
        ] {
            assert_eq!(bitrate_value(encoder, 50_000_000), property);
            assert_eq!(bitrate_value(encoder, 1), 1);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires GStreamer with videotestsrc and x264enc"]
    fn stream_fits_negotiated_pixels_for_original_and_custom_sizes() {
        let api = Api::get().unwrap();
        let bounded = |width, height| Some(Dimensions { width, height });
        for (source, par, limit, expected) in [
            ((1920, 1200), (1, 1), None, (1920, 1200)),
            ((800, 600), (1, 1), bounded(1081, 701), (800, 600)),
            ((1600, 1200), (1, 1), bounded(951, 1080), (950, 712)),
            ((720, 576), (16, 15), None, (720, 540)),
        ] {
            let (w, h) = source;
            let (pn, pd) = par;
            let input = Input {
                description: format!(
                    "videotestsrc name=source is-live=true ! video/x-raw,format=BGRx,width={w},height={h},pixel-aspect-ratio={pn}/{pd},framerate=30/1"
                ),
                // A portal may advertise logical pixels independently of the stream.
                geometry: Some((1280, 720)),
                drawable: None,
                device: None,
                _fd: None,
            };
            let config = Config {
                codec: crate::video_codec::VideoCodec::H264,
                limit,
                fps: 30,
                bitrate_bps: 4_000_000,
            };
            let state = Arc::new(State::new(config.bitrate_bps));
            let mut pipeline = Pipeline::new(api, input, config, "x264enc").unwrap();
            let first = pipeline.first_frame(&state).unwrap().unwrap();
            assert!(first.frame.annex_b.starts_with(&[0, 0, 0, 1]));
            assert_eq!(first.size, expected);
            let timing = pipeline.timing.lock().unwrap();
            assert!(timing.captured >= 1 && timing.totals.queue_in >= 1);
            assert!(timing.totals.queue_wait.samples >= 1);
            assert!(timing.totals.encode.samples >= 1);
            assert!(timing.totals.output_wait.samples >= 1);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires GStreamer with x265enc and h265parse"]
    fn hevc_probe_and_encoder_emit_a_main_access_unit_with_parameter_sets() {
        assert!(probe_hevc(false, 60));
        let config = Config {
            codec: VideoCodec::H265,
            limit: None,
            fps: 60,
            bitrate_bps: 2_000_000,
        };
        let input = Input {
            description: "videotestsrc name=source is-live=true ! video/x-raw,format=BGRx,width=320,height=192,framerate=60/1".into(),
            geometry: None,
            drawable: None,
            device: None,
            _fd: None,
        };
        let state = Arc::new(State::new(config.bitrate_bps));
        let mut pipeline = Pipeline::new(Api::get().unwrap(), input, config, "x265enc").unwrap();
        let first = pipeline.first_frame(&state).unwrap().unwrap();
        assert_eq!(first.size, (320, 192));
        let types: Vec<_> = first
            .frame
            .annex_b
            .windows(4)
            .filter(|nal| nal.starts_with(&[0, 0, 1]))
            .map(|nal| (nal[3] >> 1) & 0x3f)
            .collect();
        for required in [32, 33, 34] {
            assert!(
                types.contains(&required),
                "missing parameter set {required}: {types:?}"
            );
        }
        assert!(types.iter().any(|t| matches!(t, 16..=21)));
    }

    #[tokio::test]
    async fn stream_waits_for_existing_preview_and_excludes_new_camera_readers() {
        let gate = Arc::new(DeviceGate::default());
        let preview = gate.0.try_lock().unwrap();
        let (queued, waiting) = oneshot::channel();
        let (active, mut started) = oneshot::channel();
        let (finish, stop) = std::sync::mpsc::channel();
        let camera = gate.clone();
        let task = tokio::task::spawn_blocking(move || {
            queued.send(()).unwrap();
            let _stream = camera.stream().unwrap();
            active.send(()).unwrap();
            stop.recv_timeout(Duration::from_secs(3)).unwrap();
        });
        waiting.await.unwrap();
        assert!(matches!(
            started.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        drop(preview);
        started.await.unwrap();
        assert!(gate.0.try_lock().is_err());
        finish.send(()).unwrap();
        task.await.unwrap();
        assert!(gate.0.try_lock().is_ok());
    }
}
