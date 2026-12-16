//! Media and the reliable control channel share one authenticated BUNDLE transport.
use super::{
    bitrate::RepairFeedback,
    media::{
        FeedbackSample, RepairSender, ScreenTrack, SoundSender, SoundStats, TransportFeedback,
    },
};
use crate::direct_sdp::{ClientVideo, Invitation};
use crate::input::InputEvent;
use crate::{
    capture::Frame,
    rtc::{codecs, motion, opus, payload::VideoPayloader},
    video_codec::VideoCodec,
    video_repair::{self, Protection},
};
use serde::Deserialize;
use serde_json::Value;
use std::{
    net::IpAddr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU16, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    sync::{Notify, mpsc, watch},
    task::JoinHandle,
    time::timeout,
};
use uuid::Uuid;
use webrtc::{
    api::{
        APIBuilder,
        interceptor_registry::{configure_nack, configure_rtcp_reports},
        media_engine::MediaEngine,
        setting_engine::SettingEngine,
    },
    data_channel::{
        RTCDataChannel, data_channel_init::RTCDataChannelInit,
        data_channel_message::DataChannelMessage, data_channel_state::RTCDataChannelState,
    },
    interceptor::registry::Registry,
    peer_connection::{
        RTCPeerConnection, configuration::RTCConfiguration,
        peer_connection_state::RTCPeerConnectionState as PcState,
        policy::bundle_policy::RTCBundlePolicy, sdp::session_description::RTCSessionDescription,
    },
    rtcp::{
        payload_feedbacks::{
            full_intra_request::FullIntraRequest, picture_loss_indication::PictureLossIndication,
        },
        receiver_report::ReceiverReport,
    },
    rtp::{
        extension::HeaderExtension,
        packetizer::{Packetizer, new_packetizer},
        sequence::new_random_sequencer,
    },
    rtp_transceiver::{
        RTCRtpTransceiverInit,
        rtp_codec::{RTCRtpHeaderExtensionCapability, RTPCodecType},
        rtp_transceiver_direction::RTCRtpTransceiverDirection,
    },
    track::track_local::track_local_static_rtp::TrackLocalStaticRTP,
};

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub(super) enum Message {
    Ping {
        seq: u64,
        grant: Option<Uuid>,
        #[serde(rename = "bufferMode")]
        buffer: Option<String>,
        #[serde(rename = "videoRepair")]
        video_repair: Option<RepairFeedback>,
    },
    Pong {
        seq: u64,
    },
    Input {
        grant: Uuid,
        event: InputEvent,
    },
    MotionBegin {
        grant: Uuid,
    },
    Motion {
        grant: Uuid,
        epoch: u64,
        sample: motion::Snapshot,
    },
    MotionEnd {
        grant: Uuid,
        epoch: u64,
        sample: Option<motion::Snapshot>,
        event: Option<InputEvent>,
    },
    RequestKeyframe {
        #[serde(rename = "videoRepair")]
        video_repair: Option<RepairFeedback>,
    },
    Z1Fallback,
    Bye,
}

pub(super) enum Event {
    Open,
    Message(Message),
}

/// Applies remote input as it arrives, independent of the media loop.
pub(super) type InputSink = Arc<dyn Fn(Uuid, InputEvent) + Send + Sync>;

fn parse(data: &DataChannelMessage) -> Option<Message> {
    if data.is_string && data.data.len() <= 8192 {
        serde_json::from_slice(&data.data).ok()
    } else {
        None
    }
}

// Tokio sleeps inherit the 15.6 ms Windows timer tick, which would stretch
// every pacing interval. Raise the resolution while a session is alive.
#[cfg(windows)]
struct TimerResolution;

#[cfg(windows)]
impl TimerResolution {
    fn raise() -> Option<Self> {
        if unsafe { windows_sys::Win32::Media::timeBeginPeriod(1) } == 0 {
            Some(Self)
        } else {
            None
        }
    }
}

#[cfg(windows)]
impl Drop for TimerResolution {
    fn drop(&mut self) {
        unsafe { windows_sys::Win32::Media::timeEndPeriod(1) };
    }
}

// Absolute deadlines carry serialization debt across frames. Credit for a short
// burst keeps small updates responsive; a large IDR cannot fill a router's queue
// in a single scheduler turn. Account for a little wire headroom over encoded payload.
#[derive(Clone, Copy)]
pub(super) struct Pacer {
    next: Instant,
    credit: Duration,
    burst: Option<(u64, Instant)>,
}

impl Pacer {
    const MAX_BURST: usize = 16 * video_repair::RTP_MTU;

    pub fn new(now: Instant, fps: u16) -> Self {
        Self {
            next: now,
            credit: Duration::from_micros((1_000_000 / u64::from(fps)).min(10_000)),
            burst: None,
        }
    }

    // Let an ordinary picture finish a little earlier on a proven clear link.
    // Never forgive previous wire debt or accelerate a large keyframe. At most
    // eight more MTUs (5 ms of wire time) can move into the current burst.
    pub fn prepare(
        &mut self,
        now: Instant,
        fps: u16,
        bps: u32,
        bytes: usize,
        clear: bool,
        burst_bps: u32,
    ) {
        let period = 1_000_000 / u64::from(fps);
        let mut micros = period.min(10_000);
        self.burst = None;
        if clear && self.next <= now && period > micros {
            let wire = u64::from(bps) * 5 / 4;
            let extra = (8 * video_repair::RTP_MTU as u64 * 8_000_000 / wire).min(5_000);
            let limit = period.min(micros + extra);
            if bytes as u64 <= wire * limit / 8_000_000 {
                micros = limit;
            } else if u64::from(burst_bps) > wire && bytes as u64 <= wire * period / 8_000_000 {
                // Only ordinary frames can borrow against the rest of their own
                // period. Never accelerate the next frame until all debt is paid.
                self.burst = Some((u64::from(burst_bps).min(wire * 3), now));
            }
        }
        self.credit = Duration::from_micros(micros);
    }

    fn normal_deadline(self) -> Instant {
        self.next.checked_sub(self.credit).unwrap_or(self.next)
    }

    // Speed up the clock, not the initial byte allowance. Keep room for at
    // most one normal burst or scheduler quantum above that allowance, so
    // a coalesced read cannot turn 10 ms of credit into a large router queue.
    pub(super) fn at_rate(mut self, base: u32, rate: u32) -> Self {
        if rate > base {
            let rate = u64::from(rate);
            let ordinary = self.credit.as_micros() as u64 * u64::from(base) / rate;
            let burst = Self::MAX_BURST as u64 * 8_000_000 / (rate * 5 / 4);
            self.credit = self
                .credit
                .min(Duration::from_micros(ordinary.max(burst).max(2_000)));
        }
        self
    }

    pub(super) fn deadline(self) -> Instant {
        let due = self.normal_deadline();
        self.burst.map_or(due, |(_, next)| due.min(next))
    }

    pub(super) fn allowance(self, now: Instant, bps: u32) -> usize {
        let headroom = self
            .credit
            .saturating_sub(self.next.saturating_duration_since(now));
        // Group writes into at least 2 ms to avoid a timer wakeup per packet.
        let micros = headroom.as_micros().max(2_000) as u64;
        let rate = match self.burst {
            Some((rate, _)) if now < self.normal_deadline() => rate,
            _ => u64::from(bps) * 5 / 4,
        };
        ((rate * micros / 8_000_000) as usize).clamp(video_repair::RTP_MTU, Self::MAX_BURST)
    }

    pub(super) fn charge(&mut self, start: Instant, bps: u32, bytes: usize) {
        if let Some((rate, next)) = &mut self.burst {
            *next = start + Duration::from_nanos(bytes as u64 * 8_000_000_000 / *rate);
        }
        let nanos = bytes as u64 * 8_000_000_000 / (u64::from(bps) * 5 / 4);
        self.next = self.next.max(start) + Duration::from_nanos(nanos);
    }
}

