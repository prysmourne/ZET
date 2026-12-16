//! Direct encrypted media. Only the short return path passes through the
//! fixed-port dispatcher. A slow picture never queues input, sound or a retry.
use super::{
    bitrate::QueueDelay,
    media::FeedbackSample,
    transport::{CompletedFrame, InputSink, Message, Pacer, SentFrame},
};
use crate::{
    capture::Frame,
    direct_media::batch,
    rtc::motion,
    video_repair::Protection,
    z1::{self, Link, MTU, PART, Part, QUEUE_GROWTH_US},
};
use std::{
    collections::VecDeque,
    io,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    sync::{Notify, mpsc},
    task::JoinHandle,
    time,
};

// Keep a short, timestamped probe window. Four missing replies on a nearby
// route are enough. Slow paths and the first probe get the full window.
const HEARTBEAT: Duration = Duration::from_millis(60);
const PROBES: usize = 16;
const PICTURE_TIMEOUT: Duration = Duration::from_millis(1200);
const RETRY_WINDOW: Duration = Duration::from_millis(100);
struct Health {
    ping: u32,
    pong: u32,
    sent: [Instant; PROBES],
    rtt_us: u32,
    confirmed: u32,
    last_picture: Instant,
    longest_write: Duration,
    last_packet: Instant,
}

impl Health {
    fn new(now: Instant) -> Self {
        Self {
            ping: 0,
            pong: 0,
            sent: [now; PROBES],
            rtt_us: 0,
            confirmed: 0,
            last_picture: now,
            longest_write: Duration::ZERO,
            last_packet: now,
        }
    }

    fn probe(&mut self, now: Instant, finished: u32, writing: Duration) -> Option<[u8; 8]> {
        let limit = if self.rtt_us == 0 {
            PROBES as u32
        } else {
            self.rtt_us
                .div_ceil(HEARTBEAT.as_micros() as u32 / 4)
                .clamp(4, PROBES as u32)
        };
        if self.ping.wrapping_sub(self.pong) >= limit {
            return None;
        }
        if finished <= self.confirmed {
            // A static screen is healthy.
            self.last_picture = now;
            self.last_packet = now;
            self.longest_write = Duration::ZERO;
        } else {
            // Losing one reference can leave several undecodable pictures
            // ahead of a slow recovery frame. Credit at most one paced write,
            // never a succession of them, and only while video still arrives.
            self.longest_write = self.longest_write.max(writing.min(PICTURE_TIMEOUT));
            if now.duration_since(self.last_packet) >= limit * HEARTBEAT
                || (finished - self.confirmed >= 4
                    && now.duration_since(self.last_picture)
                        >= PICTURE_TIMEOUT + self.longest_write)
            {
                return None;
            }
        }
        self.ping = self.ping.wrapping_add(1);
        self.sent[self.ping as usize % PROBES] = now;
        let mut data = [0; 8];
        data[..4].copy_from_slice(&self.ping.to_be_bytes());
        data[4..].copy_from_slice(&self.rtt_us.to_be_bytes());
        Some(data)
    }

    fn reply(&mut self, now: Instant, token: u32, frame: u32) -> bool {
        if self.ping.wrapping_sub(token) >= self.ping.wrapping_sub(self.pong) {
            return false;
        }
        self.pong = token;
        self.rtt_us = now
            .duration_since(self.sent[token as usize % PROBES])
            .as_micros()
            .clamp(1, u128::from(u32::MAX)) as u32;
        if frame > self.confirmed {
            self.confirmed = frame;
            self.longest_write = Duration::ZERO;
            self.last_picture = now;
            self.last_packet = now;
        }
        true
    }
}

// This clock operates on individual Z1 reports, before they are accumulated
// for the encoder. A first IDR can span many reports and even a rate cut.
#[derive(Default)]
struct PacketClock {
    base: u32,
    floor: Option<(Instant, u32)>,
    clear_rtt: Option<Instant>,
    previous: Option<(Instant, u32)>,
    burst: Option<(Instant, u32)>,
}

impl PacketClock {
    const FRESH: Duration = Duration::from_millis(100);

    fn reset(&mut self) {
        self.previous = None;
        self.burst = None;
    }

    fn pong(&mut self, now: Instant, rtt_us: u32) {
        let floor = self
            .floor
            .filter(|&(at, low)| now.duration_since(at) < Duration::from_secs(30) && low < rtt_us)
            .unwrap_or((now, rtt_us));
        self.floor = Some(floor);
        if rtt_us - floor.1 <= QUEUE_GROWTH_US as u32 {
            self.clear_rtt = Some(now);
        } else {
            self.clear_rtt = None;
            self.reset();
        }
    }

