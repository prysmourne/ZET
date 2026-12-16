//! System audio uses its own clock, capture thread and playout thread. Neither
//! the audio device nor a late audio packet can block video or input.
pub(super) mod device;
mod playout;

use opus::{Application, Bitrate, Channels, Encoder};
use serde::Serialize;
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self as sync, RecvTimeoutError},
    },
    thread,
    time::{Duration, Instant},
};
use tokio::sync::mpsc;
use webrtc::rtp::packet::Packet;

pub const RATE: u32 = 48_000;
pub const CHANNELS: u16 = 2;
pub const FRAMES: usize = 480;
pub const SAMPLES: usize = FRAMES * CHANNELS as usize;
pub const BITRATE_BPS: u32 = 128_000;
const PERIOD: Duration = Duration::from_millis(10);
const PREBUFFER: Duration = Duration::from_millis(20);
const MAX_AGE: Duration = Duration::from_millis(80);
const PLAYBACK_QUEUE: usize = 12;
// CBR makes the payload and the audio reservation in the link budget agree.
pub(crate) const PACKET_BYTES: usize = BITRATE_BPS as usize * FRAMES / (8 * RATE as usize);

fn encoder() -> Result<Encoder, opus::Error> {
    let mut encoder = Encoder::new(RATE, Channels::Stereo, Application::LowDelay)?;
    encoder.set_bitrate(Bitrate::Bits(BITRATE_BPS as i32))?;
    encoder.set_vbr(false)?;
    encoder.set_force_channels(Some(Channels::Stereo))?;
    Ok(encoder)
}

#[derive(Default)]
struct CaptureClock {
    start: Option<Instant>,
    blocks: u64,
}

impl CaptureClock {
    fn timestamp(&mut self, captured: Instant) -> u32 {
        let elapsed = captured.duration_since(*self.start.get_or_insert(captured));
        let wall_blocks = (elapsed.as_millis() / PERIOD.as_millis()) as u64;
        // Count actual samples across batched device callbacks. Some loopback
        // devices stop during digital silence; the next onset then needs a
        // current RTP timestamp, or the remote speaker will consider it late.
        if wall_blocks.saturating_sub(self.blocks) >= 2 {
            self.blocks = wall_blocks;
        }
        let stamp = (self.blocks as u32).wrapping_mul(FRAMES as u32);
        self.blocks += 1;
        stamp
    }
}

pub struct Encoded {
    pub timestamp: u32,
    pub payload: Vec<u8>,
    pub(crate) captured: Instant,
}

pub struct CaptureStream {
    receiver: mpsc::Receiver<Result<Encoded, String>>,
}