pub(super) struct SentFrame {
    pub end_of_picture: bool,
    pub packets: u64,
    pub completed: Option<CompletedFrame>,
    pub pacer: Pacer,
}

pub(super) struct CompletedFrame {
    pub bytes: u64,
    pub work: Duration,
    pub pacer_wait: Duration,
    pub encoded_to_last_rtp: Option<Duration>,
}

pub(super) struct Transport {
    udp: Option<super::z1::Sender>,
    z1_fallback: bool,
    pc: Arc<RTCPeerConnection>,
    channel: Arc<RTCDataChannel>,
    track: Arc<ScreenTrack>,
    hevc_available: bool,
    sound: Option<SoundSender>,
    protection: Protection,
    parity: Option<Arc<Mutex<RepairSender>>>,
    last_repair_open: Option<Instant>,
    packetizer: Option<(VideoCodec, Box<dyn Packetizer + Send + Sync>)>,
    origin: Option<Instant>,
    clock: u32,
    report_reader: JoinHandle<()>,
    keyframe: Arc<Notify>,
    loss: Arc<AtomicU16>,
    feedback: Arc<TransportFeedback>,
    position: Arc<Mutex<motion::Receiver>>,
    runtime: tokio::runtime::Handle,
    closing: bool,
    #[cfg(windows)]
    _timer: Option<TimerResolution>,
}

pub(super) fn end(stop: &watch::Sender<Option<String>>, message: String) {
    stop.send_if_modified(|s| {
        if s.is_none() {
            *s = Some(message);
            true
        } else {
            false
        }
    });
}

fn deliver(queue: &mpsc::Sender<Event>, event: Event) {
    // Input bypasses this queue. A backlog of pings is safe to drop.
    let _ = queue.try_send(event);
}

impl Transport {
    pub async fn new(
        queue: mpsc::Sender<Event>,
        stop: watch::Sender<Option<String>>,
        input: InputSink,
        bind_ip: Option<IpAddr>,
        system_audio: bool,
        hevc_available: bool,
    ) -> Result<Self, String> {
        let mut media = MediaEngine::default();
        codecs::register(&mut media, VideoCodec::H264, false).map_err(|e| e.to_string())?;
        if hevc_available {
            codecs::register(&mut media, VideoCodec::H265, false).map_err(|e| e.to_string())?;
        }
        let sound_codec = system_audio
            .then(|| opus::register(&mut media))
            .transpose()
            .map_err(|e| e.to_string())?;
        let registry = configure_rtcp_reports(configure_nack(Registry::new(), &mut media));
        // Keep the same TWCC negotiation, assigning the sequence at the track
        // write so the feedback reader can look up the matching send time.
        for kind in [RTPCodecType::Video, RTPCodecType::Audio] {
            media
                .register_header_extension(
                    RTCRtpHeaderExtensionCapability {
                        uri: HeaderExtension::TransportCc(Default::default())
                            .uri()
                            .into_owned(),
                    },
                    kind,
                    None,
                )
                .map_err(|e| e.to_string())?;
        }
        codecs::register_tail(&mut media).map_err(|e| e.to_string())?;
        let mut settings = SettingEngine::default();
        settings.set_include_loopback_candidate(true);
        if let Some(ip) = bind_ip.filter(|ip| !ip.is_unspecified()) {
            settings.set_ip_filter(Box::new(move |candidate| candidate == ip));
        }
        let api = APIBuilder::new()
            .with_media_engine(media)
            .with_interceptor_registry(registry)
            .with_setting_engine(settings)
            .build();
        let pc = Arc::new(
            api.new_peer_connection(RTCConfiguration {
                bundle_policy: RTCBundlePolicy::MaxBundle,
                ..Default::default()
            })
            .await
            .map_err(|e| e.to_string())?,
        );
        let signal = stop.clone();
        pc.on_peer_connection_state_change(Box::new(move |state| {
            let signal = signal.clone();
            Box::pin(async move {
                match state {
                    PcState::Failed | PcState::Disconnected => {
                        end(&signal, "The connection to the client was lost.".into())
                    }
                    PcState::Closed => end(&signal, String::new()),
                    _ => {}
                }
            })
        }));
        let feedback = Arc::new(TransportFeedback::default());
        let track = Arc::new(ScreenTrack::default());
        let setup = async {
            let transceiver = pc
                .add_transceiver_from_track(
                    track.clone(),
                    Some(RTCRtpTransceiverInit {
                        direction: RTCRtpTransceiverDirection::Sendonly,
                        send_encodings: Vec::new(),
                    }),
                )
                .await?;
            let sound = if let Some(codec) = sound_codec {
                let audio = Arc::new(TrackLocalStaticRTP::new(
                    codec,
                    "system-audio".into(),
                    "nuvion".into(),
                ));
                let trx = pc
                    .add_transceiver_from_track(
                        audio.clone(),
                        Some(RTCRtpTransceiverInit {
                            direction: RTCRtpTransceiverDirection::Sendonly,
                            send_encodings: Vec::new(),
                        }),
                    )
                    .await?;
                Some(SoundSender::new(
                    audio,
                    trx.sender().await,
                    feedback.clone(),
                ))
            } else {
                None
            };
            let channel = pc.create_data_channel("nuvion-input-v1", None).await?;
            // The ordered input boundary carries the final pointer snapshot.
            // Earlier updates can travel independently without misplacing clicks.
            let motion = pc
                .create_data_channel(
                    motion::CHANNEL,
                    Some(RTCDataChannelInit {
                        ordered: Some(false),
                        max_retransmits: Some(0),
                        ..Default::default()
                    }),
                )
                .await?;
            Ok::<_, webrtc::Error>((transceiver.sender().await, channel, motion, sound))
        }
        .await;
        let (sender, channel, motion, sound) = match setup {
            Ok(value) => value,
            Err(e) => {
                let _ = pc.close().await;
                return Err(e.to_string());
            }
        };
        let tx = queue.clone();
        channel.on_open(Box::new(move || {
            deliver(&tx, Event::Open);
            Box::pin(async {})
        }));
        let signal = stop.clone();
        channel.on_close(Box::new(move || {
            let s = signal.clone();
            Box::pin(async move {
                end(&s, String::new());
            })
        }));
        let signal = stop.clone();
        channel.on_error(Box::new(move |_| {
            let s = signal.clone();
            Box::pin(async move {
                end(&s, "The control channel was interrupted.".into());
            })
        }));
        let position = Arc::new(Mutex::new(motion::Receiver::default()));
        let ordered = position.clone();
        let action = input.clone();
        channel.on_message(Box::new(move |data| {
            match parse(&data) {
                Some(Message::Bye) => end(&stop, String::new()),
                Some(Message::Input { grant, event }) => action(grant, event),
                Some(Message::MotionBegin { grant }) => {
                    ordered.lock().unwrap().begin(grant, |e| action(grant, e))
                }
                Some(Message::Motion {
                    grant,
                    epoch,
                    sample,
                }) => ordered
                    .lock()
                    .unwrap()
                    .motion(grant, epoch, sample, |e| action(grant, e)),
                Some(Message::MotionEnd {
                    grant,
                    epoch,
                    sample,
                    event,
                }) => ordered
                    .lock()
                    .unwrap()
                    .end(grant, epoch, sample, event, |e| action(grant, e)),
                Some(msg) => deliver(&queue, Event::Message(msg)),
                None => {}
            }
            Box::pin(async {})
        }));
        let unordered = position.clone();
        motion.on_message(Box::new(move |data| {
            if let Some(Message::Motion {
                grant,
                epoch,
                sample,
            }) = parse(&data)
            {
                unordered
                    .lock()
                    .unwrap()
                    .motion(grant, epoch, sample, |e| input(grant, e));
            }
            Box::pin(async {})
        }));
        let keyframe = Arc::new(Notify::new());
        // RTCP represents loss in 256ths. Reserve zero for an interval without
        // any reports so a quiet receiver does not appear to report zero loss.
        let loss = Arc::new(AtomicU16::new(0));
        let (repair, fraction, statuses) = (keyframe.clone(), loss.clone(), feedback.clone());
        let video_ssrc = sender.get_parameters().await.encodings[0].ssrc;
        let report_reader = tokio::spawn(async move {
            // Reading RTCP also runs the retransmission interceptor on NACKs.
            while let Ok((packets, _)) = sender.read_rtcp().await {
                for packet in packets {
                    let rtcp = packet.as_any();
                    if rtcp.is::<PictureLossIndication>() || rtcp.is::<FullIntraRequest>() {
                        repair.notify_one();
                    }
                    statuses.record(video_ssrc, packet.as_ref());
                    if let Some(report) = rtcp.downcast_ref::<ReceiverReport>() {
                        for block in report.reports.iter().filter(|b| b.ssrc == video_ssrc) {
                            fraction
                                .fetch_max(u16::from(block.fraction_lost) + 1, Ordering::Relaxed);
                        }
                    }
                }
            }
        });
        Ok(Self {
            pc,
            track,
            hevc_available,
            sound,
            udp: None,
            z1_fallback: false,
            protection: Protection::Off,
            parity: None,
            last_repair_open: None,
            channel,
            report_reader,
            keyframe,
            loss,
            feedback,
            position,
            packetizer: None,
            origin: None,
            clock: 0,
            runtime: tokio::runtime::Handle::current(),
            closing: false,
            #[cfg(windows)]
            _timer: TimerResolution::raise(),
        })
    }

