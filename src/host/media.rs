use crate::{audio, rtc::opus, video_repair};
use serde::Serialize;
use std::{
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
        header::Header,
        packet::Packet,
        sequence::{Sequencer, new_random_sequencer},
    },
    rtp_transceiver::{
        rtp_codec::{RTCRtpCodecCapability, RTCRtpCodecParameters, RTPCodecType},
        rtp_sender::RTCRtpSender,
    },
    track::track_local::{
        TrackLocal, TrackLocalContext, TrackLocalWriter,
        track_local_static_rtp::TrackLocalStaticRTP,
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

#[derive(Default)]
pub(super) struct TransportFeedback(Mutex<(u32, u32)>);

impl TransportFeedback {
    pub fn record(&self, reader_ssrc: u32, packet: &dyn webrtc::rtcp::packet::Packet) {
        let Some(report) = packet.as_any().downcast_ref::<TransportLayerCc>() else {
            return;
        };
        // SRTCP gives each addressed track a copy of the entire compound.
        // Only the reader named by this report counts its transport-wide range.
        if report.media_ssrc == reader_ssrc {
            let (received, lost) = feedback_counts(report);
            let mut counts = self.0.lock().unwrap();
            counts.0 = counts.0.saturating_add(received);
            counts.1 = counts.1.saturating_add(lost);
        }
    }

    pub fn take(&self) -> (u32, u32) {
        std::mem::take(&mut *self.0.lock().unwrap())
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
        let reports = tokio::spawn(async move {
            let ssrc = reader.get_parameters().await.encodings[0].ssrc;
            while let Ok((packets, _)) = reader.read_rtcp().await {
                for packet in packets {
                    feedback.record(ssrc, packet.as_ref());
                }
            }
        });
        Self {
            track,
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

    pub fn start(&mut self, synthetic: bool) {
        let track = self.track.clone();
        let stats = self.stats.clone();
        self.capture = Some(tokio::spawn(async move {
            let run = async {
                let mut capture = audio::CaptureStream::start(synthetic)?;
                let sequence = new_random_sequencer();
                let offset = getrandom::u32().map_err(|e| e.to_string())?;
                let mut previous: Option<u32> = None;
                while let Some(block) = capture.recv().await {
                    let block = block?;
                    let timestamp = block.timestamp.wrapping_add(offset);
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
                    track.write_rtp(&packet).await.map_err(|e| e.to_string())?;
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
