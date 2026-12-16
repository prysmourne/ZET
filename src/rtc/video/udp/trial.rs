//! Only the synthetic QA process shares a monotonic clock across both peers.
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};

struct Trial {
    z1: bool,
    start: Option<Instant>,
    first_picture: Option<Duration>,
    first_present_ms: Option<f64>,
    startup: Vec<f64>,
    pending: HashMap<u32, (Instant, Instant)>,
    presenting: HashMap<u32, (Instant, Instant)>,
    capture_to_present: Vec<f64>,
    assembly_to_present: Vec<f64>,
    samples: Vec<f64>,
    audio_pending: HashMap<u32, Instant>,
    audio: Vec<f64>,
}

static TRIAL: OnceLock<Mutex<Trial>> = OnceLock::new();
const WARMUP: Duration = Duration::from_secs(4);

pub(crate) fn setup() -> Result<(), String> {
    TRIAL
        .set(Mutex::new(Trial {
            z1: false,
            start: None,
            first_picture: None,
            first_present_ms: None,
            startup: Vec::new(),
            pending: HashMap::new(),
            presenting: HashMap::new(),
            capture_to_present: Vec::new(),
            assembly_to_present: Vec::new(),
            samples: Vec::new(),
            audio_pending: HashMap::new(),
            audio: Vec::new(),
        }))
        .map_err(|_| "Only one QA trial per process is supported".into())
}

pub(crate) fn encoded(stamp: u32, captured: Instant, at: Option<Instant>) {
    if let (Some(trial), Some(at)) = (TRIAL.get(), at) {
        let mut trial = trial.lock().unwrap();
        trial.start.get_or_insert(at);
        trial.pending.insert(stamp, (captured, at));
    }
}

pub(crate) fn assembled(stamp: u32, z1: bool) {
    if let Some(trial) = TRIAL.get() {
        let now = Instant::now();
        let mut trial = trial.lock().unwrap();
        trial.z1 = z1;
        if let Some((captured, at)) = trial.pending.remove(&stamp)
            && let Some(start) = trial.start
        {
            // Count a missing initial IDR in time to first picture, but keep
            // warmup out of the steady-state network and display percentiles.
            trial.first_picture.get_or_insert(now.duration_since(start));
            let ms = now.duration_since(at).as_secs_f64() * 1000.;
            if at.saturating_duration_since(start) < WARMUP {
                trial.startup.push(ms);
            } else {
                trial.presenting.insert(stamp, (captured, now));
                trial.samples.push(ms);
            }
        }
    }
}

// Metal reports the actual presentation time. Subtract the time spent
// waiting for its callback, without assuming matching native/Rust epochs.
// Only the synthetic single-stream QA process pairs both ends by timestamp.
#[unsafe(no_mangle)]
extern "C" fn zet_qa_presented(stamp: u32, callback_age: f64) {
    let now = Instant::now();
    if let Some(trial) = TRIAL.get()
        && let Ok(mut trial) = trial.lock()
    {
        let until = |t| (now.saturating_duration_since(t).as_secs_f64() - callback_age) * 1000.;
        if trial.first_present_ms.is_none()
            && let Some(start) = trial.start
            && until(start) >= 0.
        {
            trial.first_present_ms = Some(until(start));
        }
        let Some((captured, assembled)) = trial.presenting.remove(&stamp) else {
            return;
        };
        let tail = until(assembled);
        if tail >= 0. {
            trial.capture_to_present.push(until(captured));
            trial.assembly_to_present.push(tail);
        }
    }
}

pub(crate) fn audio_captured(stamp: u32, at: Instant) {
    if let Some(trial) = TRIAL.get() {
        let mut trial = trial.lock().unwrap();
        if trial
            .start
            .is_some_and(|start| at.saturating_duration_since(start) >= WARMUP)
        {
            trial.audio_pending.insert(stamp, at);
        }
    }
}

pub(crate) fn audio_played(stamp: u32) {
    if let Some(trial) = TRIAL.get() {
        let now = Instant::now();
        let mut trial = trial.lock().unwrap();
        if let Some(at) = trial.audio_pending.remove(&stamp) {
            trial
                .audio
                .push(now.duration_since(at).as_secs_f64() * 1000.);
        }
    }
}

fn distribution(samples: &mut [f64]) -> Value {
    samples.sort_unstable_by(f64::total_cmp);
    let percentile = |p: usize| samples[(samples.len() * p).div_ceil(100) - 1];
    json!({ "p50": percentile(50), "p95": percentile(95), "p99": percentile(99) })
}

pub(crate) fn report() -> Result<Value, String> {
    let mut trial = TRIAL.get().unwrap().lock().unwrap();
    if trial.samples.is_empty() {
        return Err("Missing synthetic transport measurements".into());
    }
    let start = trial.start.unwrap();
    let pending = trial
        .pending
        .values()
        .filter(|(_, at)| at.saturating_duration_since(start) >= WARMUP)
        .count();
    let mut result = json!({
        "path": if trial.z1 {"Z1"} else {"WebRTC"},
        "frames": trial.samples.len(),
        "firstEncodeToFirstPictureMs": trial.first_picture.unwrap().as_secs_f64() * 1000.,
        "firstEncodeToPresentMs": trial.first_present_ms,
        "unmatchedAtShutdown": pending,
        "encodedToAssembledMs": distribution(&mut trial.samples),
    });
    if !trial.startup.is_empty() {
        result["startupFrames"] = json!(trial.startup.len());
        result["startupEncodedToAssembledMs"] = distribution(&mut trial.startup);
    }
    if !trial.capture_to_present.is_empty() {
        result["presentedOriginals"] = json!(trial.capture_to_present.len());
        result["captureToPresentMs"] = distribution(&mut trial.capture_to_present);
        result["assembledToPresentMs"] = distribution(&mut trial.assembly_to_present);
    }
    if !trial.audio.is_empty() {
        result["audioBlocks"] = json!(trial.audio.len());
        result["audioCaptureToPlayoutMs"] = distribution(&mut trial.audio);
    }
    Ok(result)
}