    pub async fn offer(&self, id: Uuid) -> Result<Invitation, String> {
        let desc = self
            .pc
            .create_offer(None)
            .await
            .map_err(|e| e.to_string())?;
        let mut gather = self.pc.gathering_complete_promise().await;
        self.pc
            .set_local_description(desc)
            .await
            .map_err(|e| e.to_string())?;
        timeout(Duration::from_secs(10), gather.recv())
            .await
            .map_err(|_| "Timed out while gathering ICE candidates.")?;
        let sdp = self
            .pc
            .local_description()
            .await
            .ok_or("Could not create the WebRTC offer.")?
            .sdp;
        if !sdp.lines().any(|line| line.starts_with("a=candidate:")) {
            return Err("No network interface is available for video streaming.".into());
        }
        Ok(Invitation::new(id, "offer", sdp, ClientVideo::default()))
    }

    pub async fn answer(&mut self, answer: &Invitation) -> Result<VideoCodec, String> {
        let sdp =
            RTCSessionDescription::answer(answer.sdp().to_owned()).map_err(|e| e.to_string())?;
        let (codec, parameters) = codecs::accepted(&sdp, self.hevc_available)
            .map_err(|e| e.to_string())?
            .ok_or("The client did not accept the offered video codec.")?;
        if self.sound.is_some() && !opus::accepted(&sdp).map_err(|e| e.to_string())? {
            // webrtc-rs starts all attached sending tracks when accepting an
            // answer, including a legacy peer's rejected audio m-line.
            if let Some(sound) = self.sound.take() {
                self.pc
                    .remove_track(&sound.sender)
                    .await
                    .map_err(|e| e.to_string())?;
            }
        }
        self.track.select(parameters.capability)?;
        self.pc
            .set_remote_description(sdp)
            .await
            .map_err(|e| e.to_string())?;
        self.packetizer = Some((
            codec,
            Box::new(new_packetizer(
                video_repair::RTP_MTU,
                parameters.payload_type,
                0,
                Box::new(VideoPayloader(codec)),
                Box::new(new_random_sequencer()),
                90_000,
            )),
        ));
        Ok(codec)
    }

    pub async fn start_z1(
        &mut self,
        route: crate::z1::Route,
        keys: crate::z1::KeyPair,
        public: [u8; 32],
        id: Uuid,
        input: InputSink,
    ) {
        if let Some((link, rx, inbox)) = route.accept(keys, public, id).await {
            self.udp = Some(super::z1::Sender::new(
                link,
                rx,
                inbox,
                self.position.clone(),
                input,
                self.packetizer
                    .as_ref()
                    .expect("Z1 starts after the answer")
                    .0,
            ));
        } else {
            let _ = self.send(serde_json::json!({"type":"z1-fallback"})).await;
        }
    }

    pub fn using_z1(&self) -> bool {
        self.udp.is_some()
    }

    pub fn z1_rtt_ms(&self) -> Option<f64> {
        self.udp.as_ref()?.rtt_ms()
    }

    pub fn z1_capacity(&self, now: Instant) -> u32 {
        self.udp.as_ref().map_or(0, |path| path.capacity(now))
    }

    pub fn stop_z1(&self) {
        if let Some(path) = &self.udp {
            path.link.stop();
        }
    }

    // Only switch between pictures. The fallback track shares the 90 kHz
    // timeline so a native decoder cannot mistake the new IDR for a late frame.
    pub async fn fallback_if_needed(&mut self) -> Result<bool, String> {
        if self
            .udp
            .as_ref()
            .is_none_or(|u| u.link.active() || u.in_picture())
        {
            return Ok(false);
        }
        self.udp.take();
        self.z1_fallback = true;
        self.protection = Protection::Off;
        self.send(serde_json::json!({"type":"z1-fallback"})).await?;
        Ok(true)
    }

    pub fn start_audio(&mut self) {
        if let Some(sound) = &mut self.sound {
            #[cfg(all(feature = "qa", target_os = "macos"))]
            let synthetic = std::env::var_os("ZET_QA_AUDIO_TONE").is_some();
            #[cfg(not(all(feature = "qa", target_os = "macos")))]
            let synthetic = false;
            sound.start(synthetic, self.udp.as_ref().map(|u| u.link.clone()));
        }
    }

    pub fn sound_stats(&self) -> Option<SoundStats> {
        self.sound.as_ref().map(SoundSender::stats)
    }

    pub fn repair_totals(&self) -> (u64, u64, u64) {
        if let Some(path) = &self.udp {
            return path.totals();
        }
        self.parity
            .as_ref()
            .map_or((0, 0, 0), |r| r.lock().unwrap().totals())
    }

    // Prepare only after the viewer has advertised support. Opening SCTP
    // must not delay the first protected picture after a loss report.
    pub async fn prepare_repair(&mut self) {
        if self.udp.is_some() {
            return;
        }
        if self.parity.is_none()
            && self
                .last_repair_open
                .is_none_or(|t| t.elapsed() >= Duration::from_secs(4))
        {
            self.last_repair_open = Some(Instant::now());
            if let Ok(channel) = self
                .pc
                .create_data_channel(
                    video_repair::CHANNEL,
                    Some(RTCDataChannelInit {
                        ordered: Some(false),
                        max_retransmits: Some(0),
                        ..Default::default()
                    }),
                )
                .await
            {
                self.parity = Some(Arc::new(Mutex::new(RepairSender::new(channel))));
            }
        }
    }

    pub fn set_protection(&mut self, mode: Protection, rate_bps: u32) -> Protection {
        self.protection = if let Some(path) = &self.udp {
            path.set_rate(rate_bps);
            mode
        } else if let Some(writer) = &self.parity {
            let mut writer = writer.lock().unwrap();
            writer.set_rate(rate_bps, mode);
            if writer.connected() {
                mode
            } else {
                Protection::Off
            }
        } else {
            Protection::Off
        };
        self.protection
    }

    pub fn set_repair_rate(&self, bps: u32) {
        if let Some(path) = &self.udp {
            path.set_rate(bps);
        }
        if let Some(writer) = &self.parity {
            writer.lock().unwrap().set_rate(bps, self.protection);
        }
    }