    fn report(&mut self, now: Instant, growth: i32, lost: u32, rate: u32) {
        if lost != 0 || growth == i32::MIN || i64::from(growth) > QUEUE_GROWTH_US {
            self.reset();
        } else if rate != 0 {
            // A report without a measurable packet train cannot renew evidence.
            self.burst = self
                .previous
                .filter(|&(at, _)| now.duration_since(at) < Self::FRESH)
                .map(|(at, previous)| (at, QueueDelay::burst_budget(rate, previous)));
            self.previous = Some((now, rate));
        }
    }

    fn capacity(&self, now: Instant) -> u32 {
        if let Some((oldest, burst)) = self.burst
            && now.duration_since(oldest) < Self::FRESH
            && self
                .clear_rtt
                .is_some_and(|at| now.duration_since(at) < 2 * HEARTBEAT)
        {
            burst
        } else {
            0
        }
    }

    fn rate(&self, now: Instant) -> u32 {
        // The pacer adds 25% for wire overhead. Apply it only once.
        // Cap acceleration even for coalesced reads. The byte credit
        // is bounded independently by Pacer::at_rate.
        (self.capacity(now) / 5 * 4).clamp(self.base, self.base.saturating_mul(6))
    }
}

#[derive(Default)]
struct Reports {
    clock: PacketClock,
    sample: FeedbackSample,
    rtt_us: u32,
    last_pong: Option<Instant>,
    forward_us: i64,
    rising: bool,
    received: u64,
    lost: u64,
}

impl Reports {
    fn pong(&mut self, now: Instant, rtt_us: u32) {
        self.clock.pong(now, rtt_us);
        // A small overload may add only 1 ms per 25 ms report. Require
        // two consecutive heartbeats with both rising forward delay and
        // rising RTT. A slow return path alone must not reduce quality.
        let growth = std::mem::take(&mut self.forward_us);
        let rising = self
            .last_pong
            .replace(now)
            .is_some_and(|at| now.duration_since(at) < 2 * HEARTBEAT)
            && rtt_us > self.rtt_us.saturating_add(1_000)
            && growth > 1_000;
        if rising
            && self.rising
            && self
                .clock
                .floor
                .is_some_and(|(_, low)| rtt_us - low > 15_000)
        {
            self.sample.sustained_delay = true;
        }
        self.rising = rising;
        self.rtt_us = rtt_us;
    }

    fn add(&mut self, data: &[u8], now: Instant) -> bool {
        let Ok(raw) = <&[u8; 16]>::try_from(data) else {
            return false;
        };
        let received = u32::from_be_bytes(raw[..4].try_into().unwrap());
        let lost = u32::from_be_bytes(raw[4..8].try_into().unwrap());
        if received == 0 && lost == 0 {
            return false;
        }
        let growth = i32::from_be_bytes(raw[8..12].try_into().unwrap());
        let rate = u32::from_be_bytes(raw[12..].try_into().unwrap());
        self.clock.report(now, growth, lost, rate);
        let sample = &mut self.sample;
        sample.received = sample.received.saturating_add(received);
        sample.lost = sample.lost.saturating_add(lost);
        if growth != i32::MIN {
            sample.growth_us = Some(sample.growth_us.unwrap_or(0) + i64::from(growth));
            // Opposite changes in one merged sample can cancel. Preserve
            // the peak so a drain-only rate never promotes a burst.
            sample.peak_growth_us = sample.peak_growth_us.max(growth);
            self.forward_us += i64::from(growth);
        }
        sample.delivery_bps = rate;
        self.received += u64::from(received);
        self.lost += u64::from(lost);
        // Let two early rising reports reach the controller individually
        // instead of waiting up to another 25 ms and merging them.
        i64::from(growth) > QUEUE_GROWTH_US
    }
}

struct Picture {
    base: Part,
    data: Vec<u8>,
    sent: AtomicUsize,
}

struct Recent {
    picture: Arc<Picture>,
    last: Instant,
    retried: Vec<bool>,
}

#[derive(Default)]
struct History {
    frames: VecDeque<Recent>,
    bytes: usize,
    finished: u32,
    reminded: u32,
    retries: Repair,
    debt: usize,
}

impl History {
    fn writing_for(&self, now: Instant) -> Duration {
        // Only the newest entry can be in flight. Its timestamp is set
        // before transmission and updated when the write completes.
        self.frames
            .back()
            .filter(|entry| entry.picture.base.frame > self.finished)
            .map_or(Duration::ZERO, |entry| now.duration_since(entry.last))
    }

    fn remember(&mut self, picture: Arc<Picture>, now: Instant) {
        while self.frames.front().is_some_and(|p| {
            self.frames.len() >= 24
                || self.bytes + picture.data.len() > z1::MAX_AU
                || now.duration_since(p.last) > RETRY_WINDOW
        }) {
            self.bytes -= self.frames.pop_front().unwrap().picture.data.len();
        }
        self.bytes += picture.data.len();
        self.frames.push_back(Recent {
            picture,
            last: now,
            retried: Vec::new(),
        });
    }

