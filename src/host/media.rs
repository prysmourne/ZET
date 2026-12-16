use crate::{audio, rtc::opus, video_repair};
use serde::Serialize;
use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{sync::mpsc, task::JoinHandle};
use webrtc::{
    data_channel::{RTCDataChannel, data_channel_state::RTCDataChannelState},
    rtcp::transport_feedbacks::transport_layer_cc::{
        PacketStatusChunk, SymbolTypeTcc, TransportLayerCc,
    },
    rtp::{
        extension::{HeaderExtension, transport_cc_extension::TransportCcExtension},
        header::Header,
        packet::Packet,
        sequence::{Sequencer, new_random_sequencer},
    },
    rtp_transceiver::{
        rtp_codec::{RTCRtpCodecCapability, RTCRtpCodecParameters, RTPCodecType},
        rtp_sender::RTCRtpSender,
    },
    track::track_local::{
        TrackLocal, TrackLocalContext, track_local_static_rtp::TrackLocalStaticRTP,
    },
};

// The sendonly screen track is offered before the viewer chooses a codec.
// Bind its single RTP writer exactly once, using the answer's capability.
#[derive(Default)]
pub(super) struct ScreenTrack(OnceLock<TrackLocalStaticRTP>);

impl ScreenTrack {
    pub fn select(&self, capability: RTCRtpCodecCapability) -> Result<(), String> {
        self.0
            .set(TrackLocalStaticRTP::new(
                capability,
                self.id().into(),
                self.stream_id().into(),
            ))
            .map_err(|_| "A video codec has already been negotiated for this session.".into())
    }

    pub fn active(&self) -> webrtc::error::Result<&TrackLocalStaticRTP> {
        self.0.get().ok_or(webrtc::Error::ErrUnsupportedCodec)
    }
}