    pub async fn send(&self, msg: Value) -> Result<(), String> {
        if self.channel.ready_state() != RTCDataChannelState::Open {
            return Err("The control channel is closed.".into());
        }
        if msg["type"] == "grant" {
            let grant = msg["id"]
                .as_str()
                .and_then(|text| Uuid::parse_str(text).ok());
            self.position.lock().unwrap().grant(grant);
        }
        self.channel
            .send_text(msg.to_string())
            .await
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    /// Skips a periodic message while the control channel is backlogged.
    pub async fn try_send(&self, msg: Value) -> Result<(), String> {
        if self.channel.buffered_amount().await > 128 * 1024 {
            return Ok(());
        }
        self.send(msg).await
    }

    pub fn send_frame(
        &mut self,
        frame: Frame,
        pacer: Pacer,
        bps: u32,
    ) -> Result<JoinHandle<Result<SentFrame, String>>, String> {
        if let Some(sender) = self.udp.as_mut() {
            let origin = *self.origin.get_or_insert(frame.captured_at);
            let tick = (frame
                .captured_at
                .saturating_duration_since(origin)
                .as_nanos()
                * 90_000
                / 1_000_000_000) as u32;
            return sender.send(frame, tick, pacer, bps, self.protection);
        }
        Ok(tokio::spawn(self.frame(frame, pacer, bps)?))
    }

    pub fn frame(
        &mut self,
        frame: Frame,
        pacer: Pacer,
        bps: u32,
    ) -> Result<impl Future<Output = Result<SentFrame, String>> + Send + use<>, String> {
        let video_bytes = frame.annex_b.len() as u64;
        let captured = frame.captured_at;
        let encoded = frame.encoded_at;
        // RTP time belongs to capture. An idle desktop can go seconds between
        // pictures; advancing by a constant FPS interval would compress that gap.
        let origin = *self.origin.get_or_insert(captured);
        let tick =
            (captured.saturating_duration_since(origin).as_nanos() * 90_000 / 1_000_000_000) as u32;
        let (codec, packetizer) = self
            .packetizer
            .as_mut()
            .ok_or("No video codec has been negotiated yet.")?;
        let codec = *codec;
        packetizer.skip_samples(tick.wrapping_sub(self.clock));
        self.clock = tick;
        let mut packets = packetizer
            .packetize(&frame.annex_b.into(), 0)
            .map_err(|e| e.to_string())?;
        if self.z1_fallback {
            for packet in &mut packets {
                packet.header.timestamp = tick;
            }
        }
        #[cfg(all(feature = "qa", target_os = "macos"))]
        if let Some(first) = packets.first() {
            crate::rtc::udp::encoded(first.header.timestamp, captured, encoded);
        }
        // The packetizer treats its entire input as one access unit. NVENC
        // can deliver a prefix while the GPU is still encoding later slices.
        if !frame.end_of_picture
            && let Some(last) = packets.last_mut()
        {
            last.header.marker = false;
        }
        let track = self.track.clone();
        let feedback = self.feedback.clone();
        let mode = self.protection;
        let parity = self.parity.clone();
        Ok(async move {
            let mut pacer = pacer;
            let track = track.active().map_err(|e| e.to_string())?;
            let mut groups = mode.groups(&packets, bps, codec).peekable();
            let mut pos = 0;
            let mut work = Duration::ZERO;
            let mut pacer_wait = Duration::ZERO;
            let mut encoded_to_last_rtp = None;
            let mut written_packets = 0usize;
            while pos < packets.len() {
                let deadline = pacer.deadline();
                let mut start = Instant::now();
                if deadline > start {
                    tokio::time::sleep_until(deadline.into()).await;
                    let awake = Instant::now();
                    pacer_wait += awake - start;
                    start = awake;
                }
                let allowance = pacer.allowance(start, bps);
                let mut wire_bytes = 0;
                while pos < packets.len() && wire_bytes < allowance {
                    let packet = &packets[pos];
                    // A paused or unbound webrtc-rs track can return Ok(0).
                    let stamp = feedback.stamp(packet.payload.len());
                    let written = if pos + 2 == packets.len()
                        && frame.end_of_picture
                        && wire_bytes + packet.payload.len() + 64 < allowance
                    {
                        let tail = HeaderExtension::Custom {
                            uri: codecs::TAIL_URI.into(),
                            extension: Box::new(codecs::Tail),
                        };
                        track
                            .write_rtp_with_extensions(packet, &[stamp, tail])
                            .await
                    } else {
                        track.write_rtp_with_extensions(packet, &[stamp]).await
                    }
                    .map_err(|e| e.to_string())?;
                    written_packets += usize::from(written != 0);
                    // Finish at the last primary RTP write, before optional parity work.
                    if written_packets == packets.len() {
                        encoded_to_last_rtp =
                            encoded.and_then(|t| Instant::now().checked_duration_since(t));
                    }
                    // Estimate RTP extensions, SRTP tag, UDP and IP headers.
                    wire_bytes += packet.payload.len() + 64;
                    pos += 1;
                    if let Some(writer) = &parity {
                        while groups.peek().is_some_and(|g| g.after == pos) {
                            let group = groups.next().unwrap();
                            writer
                                .lock()
                                .unwrap()
                                .offer(group.encoded_len(), || group.encode());
                        }
                    }
                }
                work += start.elapsed();
                pacer.charge(start, bps, wire_bytes);
            }
            Ok(SentFrame {
                end_of_picture: frame.end_of_picture,
                packets: written_packets as u64,
                completed: (written_packets != 0 && written_packets == packets.len()).then_some(
                    CompletedFrame {
                        bytes: video_bytes,
                        work,
                        pacer_wait,
                        encoded_to_last_rtp,
                    },
                ),
                pacer,
            })
        })
    }

    pub async fn keyframe_requested(&self) {
        self.keyframe.notified().await;
    }
    pub async fn pressure(&self) {
        match &self.udp {
            Some(path) => path.pressure.notified().await,
            None => std::future::pending().await,
        }
    }
    pub fn limit_in_flight(&self, bps: u32) {
        if let Some(path) = &self.udp {
            path.limit_in_flight(bps);
        }
    }
    pub fn take_feedback(&self) -> FeedbackSample {
        if let Some(path) = &self.udp {
            return path.take_feedback();
        }
        self.feedback.take()
    }
    pub fn take_loss(&self) -> Option<f64> {
        if let Some(path) = &self.udp {
            return path.take_loss();
        }
        self.loss
            .swap(0, Ordering::Relaxed)
            .checked_sub(1)
            .map(|fraction| f64::from(fraction) / 256.0)
    }

    pub async fn close(mut self) {
        // Withdrawal of the host's permission ends media immediately, even
        // if the peer takes the full grace period to acknowledge the bye.
        self.stop_media();
        if self.channel.ready_state() == RTCDataChannelState::Open {
            // A peer closes its data channel after reading bye. Bound both the
            // send and the wait in case it disappeared without closing the link.
            let _ = timeout(Duration::from_secs(1), async {
                if self.send(serde_json::json!({"type":"bye"})).await.is_ok() {
                    while self.channel.ready_state() == RTCDataChannelState::Open {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                }
            })
            .await;
        }
        let _ = self.begin_close().await;
    }

    fn stop_media(&mut self) {
        self.udp.take();
        self.sound.take();
        self.parity.take();
    }

    fn begin_close(&mut self) -> JoinHandle<()> {
        self.stop_media();
        self.report_reader.abort();
        self.closing = true;
        let pc = self.pc.clone();
        self.runtime.spawn(async move {
            let _ = pc.close().await;
        })
    }
}

impl Drop for Transport {
    fn drop(&mut self) {
        if !self.closing {
            // A cancelled setup or graceful close still releases every socket.
            drop(self.begin_close());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        direct,
        ip_access::Binding,
        rtc::{Events, Peer},
    };
    use webrtc::{
        api::media_engine::MIME_TYPE_H264,
        rtp_transceiver::rtp_codec::{RTCRtpCodecCapability, RTCRtpCodecParameters, RTPCodecType},
    };

    fn ignore() -> InputSink {
        Arc::new(|_, _| {})
    }

    fn frame_at(annex_b: Vec<u8>, at: Instant) -> Frame {
        Frame {
            annex_b,
            end_of_picture: true,
            captured_at: at,
            encoded_at: Some(at),
        }
    }

    #[test]
    fn transport_feedback_counts_without_delta_and_ignores_vector_padding() {
        use webrtc::rtcp::transport_feedbacks::transport_layer_cc::{
            PacketStatusChunk, RunLengthChunk, StatusVectorChunk, SymbolTypeTcc::*,
            TransportLayerCc,
        };
        let report = TransportLayerCc {
            packet_status_count: 6,
            packet_chunks: vec![
                PacketStatusChunk::RunLengthChunk(RunLengthChunk {
                    packet_status_symbol: PacketReceivedWithoutDelta,
                    run_length: 3,
                    ..Default::default()
                }),
                PacketStatusChunk::StatusVectorChunk(StatusVectorChunk {
                    symbol_list: vec![
                        PacketNotReceived,
                        PacketReceivedSmallDelta,
                        PacketReceivedWithoutDelta,
                        PacketNotReceived,
                    ],
                    ..Default::default()
                }),
            ],
            ..Default::default()
        };
        let feedback = TransportFeedback::default();
        feedback.record(report.media_ssrc, &report);
        let sample = feedback.take();
        assert_eq!((sample.received, sample.lost), (5, 1));
        assert_eq!(sample.delivery_bps, 0);
    }

    #[test]
    fn bundled_rtcp_counts_audio_and_video_feedback_once_each() {
        use webrtc::rtcp::transport_feedbacks::transport_layer_cc::{
            PacketStatusChunk, RunLengthChunk, SymbolTypeTcc, TransportLayerCc,
        };
        let report = |ssrc, status, count| TransportLayerCc {
            media_ssrc: ssrc,
            packet_status_count: count,
            packet_chunks: vec![PacketStatusChunk::RunLengthChunk(RunLengthChunk {
                packet_status_symbol: status,
                run_length: count,
                ..Default::default()
            })],
            ..Default::default()
        };
        let video = report(81, SymbolTypeTcc::PacketReceivedSmallDelta, 12);
        let audio = report(92, SymbolTypeTcc::PacketNotReceived, 3);
        let feedback = TransportFeedback::default();
        // Both readers receive the same compound, including the other track's report.
        for ssrc in [video.media_ssrc, audio.media_ssrc] {
            for packet in [&video, &audio] {
                feedback.record(ssrc, packet);
            }
        }
        let sample = feedback.take();
        assert_eq!((sample.received, sample.lost), (12, 3));
        let sample = feedback.take();
        assert_eq!((sample.received, sample.lost), (0, 0));
    }

    #[test]
    fn z1_speedup_does_not_multiply_the_first_burst_or_erase_debt() {
        let start = Instant::now();
        let base = 7_680_000;
        let fast = 6 * base;
        let mut pacer = Pacer::new(start, 60);
        let mut bytes = 0;
        let packet = crate::z1::MTU + 48;
        loop {
            let clock = pacer.at_rate(base, fast);
            if clock.deadline() > start {
                break;
            }
            let batch = clock.allowance(start, fast).div_ceil(packet) * packet;
            bytes += batch;
            assert!(bytes < Pacer::MAX_BURST + packet);
            pacer.charge(start, fast, batch);
        }
        assert_eq!(bytes, 16 * packet);
        assert_eq!(pacer.at_rate(base, base).next, pacer.next);
        assert_eq!(pacer.credit, Duration::from_millis(10));
    }

    #[test]
    fn early_finish_is_bounded_and_preserves_wire_debt() {
        let start = Instant::now();
        let mut pacer = Pacer::new(start, 60);
        let bps = 8_000_000;
        pacer.prepare(start, 60, bps, 16_000, false, 0);
        assert_eq!(pacer.allowance(start, bps), 12_500);
        pacer.prepare(start, 60, bps, 16_000, true, 0);
        assert_eq!(pacer.allowance(start, bps), 18_750);
        pacer.charge(start, bps, 16_000);
        pacer.prepare(start, 60, bps, 16_000, true, 0);
        assert_eq!(pacer.deadline(), start + Duration::from_micros(2_800));
        let idle = start + Duration::from_secs(1);
        pacer.prepare(idle, 60, bps, 200_000, true, 0);
        assert_eq!(pacer.allowance(idle, bps), 12_500);
        pacer.prepare(idle, 120, bps, 6_000, true, 0);
        assert_eq!(pacer.credit, Duration::from_micros(8_333));
        pacer.prepare(idle, 60, 100_000_000, 120_000, true, 0);
        assert_eq!(pacer.credit.as_micros(), 10_614);
    }

    #[test]
    fn fast_delivery_brings_a_picture_forward_without_forgiving_wire_debt() {
        let start = Instant::now();
        let bps = 8_000_000;
        let send = |burst_bps, size| {
            let mut pacer = Pacer::new(start, 30);
            pacer.prepare(start, 30, bps, size, true, burst_bps);
            let mut now = start;
            let mut remaining = size;
            while remaining != 0 {
                now = now.max(pacer.deadline());
                let bytes = remaining.min(pacer.allowance(now, bps).div_ceil(1200) * 1200);
                assert!(bytes <= 16 * 1200);
                pacer.charge(now, bps, bytes);
                remaining -= bytes;
            }
            (now, pacer)
        };
        let (normal, baseline) = send(0, 33_333);
        let (early, mut paced) = send(30_000_000, 33_333);
        assert!(early < normal);
        assert_eq!(paced.next, baseline.next);
        paced.prepare(early, 30, bps, 33_333, true, 30_000_000);
        assert!(paced.burst.is_none());
        assert!(paced.deadline() > early);
        assert_eq!(send(40_000_000, 90_000).0, send(0, 90_000).0);
        assert_eq!(send(9_000_000, 33_333).0, normal);
    }

    #[test]
    fn an_idle_sender_keeps_short_updates_immediate_and_paces_large_pictures() {
        let start = Instant::now();
        let bps = 5_000_000;
        let mut pacer = Pacer::new(start, 60);
        let mut now = start;
        let mut sent = 0;
        while sent < 512_000 {
            now = now.max(pacer.deadline());
            let allowance = pacer.allowance(now, bps);
            let bytes = allowance.div_ceil(1200) * 1200;
            assert!(bytes < 20_400);
            pacer.charge(now, bps, bytes);
            sent += bytes;
        }
        // The 512 kB keyframe takes roughly 0.65 s at the 6.25 Mbit/s wire rate.
        assert!((Duration::from_millis(630)..Duration::from_millis(670)).contains(&(now - start)));
        let next = start + Duration::from_secs(2);
        assert!(pacer.deadline() <= next);
        pacer.charge(next, bps, 1200);
        assert!(pacer.deadline() <= next);
    }

    struct Receiver {
        pictures: mpsc::UnboundedSender<(Vec<u8>, u32)>,
        grant: watch::Sender<Option<String>>,
        state: watch::Sender<String>,
    }
    impl Events for Receiver {
        fn frame(&self, avc: &mut Vec<u8>, stamp: u32) -> bool {
            let _ = self.pictures.send((std::mem::take(avc), stamp));
            false
        }
        fn state(&self, value: &str) {
            self.state.send_replace(value.to_owned());
        }
        fn grant(&self, id: Option<String>) {
            self.grant.send_replace(id);
        }
    }

    // One 32x32 black constrained-baseline IDR, encoded by VideoToolbox. The
    // allocated source contains no captured screen or other user information.
    const PICTURE: &[u8] = &[
        0x00, 0x00, 0x00, 0x01, 0x27, 0x42, 0xc0, 0x0b, 0xab, 0x41, 0x86, 0xf0, 0x28, 0xc1, 0x0a,
        0x00, 0x00, 0x00, 0x01, 0x28, 0xce, 0x3c, 0x80, 0x00, 0x00, 0x00, 0x01, 0x25, 0xb8, 0x20,
        0x1f, 0xff, 0xff, 0x87, 0xa2, 0x80, 0x00, 0x81, 0x1f, 0xbc, 0x57, 0xc3, 0xff, 0xf0, 0xf0,
        0x32, 0x17, 0xef, 0xbe, 0xfb, 0xef, 0xbe, 0xfb, 0xef, 0xa8, 0x33, 0x15, 0xae, 0xa0, 0xca,
        0xba, 0xeb, 0xae, 0xba, 0xeb, 0xae, 0xbe, 0x3f, 0xff, 0xc3, 0xd1, 0x7e, 0xfa, 0xeb, 0xae,
        0xba, 0xeb, 0xae, 0xba, 0xeb, 0xae, 0xba, 0xeb, 0xae, 0xba, 0xeb, 0xae, 0xba, 0xeb, 0xae,
        0xba, 0xeb, 0xae, 0xba, 0xeb, 0xae, 0xba, 0xeb, 0xae, 0xba, 0xeb, 0xae, 0xba, 0xeb, 0xae,
        0xba, 0xeb, 0xc0,
    ];

    #[tokio::test]
    async fn a_video_only_peer_can_decline_system_audio() {
        let ip = IpAddr::from([127, 0, 0, 1]);
        let (events, mut incoming) = mpsc::channel(8);
        let mut host = Transport::new(
            events,
            watch::channel(None).0,
            ignore(),
            Some(ip),
            true,
            true,
        )
        .await
        .unwrap();
        let id = Uuid::new_v4();
        let offer = host.offer(id).await.unwrap();
        assert!(offer.sdp().contains("opus/48000/2"));
        // The previous client registered only H.264. Exercise its actual SDP
        // generator so a rejected audio m-line cannot break a video session.
        let mut media = MediaEngine::default();
        media
            .register_codec(
                RTCRtpCodecParameters {
                    capability: RTCRtpCodecCapability {
                        mime_type: MIME_TYPE_H264.into(),
                        clock_rate: 90_000,
                        sdp_fmtp_line:
                            "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e034"
                                .into(),
                        ..Default::default()
                    },
                    payload_type: 96,
                    ..Default::default()
                },
                RTPCodecType::Video,
            )
            .unwrap();
        let api = APIBuilder::new().with_media_engine(media).build();
        let legacy = api
            .new_peer_connection(RTCConfiguration {
                bundle_policy: RTCBundlePolicy::MaxBundle,
                ..Default::default()
            })
            .await
            .unwrap();
        let (media, mut received) = mpsc::channel(1);
        legacy.on_track(Box::new(move |track, _, _| {
            let media = media.clone();
            Box::pin(async move {
                if let Ok((packet, _)) = track.read_rtp().await {
                    let _ = media.send(packet).await;
                }
            })
        }));
        legacy
            .set_remote_description(RTCSessionDescription::offer(offer.sdp().into()).unwrap())
            .await
            .unwrap();
        let answer = legacy.create_answer(None).await.unwrap();
        assert!(answer.sdp.contains("m=audio 0 "));
        let mut gather = legacy.gathering_complete_promise().await;
        legacy.set_local_description(answer).await.unwrap();
        timeout(Duration::from_secs(5), gather.recv())
            .await
            .unwrap();
        let negotiated = Invitation::new(
            id,
            "answer",
            legacy.local_description().await.unwrap().sdp,
            Default::default(),
        );
        assert_eq!(host.answer(&negotiated).await.unwrap(), VideoCodec::H264);
        assert!(host.sound_stats().is_none());
        timeout(Duration::from_secs(5), async {
            while !matches!(incoming.recv().await.unwrap(), Event::Open) {}
            let now = Instant::now();
            host.frame(
                frame_at(PICTURE.to_vec(), now),
                Pacer::new(now, 60),
                8_000_000,
            )
            .unwrap()
            .await
            .unwrap();
            assert!(!received.recv().await.unwrap().payload.is_empty());
        })
        .await
        .unwrap();
        legacy.close().await.unwrap();
        host.close().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 3)]
    async fn explicit_hevc_crosses_one_negotiated_video_track_and_requires_a_capable_host() {
        timeout(Duration::from_secs(10), async {
            let ip = Some(IpAddr::from([127, 0, 0, 1]));
            let (pictures, mut frames) = mpsc::unbounded_channel();
            let events = Arc::new(Receiver {
                pictures,
                grant: watch::channel(None).0,
                state: watch::channel(String::new()).0,
            });
            let id = Uuid::new_v4();
            let mut host = Transport::new(
                mpsc::channel(8).0,
                watch::channel(None).0,
                ignore(),
                ip,
                false,
                false,
            )
            .await
            .unwrap();
            let offer = host.offer(id).await.unwrap();
            assert!(
                Peer::start(offer.sdp(), events.clone(), VideoCodec::H265)
                    .await
                    .err()
                    .is_some_and(|e| e.contains("H.265") && e.contains("H.264"))
            );
            host.close().await;

            let (queue, mut incoming) = mpsc::channel(8);
            host = Transport::new(queue, watch::channel(None).0, ignore(), ip, false, true)
                .await
                .unwrap();
            let offer = host.offer(id).await.unwrap();
            assert_eq!(
                offer
                    .sdp()
                    .lines()
                    .filter(|line| line.starts_with("m=video "))
                    .count(),
                1
            );
            let (peer, answer) = Peer::start(offer.sdp(), events, VideoCodec::H265)
                .await
                .unwrap();
            assert!(answer.contains("H265/90000"));
            assert!(!answer.contains("H264/90000"));
            let answer = Invitation::new(id, "answer", answer, ClientVideo::default());
            assert_eq!(host.answer(&answer).await.unwrap(), VideoCodec::H265);
            while !matches!(incoming.recv().await.unwrap(), Event::Open) {}
            // A regular encoder's Annex B contract: parameter sets then an
            // IDR_N_LP large enough to cross several SRTP packets.
            let mut au = vec![
                0, 0, 1, 64, 1, 8, 0, 0, 0, 1, 66, 1, 7, 0, 0, 1, 68, 1, 6, 0, 0, 0, 1, 40, 1,
            ];
            au.extend(std::iter::repeat_n(0xab, 2800));
            let now = Instant::now();
            // Force a real pacer sleep and include an already queued access unit.
            let queued = Duration::from_millis(20);
            let pacer = Pacer::new(now + Duration::from_millis(60), 60);
            let sent = host
                .frame(frame_at(au, now - queued), pacer, 25_000_000)
                .unwrap()
                .await
                .unwrap();
            let mut expected = vec![
                0, 0, 0, 3, 64, 1, 8, 0, 0, 0, 3, 66, 1, 7, 0, 0, 0, 3, 68, 1, 6,
            ];
            expected.extend_from_slice(&2802u32.to_be_bytes());
            expected.extend_from_slice(&[40, 1]);
            expected.extend(std::iter::repeat_n(0xab, 2800));
            assert_eq!(frames.recv().await.unwrap().0, expected);
            assert_eq!(sent.packets, 6);
            let frame = sent.completed.unwrap();
            assert!(frame.pacer_wait > Duration::ZERO);
            assert!(frame.encoded_to_last_rtp.unwrap() >= queued + frame.pacer_wait);
            assert_eq!(peer.stats().codec, Some(VideoCodec::H265));
            // Validate actual extension negotiation and transport feedback,
            // including the viewer's RTCP return path.
            timeout(Duration::from_secs(2), async {
                while host.take_feedback().received == 0 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            peer.close().await;
            host.close().await;
        })
        .await
        .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 3)]
    async fn approved_native_ip_session_transfers_h264_and_honors_control_generation() {
        approved_session(false, InputRun::Verify).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 3)]
    async fn approved_z1_session_transfers_media_and_honors_control_generation() {
        approved_session(true, InputRun::Verify).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 3)]
    async fn ordered_channel_recovers_clicks_keys_and_last_motion_when_all_z1_input_is_lost() {
        approved_session(true, InputRun::DropDirect).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 3)]
    #[ignore = "release loopback timing, run serially with --nocapture"]
    async fn measure_approved_input_path() {
        for z1 in [false, true, true, false, false, true] {
            approved_session(z1, InputRun::Measure).await;
        }
    }

