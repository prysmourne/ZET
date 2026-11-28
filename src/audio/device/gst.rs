use crate::audio::SAMPLES;
use crate::capture::runtime::{Api, Buffer, Obj, Object};
use std::ptr::{self, NonNull};
use std::time::{Duration, Instant};

#[cfg(windows)]
const SOURCE: &str = "wasapi2src loopback=true low-latency=true";
#[cfg(windows)]
const SINK: &str = "wasapi2sink low-latency=true";
// Both PulseAudio and pipewire-pulse resolve this name to the current default
// speaker's monitor. An unavailable monitor must never fall back to a microphone.
#[cfg(target_os = "linux")]
const SOURCE: &str = "pulsesrc device=@DEFAULT_MONITOR@";
#[cfg(target_os = "linux")]
const SINK: &str = "pulsesink";
const PCM: &str = "audio/x-raw,format=S16LE,rate=48000,channels=2,layout=interleaved";

struct Pipeline {
    graph: Object,
    port: Object,
    bus: Object,
}

impl Pipeline {
    fn open(description: String) -> Result<Self, String> {
        let api = Api::get()?;
        let graph = Object::parse(api, description)?;
        let port = graph.named(c"pcm")?;
        let bus = Object::new(api, unsafe { (api.gst_element_get_bus)(graph.raw()) })
            .ok_or("GStreamer did not create an audio message bus.")?;
        let pipeline = Self { graph, port, bus };
        if unsafe { (api.gst_element_set_state)(pipeline.graph.raw(), 4) } == 0 {
            pipeline.check()?;
            return Err("Could not start the system audio device.".into());
        }
        Ok(pipeline)
    }

    fn check(&self) -> Result<(), String> {
        self.bus.check_bus(
            "System audio device failed.",
            "The system audio device closed.",
        )
    }
}

impl Drop for Pipeline {
    fn drop(&mut self) {
        unsafe { (self.graph.api.gst_element_set_state)(self.graph.raw(), 1) }; // NULL
    }
}

struct Chunk {
    api: &'static Api,
    sample: Obj,
    buffer: NonNull<Buffer>,
    bytes: usize,
    offset: usize,
}

impl Chunk {
    fn new(api: &'static Api, sample: Obj) -> Result<Self, String> {
        let buffer = unsafe { (api.gst_sample_get_buffer)(sample) };
        let Some(buffer) = NonNull::new(buffer) else {
            unsafe { (api.gst_mini_object_unref)(sample) };
            return Err("System audio sample has no PCM buffer.".into());
        };
        let chunk = Self {
            api,
            sample,
            buffer,
            bytes: unsafe { (api.gst_buffer_get_size)(buffer.as_ptr()) },
            offset: 0,
        };
        if !chunk.bytes.is_multiple_of(4) {
            return Err("System audio sample has an incomplete stereo frame.".into());
        }
        Ok(chunk)
    }
}

impl Drop for Chunk {
    fn drop(&mut self) {
        unsafe { (self.api.gst_mini_object_unref)(self.sample) };
    }
}

pub struct Capture {
    pipeline: Pipeline,
    chunk: Option<Chunk>,
    pending: [i16; SAMPLES],
    filled: usize,
}

impl Capture {
    pub fn open() -> Result<Self, String> {
        let pipeline = Pipeline::open(format!(
            "{SOURCE} buffer-time=30000 latency-time=10000 ! audioconvert ! audioresample ! {PCM} ! appsink name=pcm sync=false max-buffers=3 drop=true wait-on-eos=false"
        ))?;
        Ok(Self {
            pipeline,
            chunk: None,
            pending: [0; SAMPLES],
            filled: 0,
        })
    }

    pub fn read(&mut self, samples: &mut [i16; SAMPLES]) -> Result<bool, String> {
        let api = self.pipeline.graph.api;
        let until = Instant::now() + Duration::from_millis(20);
        while self.filled < SAMPLES {
            if self.chunk.is_none() {
                let wait = until.saturating_duration_since(Instant::now());
                if wait.is_zero() {
                    return Ok(false);
                }
                let sample = unsafe {
                    (api.gst_app_sink_try_pull_sample)(
                        self.pipeline.port.raw(),
                        wait.as_nanos() as u64,
                    )
                };
                if sample.is_null() {
                    self.pipeline.check()?;
                    return Ok(false);
                }
                self.chunk = Some(Chunk::new(api, sample)?);
            }
            let chunk = self.chunk.as_mut().unwrap();
            let bytes = (chunk.bytes - chunk.offset).min((SAMPLES - self.filled) * 2);
            let dest = self.pending[self.filled..].as_mut_ptr().cast();
            if bytes != 0
                && unsafe {
                    (api.gst_buffer_extract)(chunk.buffer.as_ptr(), chunk.offset, dest, bytes)
                } != bytes
            {
                return Err("Could not read the system audio sample.".into());
            }
            self.filled += bytes / 2;
            chunk.offset += bytes;
            if chunk.offset == chunk.bytes {
                self.chunk = None;
            }
        }
        samples.copy_from_slice(&self.pending);
        self.filled = 0;
        Ok(true)
    }
}

pub struct Speaker(Pipeline);

impl Speaker {
    pub fn open() -> Result<Self, String> {
        Pipeline::open(format!(
            "appsrc name=pcm is-live=true format=time do-timestamp=true block=false leaky-type=downstream max-buffers=3 max-bytes=0 caps={PCM} ! audioconvert ! audioresample ! {SINK} buffer-time=30000 latency-time=10000 sync=false"
        )).map(Self)
    }

    pub fn write(&mut self, samples: &[i16; SAMPLES]) -> Result<(), String> {
        self.0.check()?;
        let api = self.0.graph.api;
        let size = size_of_val(samples);
        unsafe {
            let buf = (api.gst_buffer_new_allocate)(ptr::null_mut(), size, ptr::null_mut());
            if buf.is_null() {
                return Err("Could not allocate a speaker buffer.".into());
            }
            if (api.gst_buffer_fill)(buf, 0, samples.as_ptr().cast(), size) != size {
                (api.gst_mini_object_unref)(buf.cast());
                return Err("Could not fill the speaker buffer.".into());
            }
            // appsrc takes ownership regardless of GstFlowReturn.
            if (api.gst_app_src_push_buffer)(self.0.port.raw(), buf) != 0 {
                return Err("The audio output stream closed.".into());
            }
        }
        Ok(())
    }
}
