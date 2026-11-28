//! GStreamer decodes H.265, and H.264 when a hardware decoder exists. A known
//! hardware decoder is preferred; H.265 falls back to the decoder registry.
//! The streaming thread publishes each decoded picture immediately, even if no
//! more input arrives.
use super::{Colors, Layout, Movie, Notice, Picture, Reply, publish, reply};
use crate::{
    capture::runtime::{Api, Buffer, Obj, Object},
    video_codec::VideoCodec,
};
use std::{
    ffi::{CStr, CString, c_int},
    mem::MaybeUninit,
    ptr,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};
use winit::event_loop::EventLoopProxy;

// Element prefixes of GPU decoders that can output NV12 in system memory.
#[cfg(windows)]
const HARDWARE: [&str; 3] = ["d3d11", "d3d12", "nv"];
#[cfg(not(windows))]
const HARDWARE: [&str; 2] = ["va", "nv"];

const I420: c_int = 2; // GST_VIDEO_FORMAT_I420
const NV12: c_int = 23; // GST_VIDEO_FORMAT_NV12

#[derive(Default)]
pub(super) struct Candidates {
    rejected: Vec<String>,
    last_error: Option<(String, u64)>,
}

impl Candidates {
    fn accepts(&self, name: &str) -> bool {
        !self.rejected.iter().any(|failed| failed == name)
    }

    pub(super) fn reject(&mut self, name: String) {
        self.rejected.push(name);
        self.last_error = None;
    }

    pub(super) fn decode_error(&mut self, name: &str, decoded: u64) {
        if self
            .last_error
            .as_ref()
            .is_some_and(|(previous, count)| previous == name && *count == decoded)
        {
            self.reject(name.to_owned());
        } else {
            self.last_error = Some((name.to_owned(), decoded));
        }
    }

    pub(super) fn next(&self, codec: VideoCodec) -> Result<Option<String>, String> {
        let api = Api::get()?;
        let suffix = if codec == VideoCodec::H264 {
            "h264"
        } else {
            "h265"
        };
        let preferred = HARDWARE
            .iter()
            .map(|prefix| format!("{prefix}{suffix}dec"))
            .find(|name| {
                if !self.accepts(name) {
                    return false;
                }
                let name = CString::new(name.as_str()).unwrap();
                Object::new(api, unsafe {
                    (api.gst_element_factory_find)(name.as_ptr())
                })
                .is_some()
            });
        if preferred.is_some() || codec == VideoCodec::H264 {
            return Ok(preferred);
        }
        Ok(registry_decoder(api, |name| self.accepts(name)))
    }
}

// Public GLib GList layout. Both lists own references to their element factories.
#[repr(C)]
struct FactoryList {
    data: Obj,
    next: *const FactoryList,
    prev: *const FactoryList,
}

fn registry_decoder(api: &Api, accepts: impl Fn(&str) -> bool) -> Option<String> {
    unsafe {
        let caps = (api.gst_caps_from_string)(c"video/x-h265,profile=main".as_ptr());
        // GST_ELEMENT_FACTORY_TYPE_VIDEO_DECODER, GST_RANK_MARGINAL and GST_PAD_SINK.
        let decoders = (api.gst_element_factory_list_get_elements)((1 << 49) | 1, 64);
        let matching = (api.gst_element_factory_list_filter)(decoders, caps, 2, 0);
        let mut node = matching.cast::<FactoryList>().cast_const();
        let mut found = None;
        while let Some(entry) = node.as_ref() {
            let name = (api.gst_object_get_name)(entry.data);
            if !name.is_null() {
                let text = CStr::from_ptr(name)
                    .to_str()
                    .ok()
                    .filter(|text| accepts(text));
                found = text.map(str::to_owned);
                (api.g_free)(name.cast());
                if found.is_some() {
                    break;
                }
            }
            node = entry.next;
        }
        (api.gst_plugin_feature_list_free)(matching);
        (api.gst_plugin_feature_list_free)(decoders);
        (api.gst_mini_object_unref)(caps);
        found
    }
}

pub(crate) fn available() -> bool {
    Api::get().is_ok_and(|api| registry_decoder(api, |_| true).is_some())
}

pub(super) struct Decoder {
    pipeline: Object,
    source: Object,
    bus: Object,
    output: Box<Output>,
    pub(super) element: String,
}

struct Output {
    api: &'static Api,
    label: &'static str,
    movie: Arc<Mutex<Movie>>,
    events: EventLoopProxy<Notice>,
    origin: Instant,
    failure: OnceLock<String>,
}