    async fn measure_inputs(
        z1: bool,
        peer: &Peer,
        lease: Uuid,
        applied: &mut mpsc::UnboundedReceiver<(Uuid, InputEvent, Instant)>,
    ) {
        let grant = lease.to_string();
        for pointer in [true, false] {
            let count = if pointer { 2_000 } else { 500 };
            let mut timings = Vec::with_capacity(count);
            for i in 0..count + 100 {
                let pressed = i % 2 == 0;
                let event = if pointer {
                    serde_json::json!({"type":"relative","dx":if pressed { 1 } else { -1 },"dy":0})
                } else {
                    serde_json::json!({"type":"key","code":"KeyW","down":pressed})
                };
                let begin = Instant::now();
                peer.input(event, &grant).await.unwrap();
                let (id, actual, received) = applied.recv().await.unwrap();
                assert_eq!(id, lease);
                match actual {
                    InputEvent::Relative { dx, dy } if pointer => {
                        assert_eq!((dx, dy), (if pressed { 1 } else { -1 }, 0))
                    }
                    InputEvent::Key { code, down, .. } if !pointer => {
                        assert!(code == "KeyW" && down == pressed)
                    }
                    _ => panic!("unexpected input {actual:?}"),
                }
                if i >= 100 {
                    timings.push(received.duration_since(begin).as_nanos());
                }
            }
            timings.sort_unstable();
            eprintln!(
                "input_us path={} type={} n={count} p50={:.3} p95={:.3} p99={:.3}",
                if z1 { "Z1" } else { "WebRTC" },
                if pointer { "move" } else { "key" },
                timings[count / 2 - 1] as f64 / 1000.,
                timings[count * 95 / 100 - 1] as f64 / 1000.,
                timings[count * 99 / 100 - 1] as f64 / 1000.
            );
        }
    }