    // If a static desktop loses its only update, no subsequent picture
    // will expose the gap. A pong for a probe sent after that update is
    // positive evidence. Reannounce its extent once, while it can be retried.
    fn idle_end(&mut self, now: Instant, probe: Instant, confirmed: u32) -> Option<Part> {
        if self.finished <= confirmed || self.reminded == self.finished {
            return None;
        }
        let entry = self.frames.back()?;
        if entry.picture.base.frame != self.finished
            || entry.last > probe
            || now.duration_since(entry.last) > RETRY_WINDOW
        {
            return None;
        }
        let index = entry.picture.sent.load(Ordering::Acquire).checked_sub(1)?;
        self.reminded = self.finished;
        Some(Part {
            index: index as u16,
            ..entry.picture.base
        })
    }

    fn retry(&mut self, link: &Link, data: &[u8]) {
        let Some((id, missing)) = data.split_first_chunk::<4>() else {
            return;
        };
        let id = u32::from_be_bytes(*id);
        let Some(entry) = self
            .frames
            .iter_mut()
            .rev()
            .find(|f| f.picture.base.frame == id)
        else {
            return;
        };
        let picture = &entry.picture;
        let sent = picture.sent.load(Ordering::Acquire);
        if !missing.len().is_multiple_of(2)
            || missing.len() > 2 * z1::MAX_NACK
            || (sent == picture.data.len().div_ceil(PART) && entry.last.elapsed() > RETRY_WINDOW)
        {
            return;
        }
        let mut packet = [0; MTU];
        for &pair in missing.as_chunks::<2>().0 {
            let index = u16::from_be_bytes(pair);
            let i = usize::from(index);
            if i >= sent {
                continue;
            }
            if entry.retried.is_empty() {
                entry
                    .retried
                    .resize(picture.data.len().div_ceil(PART), false);
            }
            if entry.retried[i] {
                continue;
            }
            let bytes = &picture.data[i * PART..picture.data.len().min((i + 1) * PART)];
            let header = Part {
                index,
                ..picture.base
            }
            .header();
            let size = bytes.len() + z1::OVERHEAD + z1::PART_HEADER + 48;
            if self.retries.allow(size, Instant::now())
                && let Ok(n) = link.tx.seal_parts(z1::RESEND, &header, bytes, &mut packet)
                && link.socket.try_send_to(&packet[..n], link.peer).is_ok()
            {
                entry.retried[i] = true;
                self.debt += size;
            }
        }
    }
}

#[derive(Default)]
struct Repair {
    rate: u32,
    credit: f64,
    last: Option<Instant>,
    sent: u64,
    bytes: u64,
    skipped: u64,
}

impl Repair {
    fn refill(&mut self, now: Instant) {
        let rate = f64::from(self.rate) / 8.;
        let cap = (rate * 0.05).max((2 * (MTU + 48)) as f64);
        self.credit = self.last.map_or(cap, |t| {
            (self.credit + now.duration_since(t).as_secs_f64() * rate).min(cap)
        });
        self.last = Some(now);
    }

    fn allow(&mut self, size: usize, now: Instant) -> bool {
        self.refill(now);
        if self.credit < size as f64 || self.rate == 0 {
            self.skipped += 1;
            return false;
        }
        self.credit -= size as f64;
        true
    }

    // Cover the whole group with one parity when only one fits. Sending
    // just the even lane leaves half the picture completely unprotected.
    fn lanes(&mut self, mode: Protection, parts: usize, now: Instant) -> usize {
        if mode == Protection::Strong && parts >= 4 {
            self.refill(now);
            if self.credit >= (2 * (MTU + 48)) as f64 {
                return 2;
            }
        }
        1
    }
}

pub(super) struct Sender {
    pub link: Arc<Link>,
    pub pressure: Arc<Notify>,
    reports: Arc<Mutex<Reports>>,
    history: Arc<Mutex<History>>,
    repair: Arc<Mutex<Repair>>,
    worker: JoinHandle<()>,
    origin: Instant,
    codec: crate::video_codec::VideoCodec,
    id: u32,
    prefix: Vec<u8>,
}