impl Decoder {
    pub(super) fn open(
        codec: VideoCodec,
        element: &str,
        movie: Arc<Mutex<Movie>>,
        events: EventLoopProxy<Notice>,
    ) -> Result<Self, String> {
        let api = Api::get()?;
        let (name, label) = match codec {
            VideoCodec::H264 => ("h264", "H.264"),
            VideoCodec::H265 => ("h265", "H.265"),
        };
        // videoconvert passes NV12 and I420 through; it only converts other formats.
        let pipeline = Object::parse(
            api,
            format!(
                "appsrc name=input is-live=true format=time block=true max-buffers=2 max-bytes=0 \
             caps=video/x-{name},stream-format=byte-stream,alignment=au ! {name}parse ! {element} ! \
             videoconvert ! video/x-raw,format={{NV12,I420}} ! \
             appsink name=video emit-signals=true sync=false async=false max-buffers=1 enable-last-sample=false"
            ),
        )?;
        let source = pipeline.named(c"input")?;
        let sink = pipeline.named(c"video")?;
        let bus = Object::new(api, unsafe { (api.gst_element_get_bus)(pipeline.raw()) })
            .ok_or_else(|| format!("Could not open the {label} decoder bus."))?;
        let decoder = Self {
            element: element.to_owned(),
            pipeline,
            source,
            bus,
            output: Box::new(Output {
                api,
                label,
                movie,
                events,
                origin: Instant::now(),
                failure: OnceLock::new(),
            }),
        };
        unsafe {
            // The signal borrows this stable Box. NULL state joins streaming
            // tasks before any of these objects or their callback data are dropped.
            if (api.g_signal_connect_data)(
                sink.raw(),
                c"new-sample".as_ptr(),
                decoded,
                ptr::from_ref(decoder.output.as_ref()).cast_mut().cast(),
                None,
                0,
            ) == 0
                || (api.gst_element_set_state)(decoder.pipeline.raw(), 4) == 0
            {
                return Err(format!("Could not start the {label} decoder."));
            }
        }
        Ok(decoder)
    }

    pub(super) fn submit(&self, bytes: &[u8], start: Instant) -> Result<(), String> {
        if let Some(reason) = self.output.failure.get() {
            return Err(reason.clone());
        }
        let api = self.source.api;
        let label = self.output.label;
        self.bus.check_bus(
            &format!("{label} decode failed."),
            &format!("{label} decoder stopped."),
        )?;
        unsafe {
            let buffer =
                (api.gst_buffer_new_allocate)(ptr::null_mut(), bytes.len(), ptr::null_mut());
            if buffer.is_null() {
                return Err(format!("Could not allocate an {label} packet."));
            }
            if (api.gst_buffer_fill)(buffer, 0, bytes.as_ptr(), bytes.len()) != bytes.len() {
                (api.gst_mini_object_unref)(buffer.cast());
                return Err(format!("Incomplete {label} packet."));
            }
            (*buffer).pts = start.duration_since(self.output.origin).as_nanos() as u64;
            // push_buffer takes ownership, including on flow errors.
            if (api.gst_app_src_push_buffer)(self.source.raw(), buffer) != 0 {
                return Err(format!("The {label} decoder stopped receiving pictures."));
            }
        }
        Ok(())
    }
}
impl Drop for Decoder {
    fn drop(&mut self) {
        unsafe { (self.pipeline.api.gst_element_set_state)(self.pipeline.raw(), 1) };
    }
}

unsafe extern "C" fn decoded(sink: Obj, data: Obj) -> c_int {
    let output = unsafe { &*data.cast::<Output>() };
    let api = output.api;
    let sample = unsafe { (api.gst_app_sink_try_pull_sample)(sink, 0) };
    if sample.is_null() {
        return -3;
    } // GST_FLOW_EOS
    let result = output.read(sample);
    unsafe { (api.gst_mini_object_unref)(sample) };
    match result {
        Ok(true) => 0,
        Ok(false) => -2, // GST_FLOW_FLUSHING
        Err(reason) => {
            // Wake the pipe reader even on a static desktop: it owns decoder
            // teardown and can try another factory with the next random-access AU.
            if output.failure.set(reason).is_ok() {
                reply(Reply::Keyframe);
            }
            -5 // GST_FLOW_ERROR
        }
    }
}

// Public GStreamer 1.x C layouts for GST_VIDEO_FRAME_PLANE_DATA/STRIDE.
// Mapping through libgstvideo respects decoder padding and per-plane GstVideoMeta.
#[repr(C)]
struct VideoInfo {
    format: Obj,
    interlace: c_int,
    flags: c_int,
    width: c_int,
    height: c_int,
    size: usize,
    views: c_int,
    chroma: c_int,
    colorimetry: [c_int; 4],
    aspect_and_rate: [c_int; 4],
    offsets: [usize; 4],
    strides: [c_int; 4],
    abi: [Obj; 4],
}

#[repr(C)]
struct MapInfo {
    memory: Obj,
    flags: c_int,
    data: *const u8,
    size: usize,
    max_size: usize,
    private: [Obj; 8],
}

#[repr(C)]
struct VideoFrame {
    info: VideoInfo,
    flags: c_int,
    buffer: Obj,
    meta: Obj,
    id: c_int,
    data: [*const u8; 4],
    maps: [MapInfo; 4],
    reserved: [Obj; 4],
}