#[async_trait::async_trait]
impl TrackLocal for ScreenTrack {
    async fn bind(
        &self,
        context: &TrackLocalContext,
    ) -> webrtc::error::Result<RTCRtpCodecParameters> {
        self.active()?.bind(context).await
    }
    async fn unbind(&self, context: &TrackLocalContext) -> webrtc::error::Result<()> {
        self.active()?.unbind(context).await
    }
    fn id(&self) -> &str {
        "screen"
    }
    fn stream_id(&self) -> &str {
        "nuvion"
    }
    fn rid(&self) -> Option<&str> {
        None
    }
    fn kind(&self) -> RTPCodecType {
        RTPCodecType::Video
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[derive(Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct SoundStats {
    pub state: &'static str,
    pub packets: u64,
    pub bytes: u64,
    pub error: Option<String>,
}

// At 100 Mbit/s this holds over three 100 ms reports of full-sized packets.
// Late feedback can still report loss after its send stamps have aged out.
const SEND_HISTORY: usize = 4096;

#[derive(Default)]
struct SendHistory {
    next: u16,
    packets: VecDeque<(Instant, usize)>,
    anchor: Option<(Instant, i64)>,
    sample: FeedbackSample,
}

#[derive(Default)]
pub(super) struct FeedbackSample {
    pub received: u32,
    pub lost: u32,
    pub growth_us: Option<i64>,
    pub peak_growth_us: i32,
    pub sustained_delay: bool,
    pub delivery_bps: u32,
    pub pressure_bps: Option<u32>,
}

impl SendHistory {
    fn stamp(&mut self, now: Instant, bytes: usize) -> u16 {
        let seq = self.next;
        self.next = seq.wrapping_add(1);
        if self.packets.len() == SEND_HISTORY {
            self.packets.pop_front();
        }
        self.packets.push_back((now, bytes));
        seq
    }

    fn timing(&mut self, report: &TransportLayerCc, now: Instant) {
        let count = usize::from(report.packet_status_count);
        let distance = usize::from(self.next.wrapping_sub(report.base_sequence_number));
        if count == 0
            || count > distance
            || distance > self.packets.len()
            || report.recv_deltas.len() != count
        {
            return;
        }
        let start = self.packets.len() - distance;
        let first = self.packets[start].0;
        if now.duration_since(first) > Duration::from_millis(500)
            || self.anchor.is_some_and(|(sent, _)| first <= sent)
        {
            return;
        }
        // Compare first packets across reports. Each is tied to a new reference
        // clock, avoiding accumulated 250 us truncation on long packet trains.
        let arrival = i64::from(report.reference_time) * 64_000 + report.recv_deltas[0].delta;
        if let Some((sent, prev)) = self.anchor.replace((first, arrival)) {
            let elapsed = first - sent;
            let remote_us = (arrival - prev).rem_euclid((1 << 24) * 64_000);
            if elapsed <= Duration::from_millis(500) && remote_us < 1_000_000 {
                let growth = remote_us - elapsed.as_micros() as i64;
                let peak = self.sample.growth_us.get_or_insert(growth);
                *peak = (*peak).max(growth);
            }
        }

        // Measure contiguous bursts only. Gaps scheduled by the sender do not
        // describe the path's delivery rate. Round arrival intervals up by one
        // TWCC tick and never infer a higher rate than we actually transmitted.
        let mut bytes = 0u64;
        let mut micros = 0u64;
        for (i, delta) in report.recv_deltas.iter().enumerate().skip(1) {
            let (sent, len) = self.packets[start + i];
            let gap = (sent - self.packets[start + i - 1].0).as_micros() as u64;
            if delta.delta < 0 {
                return;
            }
            if gap < 500 {
                bytes += len as u64;
                micros += gap.max(delta.delta as u64 + 250);
            }
        }
        if bytes >= 4 * video_repair::RTP_MTU as u64 {
            self.sample.delivery_bps = (bytes * 8_000_000 / micros) as u32;
        }
    }
}

#[derive(Default)]
pub(super) struct TransportFeedback(Mutex<SendHistory>);

impl TransportFeedback {
    // Audio and video share one TWCC sequence space. The track negotiates
    // extension IDs and the NACK interceptor caches the stamped original.
    pub fn stamp(&self, bytes: usize) -> HeaderExtension {
        let mut history = self.0.lock().unwrap();
        HeaderExtension::TransportCc(TransportCcExtension {
            transport_sequence: history.stamp(Instant::now(), bytes),
        })
    }

    pub fn record(&self, reader_ssrc: u32, packet: &dyn webrtc::rtcp::packet::Packet) {
        let Some(report) = packet.as_any().downcast_ref::<TransportLayerCc>() else {
            return;
        };
        // SRTCP gives each addressed track a copy of the entire compound.
        // Only the reader named by this report counts its transport-wide range.
        if report.media_ssrc == reader_ssrc {
            let (received, lost) = feedback_counts(report);
            let mut history = self.0.lock().unwrap();
            history.sample.received = history.sample.received.saturating_add(received);
            history.sample.lost = history.sample.lost.saturating_add(lost);
            if lost == 0 {
                history.timing(report, Instant::now());
            }
        }
    }

    pub fn take(&self) -> FeedbackSample {
        std::mem::take(&mut self.0.lock().unwrap().sample)
    }
}

fn feedback_counts(report: &TransportLayerCc) -> (u32, u32) {
    let mut remaining = usize::from(report.packet_status_count);
    let (mut received, mut lost) = (0u32, 0u32);
    for chunk in &report.packet_chunks {
        if remaining == 0 {
            break;
        }
        let (count, missing) = match chunk {
            PacketStatusChunk::RunLengthChunk(run) => {
                let count = usize::from(run.run_length).min(remaining);
                (
                    count,
                    if run.packet_status_symbol == SymbolTypeTcc::PacketNotReceived {
                        count
                    } else {
                        0
                    },
                )
            }
            PacketStatusChunk::StatusVectorChunk(vector) => {
                let count = vector.symbol_list.len().min(remaining);
                (
                    count,
                    vector.symbol_list[..count]
                        .iter()
                        .filter(|&&symbol| symbol == SymbolTypeTcc::PacketNotReceived)
                        .count(),
                )
            }
        };
        remaining -= count;
        received += (count - missing) as u32;
        lost += missing as u32;
    }
    (received, lost)
}

pub(super) struct SoundSender {
    track: Arc<TrackLocalStaticRTP>,
    feedback: Arc<TransportFeedback>,
    pub sender: Arc<RTCRtpSender>,
    stats: Arc<Mutex<SoundStats>>,
    reports: JoinHandle<()>,
    capture: Option<JoinHandle<()>>,
}

impl SoundSender {
    pub fn new(
        track: Arc<TrackLocalStaticRTP>,
        sender: Arc<RTCRtpSender>,
        feedback: Arc<TransportFeedback>,
    ) -> Self {
        let reader = sender.clone();
        let statuses = feedback.clone();
        let reports = tokio::spawn(async move {
            let ssrc = reader.get_parameters().await.encodings[0].ssrc;
            while let Ok((packets, _)) = reader.read_rtcp().await {
                for packet in packets {
                    statuses.record(ssrc, packet.as_ref());
                }
            }
        });
        Self {
            track,
            feedback,
            sender,
            reports,
            stats: Arc::new(Mutex::new(SoundStats {
                state: "ready",
                ..Default::default()
            })),
            capture: None,
        }
    }

    pub fn stats(&self) -> SoundStats {
        self.stats.lock().unwrap().clone()
    }

    pub fn start(&mut self, synthetic: bool, path: Option<Arc<crate::z1::Link>>) {
        let track = self.track.clone();
        let feedback = self.feedback.clone();
        let stats = self.stats.clone();
        self.capture = Some(tokio::spawn(async move {
            let run = async {
                let mut capture = audio::CaptureStream::start(synthetic)?;
                let sequence = new_random_sequencer();
                let offset = getrandom::u32().map_err(|e| e.to_string())?;
                let mut previous: Option<u32> = None;
                let mut sound = crate::z1::sound::Sender::default();
                while let Some(block) = capture.recv().await {
                    let block = block?;
                    let timestamp = block.timestamp.wrapping_add(offset);
                    #[cfg(all(feature = "qa", target_os = "macos"))]
                    if synthetic {
                        crate::rtc::udp::audio_captured(timestamp, block.captured);
                    }
                    let packet = Packet {
                        header: Header {
                            version: 2,
                            payload_type: opus::PAYLOAD_TYPE,
                            sequence_number: sequence.next_sequence_number(),
                            timestamp,
                            marker: previous.is_none_or(|last| {
                                timestamp.wrapping_sub(last) != audio::FRAMES as u32
                            }),
                            ..Default::default()
                        },
                        payload: block.payload.into(),
                    };
                    let sent = if let Some(link) = path.as_ref().filter(|link| link.active()) {
                        match sound.send(link, &packet).await {
                            Ok(()) => true,
                            Err(_) => {
                                link.stop();
                                false
                            }
                        }
                    } else {
                        false
                    };
                    if !sent {
                        let stamp = feedback.stamp(packet.payload.len());
                        track
                            .write_rtp_with_extensions(&packet, &[stamp])
                            .await
                            .map_err(|e| e.to_string())?;
                    }
                    previous = Some(timestamp);
                    let mut s = stats.lock().unwrap();
                    s.state = "streaming";
                    s.packets += 1;
                    s.bytes += packet.payload.len() as u64;
                }
                Err::<(), String>("System audio capture ended.".into())
            };
            if let Err(error) = run.await {
                let mut s = stats.lock().unwrap();
                s.state = "unavailable";
                s.error = Some(error);
            }
        }));
    }
}

impl Drop for SoundSender {
    fn drop(&mut self) {
        if let Some(task) = self.capture.take() {
            task.abort();
        }
        self.reports.abort();
    }
}

// Allow for IP/UDP, DTLS and SCTP headers as well as the repair message. The
// primary stream and user input never wait for repair bandwidth or a free slot.
const REPAIR_HEADERS: usize = 96;
const REPAIR_LIFETIME: Duration = Duration::from_millis(16);

pub(super) struct RepairSender {
    channel: Arc<RTCDataChannel>,
    queue: mpsc::Sender<(Instant, Vec<u8>)>,
    worker: JoinHandle<()>,
    totals: Arc<RepairTotals>,
    rate: u32,
    min_burst: usize,
    credit: f64,
    last: Instant,
}

#[derive(Default)]
pub(super) struct RepairTotals {
    pub sent: AtomicU64,
    pub bytes: AtomicU64,
    pub skipped: AtomicU64,
}

impl RepairSender {
    pub fn new(channel: Arc<RTCDataChannel>) -> Self {
        let (queue, mut next) = mpsc::channel::<(Instant, Vec<u8>)>(6);
        let totals = Arc::new(RepairTotals::default());
        let counters = totals.clone();
        let link = channel.clone();
        let worker = tokio::spawn(async move {
            while let Some((deadline, buffer)) = next.recv().await {
                if Instant::now() >= deadline
                    || link.ready_state() != RTCDataChannelState::Open
                    || link.buffered_amount().await > 2 * video_repair::MAX_MESSAGE
                {
                    counters.skipped.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
                let charged = buffer.len() + REPAIR_HEADERS;
                if link.send(&buffer.into()).await.is_ok() {
                    counters.sent.fetch_add(1, Ordering::Relaxed);
                    counters.bytes.fetch_add(charged as u64, Ordering::Relaxed);
                } else {
                    counters.skipped.fetch_add(1, Ordering::Relaxed);
                }
            }
        });
        Self {
            channel,
            queue,
            worker,
            totals,
            rate: 0,
            min_burst: 1,
            credit: 0.,
            last: Instant::now(),
        }
    }

    pub fn connected(&self) -> bool {
        self.channel.ready_state() == RTCDataChannelState::Open
    }

    pub fn set_rate(&mut self, bps: u32, mode: video_repair::Protection) {
        self.min_burst = if mode == video_repair::Protection::Strong {
            2
        } else {
            1
        };
        if self.rate != bps {
            self.last = Instant::now();
            self.credit = if self.rate == 0 && bps != 0 {
                (self.min_burst * (video_repair::MAX_MESSAGE + REPAIR_HEADERS)) as f64
            } else {
                0.
            };
            self.rate = bps;
        }
    }

    pub fn offer(&mut self, len: usize, encode: impl FnOnce() -> Vec<u8>) {
        let now = Instant::now();
        let bytes_per_sec = f64::from(self.rate) / 8.;
        let cap = (bytes_per_sec * 0.016).clamp(
            (self.min_burst * (video_repair::MAX_MESSAGE + REPAIR_HEADERS)) as f64,
            (6 * (video_repair::MAX_MESSAGE + REPAIR_HEADERS)) as f64,
        );
        self.credit = (self.credit + (now - self.last).as_secs_f64() * bytes_per_sec).min(cap);
        self.last = now;
        let cost = (len + REPAIR_HEADERS) as f64;
        if self.rate != 0
            && self.credit >= cost
            && let Ok(slot) = self.queue.try_reserve()
        {
            self.credit -= cost;
            slot.send((now + REPAIR_LIFETIME, encode()));
        } else {
            self.totals.skipped.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn totals(&self) -> (u64, u64, u64) {
        (
            self.totals.sent.load(Ordering::Relaxed),
            self.totals.bytes.load(Ordering::Relaxed),
            self.totals.skipped.load(Ordering::Relaxed),
        )
    }
}

impl Drop for RepairSender {
    fn drop(&mut self) {
        self.worker.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use webrtc::rtcp::transport_feedbacks::transport_layer_cc::RecvDelta;

    #[test]
    fn twcc_uses_report_anchors_across_wrap_and_excludes_sender_gaps() {
        let start = Instant::now();
        let mut history = SendHistory {
            next: u16::MAX - 2,
            ..Default::default()
        };
        let mut report = TransportLayerCc {
            reference_time: (1 << 24) - 1,
            packet_status_count: 6,
            recv_deltas: vec![RecvDelta::default(); 6],
            ..Default::default()
        };
        for ms in [0, 100] {
            let t = start + Duration::from_millis(ms);
            report.base_sequence_number = history.next;
            for gap in [0, 100, 200, 4000, 4100, 4200] {
                history.stamp(t + Duration::from_micros(gap), 1200);
            }
            report.recv_deltas[0].delta = if ms == 0 { 4_000 } else { 46_000 };
            report.recv_deltas[3].delta = 3_750;
            history.timing(&report, t + Duration::from_millis(100));
            report.reference_time = 0;
        }
        assert_eq!(history.sample.growth_us, Some(6_000));
        // Four 1200 byte packets measured over at least one 250 us tick each.
        assert_eq!(history.sample.delivery_bps, 38_400_000);
        history.sample = FeedbackSample::default();
        history.timing(&report, start + Duration::from_millis(250));
        assert_eq!(history.sample.growth_us, None);
        assert_eq!(history.sample.delivery_bps, 0);
    }

    #[test]
    fn twcc_ignores_stale_and_out_of_history_reports() {
        let start = Instant::now();
        let mut history = SendHistory::default();
        for _ in 0..SEND_HISTORY + 1 {
            history.stamp(start, 1200);
        }
        let mut report = TransportLayerCc {
            packet_status_count: 6,
            recv_deltas: vec![RecvDelta::default(); 6],
            ..Default::default()
        };
        history.timing(&report, start);
        report.base_sequence_number = 1;
        history.timing(&report, start + Duration::from_secs(1));
        assert!(history.anchor.is_none());
        assert_eq!(history.sample.delivery_bps, 0);
    }
}