impl Sender {
    pub fn new(
        link: Arc<Link>,
        mut rx: z1::Open,
        mut inbox: mpsc::Receiver<z1::Incoming>,
        position: Arc<Mutex<motion::Receiver>>,
        input: InputSink,
        codec: crate::video_codec::VideoCodec,
    ) -> Self {
        let reports = Arc::new(Mutex::new(Reports::default()));
        let history = Arc::new(Mutex::new(History::default()));
        let pressure = Arc::new(Notify::new());
        let wake = pressure.clone();
        let (path, feedback, recent) = (link.clone(), reports.clone(), history.clone());
        let worker = tokio::spawn(async move {
            let mut beat = time::interval(HEARTBEAT);
            beat.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
            let mut health = Health::new(Instant::now());
            while path.active() {
                tokio::select! {
                    _ = beat.tick() => {
                        let ping = {
                            let history = recent.lock().unwrap();
                            let now = Instant::now();
                            health.probe(now, history.finished, history.writing_for(now))
                        };
                        let Some(ping) = ping else { break };
                        let _ = path.try_send(z1::PING, &ping);
                    }
                    item = inbox.recv() => {
                        let Some(mut item) = item else { break };
                        if item.peer != path.peer { continue; }
                        let Some((kind, data)) = rx.open(&mut item.bytes[..item.size]) else { continue };
                        match kind {
                            z1::MOTION => {
                                if let Some((grant, epoch, sample)) = motion::decode(data) {
                                    position.lock().unwrap().motion(grant, epoch, sample, |e| input(grant, e));
                                }
                            }
                            z1::BOUNDARY => {
                                if let Ok(Message::MotionEnd {grant, epoch, sample, event}) = serde_json::from_slice(data) {
                                    position.lock().unwrap().end(grant, epoch, sample, event, |e| input(grant, e));
                                }
                            }
                            z1::PONG if data.len() == 8 => {
                                let token = u32::from_be_bytes(data[..4].try_into().unwrap());
                                let frame = u32::from_be_bytes(data[4..].try_into().unwrap());
                                let now = Instant::now();
                                if health.reply(now, token, frame) {
                                    feedback.lock().unwrap().pong(now, health.rtt_us);
                                    let at = health.sent[token as usize % PROBES];
                                    let mut recent = recent.lock().unwrap();
                                    if let Some(end) = recent.idle_end(now, at, health.confirmed)
                                        && path.try_send(z1::END, &end.header()).is_ok()
                                    {
                                        recent.debt += z1::PART_HEADER + z1::OVERHEAD + 48;
                                    }
                                }
                            }
                            z1::FEEDBACK => {
                                let now = Instant::now();
                                if data.len() == 16 && data[..4] != [0;4] {
                                    health.last_packet = now;
                                }
                                if feedback.lock().unwrap().add(data, now) {
                                    wake.notify_one();
                                }
                            }
                            z1::PRESSURE if data.len() == 4 => {
                                let rate = u32::from_be_bytes(data.try_into().unwrap());
                                if rate != 0 {
                                    let mut reports = feedback.lock().unwrap();
                                    reports.clock.reset();
                                    reports.sample.pressure_bps = Some(rate);
                                    wake.notify_one();
                                }
                            }
                            z1::NACK => recent.lock().unwrap().retry(&path, data),
                            _ => {}
                        }
                    }
                }
            }
            path.stop();
        });
        Self {
            link,
            reports,
            history,
            pressure,
            worker,
            origin: Instant::now(),
            codec,
            id: 0,
            repair: Default::default(),
            prefix: Vec::new(),
        }
    }

    pub fn in_picture(&self) -> bool {
        !self.prefix.is_empty()
    }

    pub fn rtt_ms(&self) -> Option<f64> {
        let us = self.reports.lock().unwrap().rtt_us;
        (us > 0).then(|| f64::from(us) / 1000.)
    }

    pub fn capacity(&self, now: Instant) -> u32 {
        self.reports.lock().unwrap().clock.capacity(now)
    }

    pub fn take_feedback(&self) -> FeedbackSample {
        std::mem::take(&mut self.reports.lock().unwrap().sample)
    }

    pub fn take_loss(&self) -> Option<f64> {
        let mut reports = self.reports.lock().unwrap();
        let delivered = std::mem::take(&mut reports.received);
        let lost = std::mem::take(&mut reports.lost);
        (delivered + lost != 0).then(|| lost as f64 / (delivered + lost) as f64)
    }

    pub fn limit_in_flight(&self, bps: u32) {
        {
            let mut reports = self.reports.lock().unwrap();
            reports.clock.base = reports.clock.base.min(bps);
            reports.clock.reset();
        }
        let mut recent = self.history.lock().unwrap();
        recent.retries.rate = recent.retries.rate.min(bps / 20);
    }

    pub fn set_rate(&self, bps: u32) {
        self.repair.lock().unwrap().rate = bps;
    }

    pub fn totals(&self) -> (u64, u64, u64) {
        let r = self.repair.lock().unwrap();
        (r.sent, r.bytes, r.skipped)
    }

