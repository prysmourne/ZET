use crate::capture::{
    PipelineStats, StageTime,
    runtime::{Api, Obj, Object},
};
use std::{
    collections::VecDeque,
    ptr::{self, NonNull},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

pub(super) type Shared = Arc<Mutex<Measurements>>;

#[derive(Clone, Copy)]
enum Stage {
    Source,
    QueueIn,
    QueueOut,
    EncoderIn,
    EncoderOut,
}

// Each GstSegment is an owned immutable copy. Segment events are rare, so
// ordinary frames need neither a sticky-event lookup nor a ref/unref pair.
struct Segment {
    api: &'static Api,
    ptr: NonNull<std::ffi::c_void>,
}

// Access is synchronized with buffer delivery through the measurements mutex.
unsafe impl Send for Segment {}

impl Drop for Segment {
    fn drop(&mut self) {
        unsafe { (self.api.gst_segment_free)(self.ptr.as_ptr()) };
    }
}

// A slow or rate-limited stage may drop inputs forever. Keep a fixed amount of
// history and omit measurements whose matching timestamp has aged out.
const IN_FLIGHT: usize = 32;
struct Pending(VecDeque<(u64, Option<Instant>)>);

impl Default for Pending {
    fn default() -> Self {
        Self(VecDeque::with_capacity(IN_FLIGHT))
    }
}

impl Pending {
    fn enter(&mut self, pts: Option<u64>, now: Instant) {
        let Some(pts) = pts else { return };
        let duplicate = self.0.iter_mut().find(|(key, _)| *key == pts);
        let stamp = if let Some((_, stamp)) = duplicate {
            *stamp = None;
            None
        } else {
            Some(now)
        };
        if self.0.len() == IN_FLIGHT {
            self.0.pop_front();
        }
        self.0.push_back((pts, stamp));
    }

    fn leave(&mut self, pts: Option<u64>, now: Instant, time: &mut StageTime) -> Option<Instant> {
        let pts = pts?;
        let i = self.0.iter().position(|(key, _)| *key == pts)?;
        let start = self.0.remove(i)?.1?;
        add_time(time, now.checked_duration_since(start)?);
        Some(start)
    }
}

fn add_time(total: &mut StageTime, elapsed: Duration) {
    total.samples += 1;
    total.total_us += elapsed.as_micros() as u64;
}

#[derive(Default)]
pub(super) struct Measurements {
    pub(super) captured: u64,
    pub(super) totals: PipelineStats,
    segments: [Option<Segment>; 5],
    queued: Pending,
    converting: Pending,
    encoding: Pending,
    outputs: Pending,
}

impl Measurements {
    pub(super) fn first_frame_timeout(&self) -> String {
        let p = &self.totals;
        let stage = if self.captured == 0 {
            "the source produced no frames"
        } else if p.encoder_in == 0 {
            "captured frames did not reach the encoder"
        } else if p.encoder_out == 0 {
            "the encoder received frames and produced no output"
        } else {
            "encoded frames did not reach the GStreamer sink"
        };
        format!(
            "First frame timed out after four seconds: {stage} ({} captured, {} at encoder input, {} at encoder output).",
            self.captured, p.encoder_in, p.encoder_out
        )
    }

    fn observe(&mut self, stage: Stage, pts: Option<u64>, now: Instant, age: Option<Duration>) {
        match stage {
            Stage::Source => {
                self.captured += 1;
                if let Some(age) = age {
                    add_time(&mut self.totals.source_age, age);
                }
            }
            Stage::QueueIn => {
                self.totals.queue_in += 1;
                self.queued.enter(pts, now);
            }
            Stage::QueueOut => {
                self.totals.queue_out += 1;
                self.queued.leave(pts, now, &mut self.totals.queue_wait);
                self.converting.enter(pts, now);
            }
            Stage::EncoderIn => {
                self.totals.encoder_in += 1;
                self.converting.leave(pts, now, &mut self.totals.conversion);
                self.encoding.enter(pts, now);
            }
            Stage::EncoderOut => {
                self.totals.encoder_out += 1;
                self.encoding.leave(pts, now, &mut self.totals.encode);
                self.outputs.enter(pts, now);
            }
        }
    }

    pub(super) fn pulled(&mut self, pts: Option<u64>, now: Instant) -> Option<Instant> {
        self.outputs.leave(pts, now, &mut self.totals.output_wait)
    }

    pub(super) fn handed_off(&mut self, elapsed: Duration) {
        add_time(&mut self.totals.handoff_wait, elapsed);
    }
}

struct Probe {
    api: &'static Api,
    measurements: Shared,
    stage: Stage,
    #[cfg(all(windows, feature = "qa"))]
    wait_for_marker: bool,
}

unsafe extern "C" fn observe(pad: Obj, info: Obj, data: Obj) -> i32 {
    let probe = unsafe { &*data.cast::<Probe>() };
    let api = probe.api;
    // The public first field of GstPadProbeInfo is GstPadProbeType. This
    // combined probe observes serialized SEGMENT events before their buffers.
    let kind = unsafe { *info.cast::<u32>() };
    if kind & BUFFER == 0 {
        let event = unsafe { (api.gst_pad_probe_info_get_event)(info) };
        if !event.is_null()
            && unsafe { (api.gst_event_has_name)(event, c"GstEventSegment".as_ptr()) } != 0
        {
            let mut current = ptr::null_mut();
            unsafe { (api.gst_event_parse_segment)(event, &mut current) };
            let segment = NonNull::new(unsafe { (api.gst_segment_copy)(current) })
                .map(|ptr| Segment { api, ptr });
            let mut timing = probe.measurements.lock().unwrap();
            if timing.segments[probe.stage as usize].is_some() {
                // Timestamps can be reused after a new segment. Samples that
                // straddle renegotiation cannot be identified unambiguously.
                timing.queued.0.clear();
                timing.converting.0.clear();
                timing.encoding.0.clear();
                timing.outputs.0.clear();
            }
            timing.segments[probe.stage as usize] = segment;
        }
        return 1;
    }
    let now = Instant::now();
    let buffer = unsafe { (api.gst_pad_probe_info_get_buffer)(info) };
    if buffer.is_null() {
        return 1;
    }
    // Measure encoder output once per complete picture, not once per slice.
    #[cfg(all(windows, feature = "qa"))]
    if probe.wait_for_marker && !unsafe { (*buffer).ends_picture() } {
        return 1;
    }
    let pts = unsafe { (*buffer).pts };
    let running = if pts != u64::MAX && matches!(probe.stage, Stage::Source) {
        Object::new(api, unsafe { (api.gst_pad_get_parent_element)(pad) }).and_then(|parent| {
            let running = unsafe { (api.gst_element_get_current_running_time)(parent.raw()) };
            (running != u64::MAX).then_some(running)
        })
    } else {
        None
    };
    let mut timing = probe.measurements.lock().unwrap();
    // NVENC/x264 can add 1000 hours to encoded PTS while preserving running time.
    let running_pts = timing.segments[probe.stage as usize]
        .as_ref()
        .and_then(|seg| {
            if pts == u64::MAX {
                return None;
            }
            let key = unsafe { (api.gst_segment_to_running_time)(seg.ptr.as_ptr(), 3, pts) };
            (key != u64::MAX).then_some(key)
        });
    let age = running
        .zip(running_pts)
        .and_then(|(now, pts)| now.checked_sub(pts))
        .map(Duration::from_nanos);
    timing.observe(probe.stage, running_pts, now, age);
    1 // GST_PAD_PROBE_OK
}

const BUFFER: u32 = 1 << 4;
const EVENT_DOWNSTREAM: u32 = 1 << 6;

pub(super) fn install(
    source: &Object,
    queue: &Object,
    encoder: &Object,
    encoder_out: &Object,
    _subframes: bool,
) -> Result<Shared, String> {
    unsafe extern "C" fn release(data: Obj) {
        drop(unsafe { Box::from_raw(data.cast::<Probe>()) });
    }
    unsafe extern "C" fn overrun(_: Obj, data: Obj) {
        unsafe { &*data.cast::<Mutex<Measurements>>() }
            .lock()
            .unwrap()
            .totals
            .queue_overruns += 1;
    }
    unsafe extern "C" fn disconnect(data: Obj, _: Obj) {
        drop(unsafe { Arc::from_raw(data.cast::<Mutex<Measurements>>()) });
    }
    let shared = Shared::default();
    let source_out = source.pad()?;
    let queue_in = queue.pad_named(c"sink")?;
    let queue_out = queue.pad()?;
    let encoder_in = encoder.pad_named(c"sink")?;
    for (pad, stage) in [
        (&source_out, Stage::Source),
        (&queue_in, Stage::QueueIn),
        (&queue_out, Stage::QueueOut),
        (&encoder_in, Stage::EncoderIn),
        (encoder_out, Stage::EncoderOut),
    ] {
        let data = Box::into_raw(Box::new(Probe {
            api: pad.api,
            measurements: shared.clone(),
            stage,
            #[cfg(all(windows, feature = "qa"))]
            wait_for_marker: _subframes && matches!(stage, Stage::EncoderOut),
        }))
        .cast();
        if unsafe {
            (pad.api.gst_pad_add_probe)(
                pad.raw(),
                BUFFER | EVENT_DOWNSTREAM,
                observe,
                data,
                release,
            )
        } == 0
        {
            unsafe { release(data) };
            return Err("Could not observe the capture pipeline.".into());
        }
    }
    let data = Arc::into_raw(shared.clone()).cast_mut().cast();
    if let Err(err) = unsafe {
        queue
            .api
            .connect_queue_overrun(queue.raw(), overrun, data, disconnect)
    } {
        unsafe { disconnect(data, ptr::null_mut()) };
        return Err(err);
    }
    Ok(shared)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_frame_timeout_identifies_the_last_observed_stage() {
        let mut p = Measurements::default();
        let now = Instant::now();
        assert!(p.first_frame_timeout().contains("produced no frames"));
        p.observe(Stage::Source, Some(1), now, None);
        assert!(
            p.first_frame_timeout()
                .contains("did not reach the encoder")
        );
        p.observe(Stage::EncoderIn, Some(1), now, None);
        assert!(p.first_frame_timeout().contains("produced no output"));
        p.observe(Stage::EncoderOut, Some(1), now, None);
        assert!(p.first_frame_timeout().contains("GStreamer sink"));
    }

    #[test]
    fn stage_latency_matches_only_identifiable_frames_across_loss_and_reordering() {
        let mut p = Pending::default();
        let mut total = StageTime::default();
        let start = Instant::now();
        let ms = |n| start + Duration::from_millis(n);
        for i in 0..40 {
            p.enter(Some(i), ms(i));
        }
        assert_eq!(p.0.len(), IN_FLIGHT);
        assert_eq!(p.leave(Some(0), ms(50), &mut total), None);
        p.enter(Some(37), ms(40));
        assert_eq!(p.leave(Some(37), ms(51), &mut total), None);
        p.leave(Some(37), ms(52), &mut total);
        p.enter(None, ms(41));
        p.leave(None, ms(52), &mut total);
        assert_eq!(total.samples, 0);
        assert_eq!(p.leave(Some(39), ms(55), &mut total), Some(ms(39)));
        p.leave(Some(38), ms(56), &mut total);
        assert_eq!((total.samples, total.total_us), (2, 34_000));
    }
}