    enum InputRun {
        Verify,
        Measure,
        DropDirect,
    }

    // Drop complete encrypted input packets ahead of the host receiver.
    // Keep probes and media feedback intact so this tests input recovery
    // without forcing a switch of the entire session to WebRTC.
    fn drop_direct_input(route: &mut crate::z1::Route) -> mpsc::UnboundedReceiver<u8> {
        use crate::z1::{BOUNDARY, MAGIC, MOTION};
        let (forward, filtered) = mpsc::channel(128);
        let mut inbox = std::mem::replace(&mut route.inbox, filtered);
        let (lost, observed) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Some(packet) = inbox.recv().await {
                let kind = packet.bytes[MAGIC.len()];
                if matches!(kind, MOTION | BOUNDARY) {
                    let _ = lost.send(kind);
                } else if forward.send(packet).await.is_err() {
                    break;
                }
            }
        });
        observed
    }

    async fn approved_session(z1: bool, run: InputRun) {
        let session = async {
            let (tx, mut events) = mpsc::channel(32);
            let stop = watch::channel(None).0;
            let ip = IpAddr::from([127, 0, 0, 1]);
            let (inputs, mut applied) = mpsc::unbounded_channel();
            let sink: InputSink = Arc::new(move |grant, event| {
                let _ = inputs.send((grant, event, Instant::now()));
            });
            let mut sender = Transport::new(tx, stop, sink.clone(), Some(ip), false, false)
                .await
                .unwrap();
            let id = Uuid::new_v4();
            let keys = crate::z1::KeyPair::new().unwrap();
            let mut offer = sender.offer(id).await.unwrap();
            offer.z1 = Some(keys.public);
            let directory = tempfile::tempdir().unwrap();
            let host = direct::HostIdentity::load(
                directory.path(),
                direct::Identity {
                    name: "Host".into(),
                },
                None,
            )
            .unwrap();
            let client_identity = direct::Identity {
                name: "Client".into(),
            };
            let mut binding = Binding::listen((ip, 0).into(), offer, Some(host))
                .await
                .unwrap();
            let address = binding.signaling.local_addr();
            let onboarding = binding.signaling.pairing_code().to_owned();
            let enrollment = Uuid::new_v4();
            assert!(
                direct::pair(address, &onboarding, enrollment, &client_identity)
                    .await
                    .unwrap()
                    .is_none()
            );
            let card = binding.signaling.requests()[0].id;
            binding.signaling.approve_request(ip, card).unwrap();
            let key = direct::pair(address, &onboarding, enrollment, &client_identity)
                .await
                .unwrap()
                .unwrap()
                .credential;
            let request = Uuid::new_v4();
            assert!(
                direct::view_offer(address, &key, request, &client_identity)
                    .await
                    .unwrap()
                    .is_none()
            );
            let card = binding.signaling.requests()[0].id;
            binding.signaling.approve_request(ip, card).unwrap();
            let offer = direct::view_offer(address, &key, request, &client_identity)
                .await
                .unwrap()
                .unwrap();
            let offer = Invitation::read(&offer, "offer").unwrap().routed(address);
            let (pictures, mut frames) = mpsc::unbounded_channel();
            let (grant, mut granted) = watch::channel(None);
            let (state, mut states) = watch::channel(String::new());
            let (client, sdp) = Peer::start(
                offer.sdp(),
                Arc::new(Receiver {
                    pictures,
                    grant,
                    state,
                }),
                VideoCodec::H264,
            )
            .await
            .unwrap();
            let client = Arc::new(client);
            let mut answer = Invitation::new(
                id,
                "answer",
                sdp,
                ClientVideo {
                    fps: Some(59),
                    resolution: Some(crate::resolution::StreamSize::Fit(
                        crate::resolution::Dimensions {
                            width: 2880,
                            height: 1864,
                        },
                    )),
                    ..Default::default()
                },
            );
            let mut reader = None;
            if z1 {
                let (public, viewer) =
                    crate::z1::Viewer::prepare(address, offer.z1.unwrap(), offer.id)
                        .await
                        .unwrap();
                answer.z1 = Some(public);
                reader = Some(tokio::spawn(
                    client.clone().read_udp(viewer, VideoCodec::H264),
                ));
            }
            let code = answer.encoded().unwrap();
            direct::send_answer(address, &key, request, &code)
                .await
                .unwrap();
            let answer = loop {
                if let Some(answer) = binding.answer().await.unwrap() {
                    break answer;
                }
                tokio::task::yield_now().await;
            };
            assert_eq!(answer.video.fps, Some(59));
            assert_eq!(
                answer
                    .video
                    .resolution
                    .and_then(|s| s.limit())
                    .unwrap()
                    .width,
                2880
            );
            sender.answer(&answer).await.unwrap();
            while !matches!(events.recv().await.unwrap(), Event::Open) {}
            let mut lost = None;
            if z1 {
                let mut route = binding.z1.take().unwrap();
                if matches!(run, InputRun::DropDirect) {
                    lost = Some(drop_direct_input(&mut route));
                }
                sender
                    .start_z1(route, keys, answer.z1.unwrap(), answer.id, sink)
                    .await;
            }
            assert_eq!(sender.using_z1(), z1);
            sender
                .send(serde_json::json!({"type":"ping","seq":123,"hostVideo":{"controlStatus":"ready"}}))
                .await
                .unwrap();
            while !matches!(
                events.recv().await.unwrap(),
                Event::Message(Message::Pong { seq: 123 })
            ) {}
            assert_eq!(
                client.stats().control_status,
                Some(crate::input::ControlStatus::Ready)
            );
            assert!(granted.borrow().is_none());
            let captured = Instant::now();
            // The SPS/PPS prefix and the IDR arrive separately from the
            // encoder. Only the final slice must close the access unit.
            let mut prefix = frame_at(PICTURE[..23].to_vec(), captured);
            prefix.end_of_picture = false;
            let partial = sender
                .send_frame(prefix, Pacer::new(captured, 60), 8_000_000)
                .unwrap()
                .await
                .unwrap()
                .unwrap();
            assert!(!partial.end_of_picture);
            assert_eq!(partial.packets == 0, z1);
            let sent = sender
                .send_frame(
                    frame_at(PICTURE[23..].to_vec(), captured),
                    partial.pacer,
                    8_000_000,
                )
                .unwrap()
                .await
                .unwrap()
                .unwrap();
            let (first, ts) = frames.recv().await.unwrap();
            // The receiving assembler preserves SPS/PPS and the coded slice.
            let mut payloads = Vec::new();
            let mut rest = first.as_slice();
            while rest.len() >= 4 {
                let n = u32::from_be_bytes(rest[..4].try_into().unwrap()) as usize;
                payloads.extend_from_slice(&[0, 0, 0, 1]);
                payloads.extend_from_slice(&rest[4..4 + n]);
                rest = &rest[4 + n..];
            }
            assert!(rest.is_empty());
            assert_eq!(payloads, PICTURE);
            sender
                .send_frame(
                    frame_at(PICTURE.to_vec(), captured + Duration::from_millis(40)),
                    sent.pacer,
                    8_000_000,
                )
                .unwrap()
                .await
                .unwrap()
                .unwrap();
            assert_eq!(frames.recv().await.unwrap().1.wrapping_sub(ts), 3600);
            assert_eq!(client.stats().z1_active, z1);
            if !z1 {
                // An H.264 access unit delimiter produces no video RTP packet.
                let aud = sender
                    .frame(
                        frame_at(vec![0, 0, 1, 9, 0xf0], Instant::now()),
                        sent.pacer,
                        8_000_000,
                    )
                    .unwrap()
                    .await
                    .unwrap();
                assert_eq!(aud.packets, 0);
                assert!(aud.completed.is_none());
            }

            let lease = Uuid::new_v4();
            let grant_id = lease.to_string();
            sender
                .send(serde_json::json!({"type":"grant","id":lease}))
                .await
                .unwrap();
            granted.wait_for(Option::is_some).await.unwrap();
            let motion = client.wait_for_motion().await;
            assert_eq!(motion.max_retransmits(), Some(0));
            let press = serde_json::json!({"type":"button","button":4,"down":true});
            for event in [
                serde_json::json!({"type":"relative","dx":17,"dy":-6}),
                serde_json::json!({"type":"relative","dx":-9,"dy":4}),
                press.clone(),
                serde_json::json!({"type":"move","x":0.125,"y":0.75}),
                serde_json::json!({"type":"button","button":4,"down":false}),
            ] {
                client.input(event, &grant_id).await.unwrap();
            }
            let (mut dx, mut dy, mut absolute) = (0, 0, None);
            let mut held = false;
            loop {
                let (grant, event, _) = applied.recv().await.unwrap();
                assert_eq!(grant, lease);
                match event {
                    InputEvent::Relative { dx: x, dy: y } => {
                        dx += x;
                        dy += y;
                    }
                    InputEvent::Move { x, y } => absolute = Some((x, y)),
                    InputEvent::Button { button: 4, down } => {
                        assert_ne!(down, held);
                        assert_eq!((dx, dy), (8, -2));
                        if down {
                            assert_eq!(absolute, None);
                            held = true;
                        } else {
                            assert_eq!(absolute, Some((0.125, 0.75)));
                            break;
                        }
                    }
                    other => panic!("unexpected input: {other:?}"),
                }
            }
            if z1 {
                assert_eq!(client.stats().z1_motion_sent, 3);
                assert_eq!(client.stats().z1_boundaries_sent, 2);
            }
            for down in [true, false] {
                client
                    .input(
                        serde_json::json!({"type":"key","code":"KeyW","down":down}),
                        &grant_id,
                    )
                    .await
                    .unwrap();
                let (grant, event, _) = applied.recv().await.unwrap();
                assert_eq!(grant, lease);
                assert!(
                    matches!(event, InputEvent::Key {code,down:pressed,..} if code == "KeyW" && pressed==down)
                );
            }
            if matches!(run, InputRun::Measure) {
                measure_inputs(z1, &client, lease, &mut applied).await;
            }
            if let Some(mut lost) = lost {
                // There is no following click to confirm this final movement.
                client
                    .input(
                        serde_json::json!({"type":"relative","dx":-11,"dy":9}),
                        &grant_id,
                    )
                    .await
                    .unwrap();
                let (grant, event, _) = applied.recv().await.unwrap();
                assert_eq!(grant, lease);
                assert!(matches!(event, InputEvent::Relative { dx: -11, dy: 9 }));
                let mut moves = 0;
                for _ in 0..8 {
                    if lost.recv().await.unwrap() == crate::z1::MOTION {
                        moves += 1;
                    }
                }
                assert_eq!(moves, 4);
                assert!(client.stats().z1_active);
            }
            sender
                .send(serde_json::json!({"type":"grant","id":null}))
                .await
                .unwrap();
            granted.wait_for(Option::is_none).await.unwrap();
            client.input(press, &grant_id).await.unwrap();
            // Simulate a snapshot already in flight when the old lease expired.
            motion
                .send_text(
                    serde_json::json!({
                        "type":"motion", "grant":lease, "epoch":2,
                        "sample":{"seq":1, "mode":"relative", "dx":90, "dy":3}
                    })
                    .to_string(),
                )
                .await
                .unwrap();
            assert!(
                timeout(Duration::from_millis(50), applied.recv())
                    .await
                    .is_err()
            );
            if z1 {
                let mut prefix =
                    frame_at(PICTURE[..23].to_vec(), captured + Duration::from_millis(80));
                prefix.end_of_picture = false;
                sender
                    .send_frame(prefix, sent.pacer, 8_000_000)
                    .unwrap()
                    .await
                    .unwrap()
                    .unwrap();
                sender.udp.as_ref().unwrap().link.stop();
                assert!(!sender.fallback_if_needed().await.unwrap());
                let tail = frame_at(PICTURE[23..].to_vec(), captured + Duration::from_millis(80));
                assert!(
                    sender
                        .send_frame(tail, sent.pacer, 8_000_000)
                        .unwrap()
                        .await
                        .unwrap()
                        .unwrap()
                        .completed
                        .is_none()
                );
                assert!(sender.fallback_if_needed().await.unwrap());
                sender
                    .send_frame(
                        frame_at(PICTURE.to_vec(), captured + Duration::from_millis(120)),
                        sent.pacer,
                        8_000_000,
                    )
                    .unwrap()
                    .await
                    .unwrap()
                    .unwrap();
                let (picture, stamp) = frames.recv().await.unwrap();
                assert_eq!(stamp.wrapping_sub(ts), 10800);
                assert_eq!(first, picture);
                assert!(!client.stats().z1_active);
            }
            crate::host::close_network(Some(sender), Some(binding)).await;
            states
                .wait_for(|s| matches!(s.as_str(), "closed" | "disconnected" | "failed"))
                .await
                .unwrap();
            assert_eq!(states.borrow().as_str(), "closed");
            client.close().await;
            if let Some(reader) = reader {
                reader.await.unwrap();
            }
            // Completed teardown frees both addresses for the very next session.
            let _tcp = tokio::net::TcpListener::bind(address).await.unwrap();
            let _udp = tokio::net::UdpSocket::bind(address).await.unwrap();
        };
        timeout(Duration::from_secs(20), session)
            .await
            .expect("complete two-party native session");
    }
}