    pub fn send(
        &mut self,
        mut frame: Frame,
        stamp: u32,
        pacer: Pacer,
        bps: u32,
        mode: Protection,
    ) -> Result<JoinHandle<Result<SentFrame, String>>, String> {
        if self.prefix.len() + frame.annex_b.len() > z1::MAX_AU {
            return Err("The encoded picture exceeds the Z1 size limit.".into());
        }
        // Some encoders deliver an access unit in slices. Z1 declares its full
        // size in every packet, so never advertise a prefix as a complete picture.
        if !self.prefix.is_empty() || !frame.end_of_picture {
            self.prefix.append(&mut frame.annex_b);
            if !frame.end_of_picture {
                return Ok(tokio::spawn(async move {
                    Ok(SentFrame {
                        end_of_picture: false,
                        packets: 0,
                        pacer,
                        completed: Some(CompletedFrame {
                            bytes: 0,
                            work: Duration::ZERO,
                            pacer_wait: Duration::ZERO,
                            encoded_to_last_rtp: None,
                        }),
                    })
                }));
            }
            frame.annex_b = std::mem::take(&mut self.prefix);
        }
        let mode = if mode == Protection::Reference
            && !crate::rtc::payload::annex_b(&frame.annex_b).is_some_and(|mut nals| {
                nals.any(|nal| crate::video_repair::reference_payload(nal, self.codec))
            }) {
            Protection::Off
        } else {
            mode
        };
        self.id = self
            .id
            .checked_add(1)
            .filter(|&n| n < u32::MAX)
            .ok_or("Z1 picture limit reached")?;
        let base = Part {
            frame: self.id,
            index: 0,
            timestamp: stamp,
            bytes: frame.annex_b.len() as u32,
            sent_us: 0,
            group: 0,
        };
        let picture = Arc::new(Picture {
            base,
            data: frame.annex_b,
            sent: AtomicUsize::new(0),
        });
        let (link, history, repair, origin) = (
            self.link.clone(),
            self.history.clone(),
            self.repair.clone(),
            self.origin,
        );
        // The stream loop owns the single outstanding write. A rate cut
        // while it is paced must apply before the next burst, even on an IDR.
        let reports = self.reports.clone();
        reports.lock().unwrap().clock.base = bps;
        let mut pacer = pacer;
        {
            let mut recent = history.lock().unwrap();
            let now = Instant::now();
            recent.remember(picture.clone(), now);
            // Bound requested retransmissions independently of the size of
            // an incoming NACK. Charge successful retries to the packet clock.
            recent.retries.rate = bps / 20;
            if recent.debt > 0 {
                pacer.charge(now, bps, std::mem::take(&mut recent.debt));
            }
        }
        #[cfg(all(feature = "qa", target_os = "macos"))]
        crate::rtc::udp::encoded(stamp, frame.captured_at, frame.encoded_at);
        Ok(tokio::spawn(async move {
            let mut job = Write {
                link,
                repair,
                origin,
                pacer,
                reports,
                bps,
                mode,
                wait: Duration::ZERO,
                work: Duration::ZERO,
            };
            let result = job.transmit(&picture).await;
            {
                let mut history = history.lock().unwrap();
                if let Some(last) = history.frames.back_mut() {
                    last.last = Instant::now();
                }
                if result.is_ok() {
                    history.finished = base.frame;
                }
            }
            if result.is_err() {
                job.link.stop();
            }
            Ok(SentFrame {
                end_of_picture: true,
                packets: picture.sent.load(Ordering::Relaxed) as u64,
                pacer: job.pacer,
                completed: result.ok().map(|()| CompletedFrame {
                    bytes: u64::from(base.bytes),
                    work: job.work,
                    pacer_wait: job.wait,
                    encoded_to_last_rtp: frame.encoded_at.map(|t| t.elapsed()),
                }),
            })
        }))
    }
}

impl Drop for Sender {
    fn drop(&mut self) {
        self.link.stop();
        self.worker.abort();
    }
}

struct Write {
    link: Arc<Link>,
    repair: Arc<Mutex<Repair>>,
    origin: Instant,
    pacer: Pacer,
    reports: Arc<Mutex<Reports>>,
    bps: u32,
    mode: Protection,
    wait: Duration,
    work: Duration,
}