impl CaptureStream {
    pub fn start(synthetic: bool) -> Result<Self, String> {
        let (tx, receiver) = mpsc::channel(3);
        thread::Builder::new()
            .name("Zet system sound".into())
            .spawn(move || {
                if let Err(error) = capture(&tx, synthetic) {
                    let _ = tx.blocking_send(Err(error));
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(Self { receiver })
    }

    pub async fn recv(&mut self) -> Option<Result<Encoded, String>> {
        loop {
            let item = self.receiver.recv().await?;
            if !matches!(&item, Ok(block) if block.captured.elapsed() > MAX_AGE) {
                return Some(item);
            }
        }
    }
}

fn capture(tx: &mpsc::Sender<Result<Encoded, String>>, synthetic: bool) -> Result<(), String> {
    if tx.is_closed() {
        return Ok(());
    }
    let mut encoder = encoder().map_err(|e| e.to_string())?;
    let mut pcm = [0; SAMPLES];
    let mut clock = CaptureClock::default();
    #[cfg(any(test, feature = "qa"))]
    let mut next_tone = Instant::now();
    let mut source = if synthetic {
        #[cfg(not(any(test, feature = "qa")))]
        return Err("Synthetic sound is unavailable.".into());
        #[cfg(any(test, feature = "qa"))]
        {
            pcm = test_tone();
            None
        }
    } else {
        Some(device::Capture::open()?)
    };
    while !tx.is_closed() {
        if let Some(device) = &mut source {
            if !device.read(&mut pcm)? {
                continue;
            }
        } else {
            #[cfg(any(test, feature = "qa"))]
            {
                thread::sleep(next_tone.saturating_duration_since(Instant::now()));
                next_tone += PERIOD;
                if next_tone < Instant::now() {
                    next_tone = Instant::now() + PERIOD;
                }
            }
        }
        let now = Instant::now();
        let timestamp = clock.timestamp(now);
        if let Ok(slot) = tx.try_reserve() {
            let payload = encoder
                .encode_vec(&pcm, PACKET_BYTES)
                .map_err(|e| e.to_string())?;
            slot.send(Ok(Encoded {
                timestamp,
                payload,
                captured: now,
            }));
        }
    }
    Ok(())
}

#[derive(Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlaybackStats {
    pub received: u64,
    pub played: u64,
    pub concealed: u64,
    pub dropped: u64,
    pub error: Option<String>,
    #[cfg(any(test, feature = "qa"))]
    pub test_stereo_verified: bool,
}

#[derive(Default)]
struct Counters {
    received: AtomicU64,
    played: AtomicU64,
    concealed: AtomicU64,
    dropped: AtomicU64,
    stopped: AtomicBool,
    error: Mutex<Option<String>>,
    #[cfg(any(test, feature = "qa"))]
    verified: AtomicBool,
}

pub struct Playback {
    packets: sync::SyncSender<(Instant, Packet)>,
    stats: Arc<Counters>,
}

impl Playback {
    pub fn start() -> Result<Self, String> {
        let (packets, rx) = sync::sync_channel(PLAYBACK_QUEUE);
        let stats = Arc::<Counters>::default();
        let worker = Arc::clone(&stats);
        thread::Builder::new()
            .name("Zet game sound".into())
            .spawn(move || run_speaker(rx, &worker, Duration::from_secs(1), play))
            .map_err(|e| e.to_string())?;
        Ok(Self { packets, stats })
    }

    pub fn push(&self, packet: Packet) {
        self.stats.received.fetch_add(1, Ordering::Relaxed);
        if self.packets.try_send((Instant::now(), packet)).is_err() {
            self.stats.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn stats(&self) -> PlaybackStats {
        PlaybackStats {
            received: self.stats.received.load(Ordering::Relaxed),
            played: self.stats.played.load(Ordering::Relaxed),
            concealed: self.stats.concealed.load(Ordering::Relaxed),
            dropped: self.stats.dropped.load(Ordering::Relaxed),
            error: self.stats.error.lock().unwrap().clone(),
            #[cfg(any(test, feature = "qa"))]
            test_stereo_verified: self.stats.verified.load(Ordering::Relaxed),
        }
    }
}

impl Drop for Playback {
    fn drop(&mut self) {
        self.stats.stopped.store(true, Ordering::Release);
        // Dropping the sole sender also wakes a speaker waiting for its first packet.
    }
}

// Drain the packets already waiting at the speaker deadline before asking Opus
// to conceal a gap. Limit each pass so a busy sender cannot starve the device.
fn feed_playout(
    jitter: &mut playout::Jitter,
    packets: impl Iterator<Item = (Instant, Packet)>,
    now: Instant,
    stats: &Counters,
) -> Option<Instant> {
    let mut prime = None;
    let mut dropped = 0;
    for (received, packet) in packets.take(PLAYBACK_QUEUE) {
        if now.saturating_duration_since(received) > MAX_AGE {
            dropped += 1;
        } else if jitter.push(packet) {
            // Opening the output device may already have consumed the prebuffer.
            prime = Some((received + PREBUFFER).max(now));
        }
    }
    dropped += jitter.take_drops();
    if dropped != 0 {
        stats.dropped.fetch_add(dropped, Ordering::Relaxed);
    }
    prime
}

// A transient device error must not disconnect the receiver shared by both
// transports. Keep one worker and discard stale audio until the next attempt.
fn run_speaker(
    rx: sync::Receiver<(Instant, Packet)>,
    stats: &Counters,
    interval: Duration,
    mut run: impl FnMut(&sync::Receiver<(Instant, Packet)>, &Counters) -> Result<(), String>,
) {
    while let Err(error) = run(&rx, stats) {
        *stats.error.lock().unwrap() = Some(error);
        let retry = Instant::now() + interval;
        while let Some(wait) = retry.checked_duration_since(Instant::now()) {
            match rx.recv_timeout(wait) {
                Ok(_) => {
                    stats.dropped.fetch_add(1, Ordering::Relaxed);
                }
                Err(RecvTimeoutError::Disconnected) => return,
                Err(RecvTimeoutError::Timeout) => break,
            }
        }
    }
}

fn play(rx: &sync::Receiver<(Instant, Packet)>, stats: &Counters) -> Result<(), String> {
    if stats.stopped.load(Ordering::Acquire) {
        return Ok(());
    }
    #[cfg(feature = "qa")]
    let test_sink = std::env::var_os("ZET_QA_AUDIO_TONE").is_some();
    #[cfg(not(feature = "qa"))]
    let test_sink = false;
    let mut speaker = if test_sink {
        None
    } else {
        Some(device::Speaker::open()?)
    };
    let mut jitter = playout::Jitter::new().map_err(|e| e.to_string())?;
    stats.error.lock().unwrap().take();
    let mut deadline: Option<Instant> = None;
    let mut resume = None;
    let mut pcm = [0; SAMPLES];
    while !stats.stopped.load(Ordering::Acquire) {
        let now = Instant::now();
        if let Some(due) = deadline
            && now >= due
        {
            // After a stalled worker, collecting fresh packets is preferable to
            // dumping old audio onto the device in a burst.
            if now.duration_since(due) >= PREBUFFER {
                jitter.clear();
                stats
                    .dropped
                    .fetch_add(jitter.take_drops(), Ordering::Relaxed);
                deadline = None;
                continue;
            }
            if let Some(next) = feed_playout(&mut jitter, rx.try_iter(), now, stats) {
                deadline = Some(next);
                continue;
            }
            let result = jitter.render(&mut pcm).map_err(|e| e.to_string())?;
            if let Some(speaker) = &mut speaker {
                speaker.write(&pcm)?;
            }
            #[cfg(feature = "qa")]
            if test_sink && !stats.verified.load(Ordering::Relaxed) && verifies_tone(&pcm) {
                stats.verified.store(true, Ordering::Relaxed);
            }
            stats.played.fetch_add(1, Ordering::Relaxed);
            if result.concealed {
                stats.concealed.fetch_add(1, Ordering::Relaxed);
            }
            stats
                .dropped
                .fetch_add(jitter.take_drops(), Ordering::Relaxed);
            deadline = result.active.then_some(due + PERIOD);
            if !result.active {
                resume = Some(due + PERIOD);
            }
            continue;
        }
        let item = if let Some(due) = deadline {
            match rx.recv_timeout(due.saturating_duration_since(now)) {
                Ok(v) => v,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => break,
            }
        } else {
            match rx.recv() {
                Ok(v) => v,
                Err(_) => break,
            }
        };
        let now = Instant::now();
        if let Some(next) = feed_playout(&mut jitter, std::iter::once(item), now, stats) {
            deadline = Some(match (resume.take(), jitter.resume_after()) {
                (Some(at), Some(gap)) if now.saturating_duration_since(at) < MAX_AGE => {
                    (at + gap).clamp(now, next)
                }
                _ => next,
            });
        }
    }
    Ok(())
}

#[cfg(any(test, feature = "qa"))]
fn test_tone() -> [i16; SAMPLES] {
    std::array::from_fn(|i| {
        let hz = if i % 2 == 0 { 600. } else { 1200. };
        (6000. * (std::f64::consts::TAU * hz * (i / 2) as f64 / f64::from(RATE)).sin()) as i16
    })
}

#[cfg(any(test, feature = "qa"))]
fn verifies_tone(pcm: &[i16; SAMPLES]) -> bool {
    // The test tones contain whole cycles per 10 ms. Goertzel compares each
    // channel at both frequencies, independent of the encoder's phase delay.
    let power = |channel: usize, hz: f64| {
        let coefficient = 2. * (std::f64::consts::TAU * hz / f64::from(RATE)).cos();
        let (mut a, mut b) = (0., 0.);
        for pair in pcm.as_chunks::<2>().0 {
            (a, b) = (f64::from(pair[channel]) + coefficient * a - b, a);
        }
        a * a + b * b - coefficient * a * b
    };
    let (left, right) = (power(0, 600.), power(1, 1200.));
    left > 1e8 && right > 1e8 && left > 10. * power(0, 1200.) && right > 10. * power(1, 600.)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn speaker_reopens_with_the_same_channel_after_a_temporary_failure() {
        let (tx, rx) = sync::sync_channel(2);
        let stats = Counters::default();
        let mut calls = 0;
        run_speaker(rx, &stats, Duration::ZERO, |rx, stats| {
            calls += 1;
            if calls == 1 {
                return Err("unavailable".into());
            }
            assert_eq!(stats.error.lock().unwrap().as_deref(), Some("unavailable"));
            tx.try_send((Instant::now(), Packet::default())).unwrap();
            assert!(rx.try_recv().is_ok());
            Ok(())
        });
        assert_eq!(calls, 2);
    }

    #[test]
    fn speaker_startup_counts_towards_prebuffer_and_pending_audio_beats_concealment() {
        let mut enc = encoder().unwrap();
        let tone = test_tone();
        let mut packet = |stamp| {
            let mut p = Packet::default();
            p.header.timestamp = stamp;
            p.payload = enc.encode_vec(&tone, PACKET_BYTES).unwrap().into();
            p
        };
        let first = packet(0);
        let second = packet(FRAMES as u32);
        let stats = Counters::default();
        let start = Instant::now();
        let mut jitter = playout::Jitter::new().unwrap();
        let due = feed_playout(
            &mut jitter,
            std::iter::once((start, second)),
            start + PERIOD,
            &stats,
        );
        assert_eq!(due, Some(start + PREBUFFER));
        let (tx, rx) = sync::sync_channel(PLAYBACK_QUEUE);
        tx.send((start + PERIOD, first)).unwrap();
        assert_eq!(
            feed_playout(&mut jitter, rx.try_iter(), due.unwrap(), &stats),
            None
        );
        for _ in 0..2 {
            assert!(!jitter.render(&mut [0; SAMPLES]).unwrap().concealed);
        }
        jitter.clear();
        let ready = start + PREBUFFER + PERIOD;
        let onset = std::iter::once((start, packet(RATE)));
        assert_eq!(feed_playout(&mut jitter, onset, ready, &stats), Some(ready));
        assert_eq!(stats.dropped.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn capture_clock_preserves_device_batches_and_resumes_after_silence() {
        let start = Instant::now();
        let mut clock = CaptureClock::default();
        for (i, at) in [0, 0, 0, 30, 30, 30].into_iter().enumerate() {
            assert_eq!(
                clock.timestamp(start + Duration::from_millis(at)),
                (i * FRAMES) as u32
            );
        }
        assert_eq!(
            clock.timestamp(start + Duration::from_millis(100)),
            10 * FRAMES as u32
        );
    }
}