impl Output {
    fn read(&self, sample: Obj) -> Result<bool, String> {
        let api = self.api;
        unsafe {
            let buffer = (api.gst_sample_get_buffer)(sample);
            let caps = (api.gst_sample_get_caps)(sample);
            if buffer.is_null() || caps.is_null() {
                return Err(format!("Incomplete {} decoder output.", self.label));
            }
            let mut info = MaybeUninit::<VideoInfo>::zeroed();
            if (api.gst_video_info_from_caps)(info.as_mut_ptr().cast(), caps) == 0 {
                return Err(format!("Invalid {} decoder video format.", self.label));
            }
            let mut frame = MaybeUninit::<VideoFrame>::zeroed();
            let mapped = (api.gst_video_frame_map)(
                frame.as_mut_ptr().cast(),
                info.as_mut_ptr().cast(),
                buffer,
                1,
            );
            if mapped == 0 {
                return Err("Could not map the decoded video planes.".into());
            }
            let frame = frame.assume_init_mut();
            let result = self.picture(frame, buffer);
            (api.gst_video_frame_unmap)(ptr::from_mut(frame).cast());
            result
        }
    }

    fn picture(&self, frame: &VideoFrame, buffer: *mut Buffer) -> Result<bool, String> {
        let (w, h) = (frame.info.width, frame.info.height);
        if w < 2 || h < 2 || w % 2 != 0 || h % 2 != 0 {
            return Err(format!("Unsupported {} picture geometry.", self.label));
        }
        let (w, h) = (w as usize, h as usize);
        // Columns are bytes per row. NV12 interleaves Cb and Cr at half height.
        let (layout, geometry) = match unsafe { *frame.info.format.cast::<c_int>() } {
            I420 => (Layout::I420, &[(w, h), (w / 2, h / 2), (w / 2, h / 2)][..]),
            NV12 => (Layout::Nv12, &[(w, h), (w, h / 2)][..]),
            _ => return Err("Unsupported decoded video format.".into()),
        };
        let mut planes = [(&[][..], 0); 3];
        for (i, (&(cols, rows), plane)) in geometry.iter().zip(&mut planes).enumerate() {
            let stride =
                usize::try_from(frame.info.strides[i]).map_err(|_| "Invalid video stride.")?;
            let len = stride
                .checked_mul(rows - 1)
                .and_then(|n| n.checked_add(cols))
                .ok_or("Invalid video plane size.")?;
            let data = frame.data[i];
            // A packed buffer uses map[0] for all planes. Separate memories can
            // use different mappings. Only the last visible pixel of the last row is required.
            if stride < cols
                || layout == Layout::Nv12 && stride % 2 != 0
                || data.is_null()
                || len > isize::MAX as usize
                || !frame.maps.iter().any(|m| {
                    !m.data.is_null()
                        && (data as usize)
                            .checked_sub(m.data as usize)
                            .and_then(|offset| offset.checked_add(len))
                            .is_some_and(|end| end <= m.size)
                })
            {
                return Err("Decoded video plane exceeds its mapped buffer.".into());
            }
            *plane = (unsafe { std::slice::from_raw_parts(data, len) }, stride);
        }
        let colors = colors(frame.info.colorimetry)?;
        let now = Instant::now();
        let started = self
            .origin
            .checked_add(Duration::from_nanos(unsafe { (*buffer).pts }))
            .filter(|t| *t <= now)
            .ok_or_else(|| format!("{} decoder lost the input timestamp.", self.label))?;
        let mut picture = self
            .movie
            .lock()
            .unwrap()
            .recycle
            .take()
            .unwrap_or_else(Picture::new);
        picture.set((w, h), layout, &planes[..geometry.len()], colors, started);
        Ok(publish(&self.movie, &self.events, picture, now - started))
    }
}

// GstVideoColorimetry starts with GstVideoColorRange and GstVideoColorMatrix.
// The shader takes H.273 matrix coefficients.
fn colors([range, matrix, ..]: [c_int; 4]) -> Result<Colors, String> {
    let matrix = match matrix {
        0 => None,
        2 => Some(4), // FCC
        3 => Some(1), // BT.709
        4 => Some(6), // BT.601
        5 => Some(7), // SMPTE 240M
        6 => Some(9), // BT.2020
        _ => return Err(format!("Unsupported decoded color matrix ({matrix}).")),
    };
    Ok(Colors::new(range == 1, matrix))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_factory_that_fails_without_new_output_stays_excluded() {
        let mut candidates = Candidates::default();
        candidates.reject("unavailable".into());
        candidates.decode_error("gpu", 0);
        candidates.decode_error("gpu", 7);
        assert!(candidates.accepts("gpu"));
        candidates.decode_error("gpu", 7);
        assert!(!candidates.accepts("gpu"));
        assert!(!candidates.accepts("unavailable"));
        candidates.decode_error("another", 7);
        assert!(candidates.accepts("another"));
    }

    #[test]
    #[ignore = "requires GStreamer with at least one H.265 decoder"]
    fn fallback_iterates_distinct_installed_hevc_factories() {
        let mut candidates = Candidates::default();
        while let Some(name) = candidates.next(VideoCodec::H265).unwrap() {
            assert!(
                candidates.accepts(&name),
                "selected excluded factory {name}"
            );
            candidates.reject(name);
        }
        assert!(!candidates.rejected.is_empty());
    }
}