impl Write {
    async fn transmit(&mut self, picture: &Picture) -> io::Result<()> {
        let mut batch = [[0; MTU]; batch::LIMIT];
        let mut lengths = [0; batch::LIMIT];
        let mut batching = self.link.batching.load(Ordering::Relaxed);
        let count = picture.data.len().div_ceil(PART);
        let mut index = 0;
        let mut hinted = false;
        let mut next_train = Instant::now();
        // Size repair groups at the base rate, before any acceleration.
        // Balance the groups so the final few packets do not need another
        // full pair of parity packets just to cover a tiny tail.
        let limit = (u64::from(self.bps) * 5 / 4 * 16 / (8_000 * (MTU as u64 + 48))) as usize;
        let groups = count.div_ceil(limit.clamp(2, 16));
        let span = count.div_ceil(groups.max(1));
        while index < count {
            let start = Instant::now();
            if !self.link.active() {
                return Err(io::Error::other("Z1 link closed"));
            }
            let (base, rate) = {
                let reports = self.reports.lock().unwrap();
                (reports.clock.base, reports.clock.rate(start))
            };
            let pace = self.pacer.at_rate(base, rate);
            let deadline = pace.deadline();
            if deadline > start {
                time::sleep_until(deadline.into()).await;
                self.wait += start.elapsed();
                continue;
            }
            let mut allowance = pace.allowance(start, rate);
            // After a cut, an evenly paced run of single packets hides any
            // increase in capacity. Group four real packets (three measured
            // intervals) at most once per 20 ms within a large picture.
            // Their full wire charge must fit 10 ms of the packet clock.
            const TRAIN: usize = 4 * (MTU + 48);
            let probe = start >= next_train && count - index >= 4;
            // Account for up to two interleaved parity lanes. Without
            // protected probes the sender could spend the entire recovery
            // interval emitting singles, blind to a reopened route.
            let train_cost = if self.mode == Protection::Off {
                TRAIN
            } else {
                TRAIN + 2 * (MTU + 48)
            };
            let pair = probe && rate < (train_cost * 8 * 100 * 4 / 5) as u32;
            if probe {
                // A full train cannot fit at the bottom of the rate ladder.
                // Two adjacent originals expose spare bandwidth without padding.
                allowance = allowance.max(if pair { TRAIN / 2 } else { TRAIN });
                next_train = start + Duration::from_millis(20);
            }
            let mut bytes = 0;
            let mut queued = 0;
            while index < count && bytes < allowance {
                let part = Part {
                    index: index as u16,
                    sent_us: self.origin.elapsed().as_micros() as u32,
                    // Below this clock, serializing a data/repair pair can
                    // consume most of a 16 ms recovery window.
                    group: if (rate < 1_600_000 && index + 1 < count) || (pair && bytes == 0) {
                        z1::PACED_CONTINUATION
                    } else if count - index <= 3
                        && bytes + (count - index - 1) * (MTU + 48) < allowance
                        && self.mode == Protection::Off
                    {
                        (count - index - 1) as u8
                    } else {
                        0
                    },
                    ..picture.base
                };
                hinted |= matches!(part.group, 1..=2);
                let end = (index + 1) * PART;
                let payload = &picture.data[index * PART..end.min(picture.data.len())];
                let kind = if index + 1 == count {
                    z1::LAST
                } else {
                    z1::VIDEO
                };
                let n =
                    self.link
                        .tx
                        .seal_parts(kind, &part.header(), payload, &mut batch[queued])?;
                lengths[queued] = n;
                queued += 1;
                bytes += n + 48;
                index += 1;
                let repair_due =
                    self.mode != Protection::Off && (index.is_multiple_of(span) || index == count);
                // Never wait for additional data, cross a pacing deadline or
                // put repair ahead of the originals it protects.
                if batching
                    && queued < batch::LIMIT
                    && !repair_due
                    && bytes < allowance
                    && index < count
                {
                    continue;
                }
                let socket = &self.link.socket;
                let sent = batch::prefix(
                    socket,
                    self.link.peer,
                    batch.as_flattened(),
                    &lengths[..queued],
                    &mut batching,
                )
                .await;
                for i in sent..queued {
                    let packet = &batch[i][..lengths[i]];
                    match socket.try_send_to(packet, self.link.peer) {
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            socket.send_to(packet, self.link.peer).await?;
                        }
                        result => {
                            result?;
                        }
                    }
                }
                queued = 0;
                picture.sent.store(index, Ordering::Release);
                if repair_due {
                    let first = (index - 1) / span * span;
                    let mut repair = self.repair.lock().unwrap();
                    let step = repair.lanes(self.mode, index - first, Instant::now());
                    for lane in 0..step {
                        bytes += self.protect(
                            &mut repair,
                            picture,
                            first + lane,
                            index,
                            step,
                            &mut batch[0],
                        );
                    }
                }
            }
            if index == count && !hinted {
                // A tail sent in its own paced burst cannot be announced by
                // the preceding datagram. Confirm completion only after send.
                let end = Part {
                    index: (count - 1) as u16,
                    ..picture.base
                }
                .header();
                if self.link.try_send(z1::END, &end).is_ok() {
                    bytes += end.len() + z1::OVERHEAD + 48;
                }
            }
            self.work += start.elapsed();
            self.pacer.charge(start, rate, bytes);
        }
        self.link.batching.store(batching, Ordering::Relaxed);
        Ok(())
    }

    fn protect(
        &self,
        repair: &mut Repair,
        picture: &Picture,
        from: usize,
        end: usize,
        step: usize,
        packet: &mut [u8; MTU],
    ) -> usize {
        let len = (picture.data.len() - from * PART).min(PART);
        let size = len + z1::PART_HEADER + z1::OVERHEAD + 48;
        if !repair.allow(size, Instant::now()) {
            return 0;
        }
        let mut parity = [0; PART];
        for i in (from..end).step_by(step) {
            z1::xor(
                &mut parity,
                &picture.data[i * PART..((i + 1) * PART).min(picture.data.len())],
            );
        }
        let header = Part {
            index: from as u16,
            group: (end - from) as u8 | if step == 2 { 0x80 } else { 0 },
            ..picture.base
        }
        .header();
        if let Ok(n) = self
            .link
            .tx
            .seal_parts(z1::PARITY, &header, &parity[..len], packet)
            && self
                .link
                .socket
                .try_send_to(&packet[..n], self.link.peer)
                .is_ok()
        {
            repair.sent += 1;
            repair.bytes += size as u64;
            size
        } else {
            repair.skipped += 1;
            0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gradual_delay_requires_correlated_forward_and_round_trip_growth() {
        let t = Instant::now();
        let mut data = [0; 16];
        data[..4].copy_from_slice(&12_u32.to_be_bytes());
        for (growth, at, rtt, expected) in [
            (1_200_i32, 2, 26_000, true),
            (0, 2, 26_000, false),
            (1_200, 2, 23_000, false),
            (1_200, 2, 13_000, false),
            (1_200, 4, 26_000, false),
        ] {
            let mut reports = Reports::default();
            reports.pong(t, 10_000);
            data[8..12].copy_from_slice(&growth.to_be_bytes());
            for (i, us) in [(1, 23_000), (at, rtt)] {
                let now = t + HEARTBEAT * i;
                for _ in 0..2 {
                    reports.add(&data, now);
                    assert!(!std::mem::take(&mut reports.sample).sustained_delay);
                }
                reports.pong(now, us);
            }
            assert_eq!(reports.sample.sustained_delay, expected);
        }
    }

    #[test]
    fn a_drain_measurement_cannot_raise_capacity_when_reports_merge() {
        let t = Instant::now();
        let mut data = [0; 16];
        data[..4].copy_from_slice(&12_u32.to_be_bytes());
        data[12..].copy_from_slice(&80_000_000_u32.to_be_bytes());
        for changes in [
            [0_i32, -8_600, 8_600],
            [0, 8_600, -8_600],
            [-8_600, 8_600, 0],
        ] {
            let mut reports = Reports::default();
            let mut queue = QueueDelay::default();
            data[8..12].fill(0);
            reports.add(&data, t);
            queue.timing(t, &std::mem::take(&mut reports.sample), 8_000_000);
            for growth in changes {
                data[8..12].copy_from_slice(&growth.to_be_bytes());
                assert_eq!(reports.add(&data, t), growth > 5_000);
            }
            assert_eq!(reports.sample.growth_us, Some(0));
            assert_eq!(queue.timing(t, &reports.sample, 8_000_000), None);
            assert_eq!(queue.burst_rate(t), 0);
            assert!(!queue.clean_interval());
        }
    }

    #[test]
    fn packet_clock_uses_two_clean_trains_and_recent_media_rtt() {
        let t = Instant::now();
        let mut clock = PacketClock {
            base: 8_000_000,
            ..Default::default()
        };
        clock.pong(t, 8_000);
        clock.report(t, 0, 0, 20_000_000);
        assert_eq!(clock.rate(t), clock.base);
        let now = t + Duration::from_millis(10);
        clock.report(now, 0, 0, 100_000_000);
        assert_eq!(clock.rate(now), 12_800_000);
        assert_eq!(clock.capacity(now), 16_000_000);
        clock.report(now + HEARTBEAT, 0, 0, 0);
        assert_eq!(clock.rate(t + PacketClock::FRESH), clock.base);
        assert_eq!(clock.capacity(t + PacketClock::FRESH), 0);
        assert_eq!(clock.rate(now + PacketClock::FRESH), clock.base);
        clock.report(now + PacketClock::FRESH, 0, 0, 100_000_000);
        clock.report(t + 2 * HEARTBEAT, 0, 0, 100_000_000);
        assert_eq!(clock.rate(t + 2 * HEARTBEAT), clock.base);
        clock.pong(t + 2 * HEARTBEAT, 8_100);
        assert_eq!(clock.rate(t + 2 * HEARTBEAT), 6 * clock.base);
        clock.pong(t + 3 * HEARTBEAT, 19_000);
        assert_eq!(clock.rate(t + 3 * HEARTBEAT), clock.base);
    }

    #[test]
    fn loss_or_delay_revokes_acceleration_in_the_middle_of_a_picture() {
        let t = Instant::now();
        for (growth, lost) in [(0, 1), (6_000, 0), (i32::MIN, 0)] {
            let mut clock = PacketClock {
                base: 8_000_000,
                ..Default::default()
            };
            clock.pong(t, 8_000);
            clock.report(t, 0, 0, 100_000_000);
            clock.report(t, 0, 0, 100_000_000);
            assert!(clock.rate(t) > clock.base);
            clock.report(t, growth, lost, 100_000_000);
            assert_eq!(clock.rate(t), clock.base);
            clock.report(t, 0, 0, 100_000_000);
            assert_eq!(clock.rate(t), clock.base);
        }
    }

    #[test]
    fn parity_covers_the_group_even_when_only_one_lane_fits() {
        let now = Instant::now();
        let mut repair = Repair {
            rate: 100_000,
            ..Default::default()
        };
        assert_eq!(repair.lanes(Protection::Strong, 10, now), 2);
        assert!(repair.allow(MTU + 48, now));
        assert_eq!(repair.lanes(Protection::Strong, 10, now), 1);
        assert!(repair.allow(MTU + 48, now));
        assert!(!repair.allow(MTU + 48, now));
        let refilled = now + Duration::from_secs(1);
        assert_eq!(repair.lanes(Protection::Strong, 10, refilled), 2);
        assert_eq!(repair.lanes(Protection::Reference, 10, refilled), 1);
    }

    #[test]
    fn only_a_lagging_pong_after_the_final_update_reannounces_its_extent() {
        let start = Instant::now();
        let finished = start + Duration::from_millis(10);
        let mut history = History::default();
        history.remember(
            Arc::new(Picture {
                base: Part {
                    frame: 3,
                    index: 0,
                    timestamp: 4500,
                    bytes: PART as u32 + 1,
                    sent_us: 0,
                    group: 0,
                },
                data: vec![0; PART + 1],
                sent: AtomicUsize::new(2),
            }),
            finished,
        );
        let reply = start + Duration::from_millis(70);
        let probe = start + HEARTBEAT;
        assert_eq!(history.writing_for(reply), reply - finished);
        assert!(history.idle_end(reply, probe, 2).is_none());
        history.finished = 3;
        assert_eq!(history.writing_for(reply), Duration::ZERO);
        assert!(history.idle_end(reply, start, 2).is_none());
        assert!(history.idle_end(reply, probe, 3).is_none());
        let end = history.idle_end(reply, probe, 2).unwrap();
        assert_eq!((end.frame, end.index, end.timestamp), (3, 1, 4500));
        assert!(history.idle_end(reply, probe, 2).is_none());
    }

    #[test]
    fn probe_loss_allows_discovery_and_adapts_to_the_measured_route() {
        let start = Instant::now();
        for (rtt, limit) in [(0, 16), (9, 4), (105, 7), (260, 16)] {
            let mut health = Health::new(start);
            let delay = Duration::from_millis(rtt);
            if rtt != 0 {
                health.probe(start, 0, Duration::ZERO).unwrap();
                health.reply(start + delay, 1, 0);
            }
            for n in 0..limit {
                health
                    .probe(start + delay + HEARTBEAT * n, 0, Duration::ZERO)
                    .unwrap();
            }
            assert!(
                health
                    .probe(start + delay + HEARTBEAT * limit, 0, Duration::ZERO)
                    .is_none()
            );
        }
    }

    #[test]
    fn delayed_reply_cannot_rewind_health_across_wraparound() {
        let start = Instant::now();
        let mut health = Health::new(start);
        health.ping = u32::MAX - 1;
        health.pong = health.ping;
        health.probe(start, 1, Duration::ZERO).unwrap();
        health.probe(start + HEARTBEAT, 1, Duration::ZERO).unwrap();
        let now = start + HEARTBEAT + Duration::from_millis(9);
        health.reply(now, 0, 1);
        health.reply(now, u32::MAX, 2);
        health.reply(now, 1, 3);
        assert_eq!((health.pong, health.confirmed, health.rtt_us), (0, 1, 9000));
    }

    #[test]
    fn a_paced_recovery_picture_gets_one_bounded_grace_period() {
        let start = Instant::now();
        let mut health = Health::new(start);
        // A lost reference, four dependent frames, then a 1.26 s write.
        // Pongs and video receipts continue, but the IDR is incomplete.
        for n in 0..=23 {
            let now = start + HEARTBEAT * n;
            health.last_packet = now;
            let writing = (HEARTBEAT * n).saturating_sub(HEARTBEAT * 3);
            health.probe(now, 4, writing).unwrap();
            health.reply(now + Duration::from_millis(9), n + 1, 0);
        }
        let now = start + HEARTBEAT * 24;
        health.probe(now, 5, Duration::ZERO).unwrap();
        health.reply(now + Duration::from_millis(9), 25, 5);
        assert_eq!(health.longest_write, Duration::ZERO);

        // A broken stream cannot extend the deadline indefinitely by
        // sending an endless succession of writes without a usable frame.
        let later = health.last_picture + PICTURE_TIMEOUT * 2;
        health.last_packet = later;
        assert!(health.probe(later, 10, PICTURE_TIMEOUT * 3).is_none());
    }

    #[test]
    fn stop_only_when_pictures_stall_despite_responsive_probes() {
        let start = Instant::now();
        let mut health = Health::new(start);
        for n in 0..40 {
            let now = start + HEARTBEAT * n;
            health.probe(now, 0, Duration::ZERO).unwrap();
            health.reply(now + Duration::from_millis(8), n + 1, 0);
        }
        let now = start + HEARTBEAT * 43;
        assert!(health.probe(now, 1, Duration::ZERO).is_none());
        // Fresh feedback from a long recovery picture keeps it alive.
        health.last_packet = now;
        health.probe(now, 1, Duration::ZERO).unwrap();
        let later = now + Duration::from_millis(1200);
        health.last_packet = later;
        assert!(health.probe(later, 4, Duration::ZERO).is_none());
    }
}
