//! Native receiver for attended Nuvion WebRTC sessions.
//! Video and optional Opus have independent receive paths. Input requires
//! the current host-issued grant on the authenticated control channel.
pub(crate) mod codecs;
pub(crate) mod motion;
pub(crate) mod opus;
pub(crate) mod payload;
mod video;
pub(crate) use video::udp;

use crate::{
    audio, capture::WindowsCaptureApi, input::ControlStatus, video_codec::VideoCodec, video_repair,
};
use serde::Serialize;
use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};
use tokio::sync::{Notify, mpsc};
use webrtc::{
    api::{
        APIBuilder,
        interceptor_registry::{configure_rtcp_reports, configure_twcc_receiver_only},
        media_engine::{MIME_TYPE_OPUS, MediaEngine},
        setting_engine::SettingEngine,
    },
    data_channel::{
        RTCDataChannel, data_channel_message::DataChannelMessage,
        data_channel_state::RTCDataChannelState,
    },
    interceptor::registry::Registry,
    peer_connection::{
        RTCPeerConnection, configuration::RTCConfiguration,
        peer_connection_state::RTCPeerConnectionState, policy::bundle_policy::RTCBundlePolicy,
        sdp::session_description::RTCSessionDescription,
    },
    rtcp::payload_feedbacks::picture_loss_indication::PictureLossIndication,
    rtcp::transport_feedbacks::transport_layer_nack::{
        TransportLayerNack, nack_pairs_from_sequence_numbers,
    },
    rtp_transceiver::RTCPFeedback,
    rtp_transceiver::rtp_codec::RTPCodecType,
    track::track_remote::TrackRemote,
};

// A stale absolute position is worthless. Drop it instead of queueing behind a stalled path.
const MOTION_QUIET: Duration = Duration::from_millis(12);
const MOTION_BUFFER: usize = 16 * 1024;
const KEYFRAME_RETRY_MIN: Duration = Duration::from_millis(100);
const KEYFRAME_RETRY_MAX: Duration = Duration::from_millis(500);

pub trait Events: Send + Sync + 'static {
    #[cfg(target_os = "macos")]
    fn prepare_decoder(&self, _parameters: Vec<u8>) {}
    fn video_full(&self) -> bool {
        false
    }
    /// The player may exchange the completed unit for reusable assembly storage.
    /// Return true if the decoder needs a fresh keyframe.
    fn frame(&self, length_prefixed_nals: &mut Vec<u8>, timestamp90k: u32) -> bool;
    fn state(&self, state: &str);
    fn grant(&self, id: Option<String>);
}

#[derive(Default, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RtcStats {
    pub codec: Option<VideoCodec>,
    pub z1_active: bool,
    pub z1_rtt_ms: Option<f64>,
    pub z1_audio_recovered: u64,
    pub z1_motion_sent: u64,
    pub z1_boundaries_sent: u64,
    pub received_bytes: u64,
    pub frames_received: u64,
    pub packets_lost: u64,
    pub recovery_requests: u64,
    pub nack_requested_packets: u64,
    pub filled_after_nack: u64,
    pub fec_recovered_packets: u64,
    pub fec_confirmed_packets: u64,
    pub repair_percent: Option<u64>,
    pub control_status: Option<ControlStatus>,
    pub host_audio_state: Option<String>,
    pub host_audio_error: Option<String>,
    pub audio: Option<audio::PlaybackStats>,
    pub host_capture_fps: Option<f64>,
    pub windows_capture_api: Option<WindowsCaptureApi>,
    pub dxgi_event_active: Option<bool>,
    pub wgc_high_rate_active: Option<bool>,
    pub host_encoded_fps: Option<f64>,
    pub encoder_implementation: Option<String>,
    pub host_capture_to_encoded_ms: Option<f64>,
    pub host_rtp_write_ms: Option<f64>,
    pub host_encoded_to_last_rtp_ms: Option<f64>,
    pub host_encoded_to_last_rtp_p95_ms: Option<f64>,
    pub host_pacer_wait_ms: Option<f64>,
    pub host_send_queue_ms: Option<f64>,
    pub requested_bitrate_cap_kbps: Option<f64>,
    pub rtt_ms: Option<f64>,
    /// Sum over delivered access units of first payload arrival to assembly.
    pub buffer_total_ms: f64,
    pub capture_height_limit: Option<u32>,
    pub capture_width_limit: Option<u32>,
    pub video_profile: Option<&'static str>,
    pub target_fps: Option<u16>,
    pub video_bitrate_limit_mbps: Option<u8>,
}

impl RtcStats {
    fn update_host_profile(&mut self, msg: &Value) {
        let (profile, legacy_fps) = match msg["videoProfile"].as_str() {
            Some("game-60") => (Some("game-60"), Some(60)),
            Some("game-120") => (Some("game-120"), Some(120)),
            Some("desktop") => (Some("desktop"), Some(60)),
            _ => (None, None),
        };
        self.video_profile = profile;
        self.target_fps = match msg.get("targetFps") {
            Some(value) => value
                .as_u64()
                .and_then(|n| u16::try_from(n).ok())
                .filter(|n| crate::direct_sdp::FPS_RANGE.contains(n)),
            None => legacy_fps,
        };
        let size = |key: &str| msg[key].as_u64().and_then(|n| u32::try_from(n).ok());
        self.capture_height_limit = size("captureHeightLimit");
        self.capture_width_limit = size("captureWidthLimit");
        self.video_bitrate_limit_mbps = msg["videoBitrateLimitMbps"]
            .as_u64()
            .and_then(|n| u8::try_from(n).ok());
    }

    fn update_host_video(&mut self, sample: &Value) {
        self.control_status = ControlStatus::from_report(&sample["controlStatus"]);
        let measure = |name: &str| sample[name].as_f64().filter(|v| v.is_finite() && *v >= 0.);
        self.host_capture_fps = measure("captureFps");
        self.windows_capture_api = WindowsCaptureApi::from_report(&sample["windowsCaptureApi"]);
        self.dxgi_event_active = sample["dxgiEventActive"].as_bool();
        self.wgc_high_rate_active = sample["wgcHighRateActive"].as_bool();
        self.host_encoded_fps = measure("encodedFps");
        self.encoder_implementation = sample["encoderImplementation"]
            .as_str()
            .filter(|s| !s.is_empty() && s.len() <= 80 && !s.chars().any(char::is_control))
            .map(str::to_owned);
        self.host_capture_to_encoded_ms = measure("captureToEncodedMs");
        self.host_rtp_write_ms = measure("rtpWriteMs");
        self.host_encoded_to_last_rtp_ms = measure("encodedToLastRtpMs");
        self.host_encoded_to_last_rtp_p95_ms = measure("encodedToLastRtpP95Ms");
        self.host_pacer_wait_ms = measure("pacerWaitMs");
        self.host_send_queue_ms = measure("sendQueueMs");
        self.requested_bitrate_cap_kbps = measure("requestedBitrateCapKbps");
        self.repair_percent = sample["repairPercent"].as_u64();
        self.host_audio_state = sample["systemAudio"]["state"]
            .as_str()
            .and_then(|s| matches!(s, "ready" | "streaming" | "unavailable").then(|| s.to_owned()));
        self.host_audio_error = sample["systemAudio"]["error"]
            .as_str()
            .map(|e| e.chars().take(300).collect());
    }
}

struct State {
    events: Arc<dyn Events>,
    pc: Weak<RTCPeerConnection>,
    channel: OnceLock<Arc<RTCDataChannel>>,
    motion: OnceLock<Arc<RTCDataChannel>>,
    pointer: tokio::sync::Mutex<motion::Sender>,
    motion_pending: Notify,
    ssrc: OnceLock<u32>,
    z1: OnceLock<Arc<crate::z1::Link>>,
    z1_fallback: AtomicBool,
    audio_started: AtomicBool,
    audio_opened: OnceLock<bool>,
    playback: Mutex<Option<audio::Playback>>,
    repair_channel: OnceLock<Arc<RTCDataChannel>>,
    repair_active: AtomicBool,
    parity: mpsc::Sender<DataChannelMessage>,
    grant: Mutex<Option<String>>,
    ping: Mutex<RttProbe>,
    recovery: Mutex<Option<Instant>>,
    stats: Mutex<RtcStats>,
    ended: AtomicBool,
}

pub struct Peer {
    runtime: tokio::runtime::Handle,
    pc: Arc<RTCPeerConnection>,
    state: Arc<State>,
}

#[derive(Default)]
pub(crate) struct RttProbe {
    pending: Option<(u64, Instant)>,
}

impl RttProbe {
    // Heartbeats still renew the grant every second. Keep measuring the same
    // ping across ticks so a delayed pong is attributed to its actual send.
    pub(crate) fn sent(&mut self, seq: u64, now: Instant) -> bool {
        if self
            .pending
            .is_some_and(|(_, start)| now.duration_since(start) < Duration::from_secs(10))
        {
            return false;
        }
        self.pending.replace((seq, now)).is_some()
    }

    pub(crate) fn reply(&mut self, seq: u64, now: Instant) -> Option<Duration> {
        let (expected, start) = self.pending?;
        if seq != expected {
            return None;
        }
        self.pending = None;
        Some(now.duration_since(start))
    }
}

impl Peer {
    pub async fn start(
        offer_sdp: &str,
        events: Arc<dyn Events>,
        codec: VideoCodec,
    ) -> Result<(Self, String), String> {
        let mut media = MediaEngine::default();
        opus::register(&mut media).map_err(|e| e.to_string())?;
        codecs::register(&mut media, codec, true).map_err(|e| e.to_string())?;
        let offer =
            RTCSessionDescription::offer(offer_sdp.to_owned()).map_err(|e| e.to_string())?;
        let unavailable = match codec {
            VideoCodec::H264 => "The host did not offer a compatible H.264 stream.",
            VideoCodec::H265 => {
                "The host did not offer H.265. Choose H.264 in Settings → Streaming, or update Zet on the host and check that an HEVC encoder is available."
            }
        };
        if !codecs::permits(&offer, codec).map_err(|e| e.to_string())? {
            return Err(unavailable.into());
        }
        // The default generic NACK interceptor polls every 100 ms. Keep RTCP
        // reports and transport-CC but let the assembler request missing
        // packets while its independent 16 ms recovery deadline is still open.
        for parameter in ["", "pli"] {
            media.register_feedback(
                RTCPFeedback {
                    typ: "nack".into(),
                    parameter: parameter.into(),
                },
                RTPCodecType::Video,
            );
        }
        let interceptors =
            configure_twcc_receiver_only(configure_rtcp_reports(Registry::new()), &mut media)
                .map_err(|e| e.to_string())?;
        codecs::register_tail(&mut media).map_err(|e| e.to_string())?;
        let mut settings = SettingEngine::default();
        settings.set_include_loopback_candidate(true);
        let api = APIBuilder::new()
            .with_media_engine(media)
            .with_setting_engine(settings)
            .with_interceptor_registry(interceptors)
            .build();
        let pc = Arc::new(
            api.new_peer_connection(RTCConfiguration {
                bundle_policy: RTCBundlePolicy::MaxBundle,
                ..Default::default()
            })
            .await
            .map_err(|e| e.to_string())?,
        );
        let (parity, repair_messages) = mpsc::channel(256);
        let state = Arc::new(State {
            events,
            pc: Arc::downgrade(&pc),
            channel: OnceLock::new(),
            motion: OnceLock::new(),
            pointer: tokio::sync::Mutex::default(),
            motion_pending: Notify::new(),
            ssrc: OnceLock::new(),
            z1: OnceLock::new(),
            z1_fallback: AtomicBool::new(false),
            audio_started: AtomicBool::new(false),
            audio_opened: OnceLock::new(),
            playback: Mutex::default(),
            repair_channel: OnceLock::new(),
            repair_active: AtomicBool::new(false),
            parity,
            grant: Mutex::default(),
            ping: Mutex::default(),
            recovery: Mutex::default(),
            stats: Mutex::default(),
            ended: AtomicBool::new(false),
        });
        State::install(&state, &pc, repair_messages, codec);
        let peer = Peer {
            runtime: tokio::runtime::Handle::current(),
            pc,
            state,
        };
        peer.pc
            .set_remote_description(offer)
            .await
            .map_err(|e| e.to_string())?;
        let answer = peer
            .pc
            .create_answer(None)
            .await
            .map_err(|e| e.to_string())?;
        if !codecs::permits(&answer, codec).map_err(|e| e.to_string())? {
            return Err(unavailable.into());
        }
        let mut gathered = peer.pc.gathering_complete_promise().await;
        peer.pc
            .set_local_description(answer)
            .await
            .map_err(|e| e.to_string())?;
        tokio::time::timeout(Duration::from_secs(10), gathered.recv())
            .await
            .map_err(|_| "Timed out while gathering ICE candidates.")?;
        let answer = peer
            .pc
            .local_description()
            .await
            .ok_or("Could not create the WebRTC answer.")?;
        Ok((peer, answer.sdp))
    }

    pub async fn read_udp(self: Arc<Self>, viewer: crate::z1::Viewer, codec: VideoCodec) {
        let _ = self.state.z1.set(viewer.link.clone());
        let mut output = Video(self.state.clone(), false);
        udp::run(viewer, codec, &mut output).await;
        // A local receive error can leave the host sending sound to an
        // unread socket until its probe timeout. The control path is separate.
        let notify = !self.state.z1_fallback.load(Ordering::Acquire)
            && self.state.z1.get().is_some_and(|p| p.active());
        self.state.stop_z1();
        if notify && !self.state.ended.load(Ordering::Acquire) {
            let _ = self.state.send(json!({"type":"z1-fallback"})).await;
        }
    }

    pub fn stats(&self) -> RtcStats {
        let mut stats = self.state.stats.lock().unwrap().clone();
        if let Some(playback) = self.state.playback.lock().unwrap().as_ref() {
            stats.audio = Some(playback.stats());
        }
        stats
    }

    fn open_motion(&self) -> Option<&Arc<RTCDataChannel>> {
        self.state
            .motion
            .get()
            .filter(|channel| channel.ready_state() == RTCDataChannelState::Open)
    }

    #[cfg(test)]
    pub(crate) async fn wait_for_motion(&self) -> Arc<RTCDataChannel> {
        loop {
            if let Some(channel) = self.open_motion() {
                return channel.clone();
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }

    pub async fn input(&self, mut event: Value, grant: &str) -> Result<(), String> {
        let mut pointer = self.state.pointer.lock().await;
        if self.state.grant.lock().unwrap().as_deref() != Some(grant) {
            return Ok(());
        }
        let id = uuid::Uuid::parse_str(grant).map_err(|e| e.to_string())?;
        let channel = self.open_motion();
        if pointer.grant != Some(id) {
            if channel.is_none() && !self.state.z1.get().is_some_and(|path| path.active()) {
                // Older hosts and input received before the optional channel opens.
                if event["type"] == "key"
                    && let Some(repeat) = event.as_object_mut().and_then(|key| key.remove("repeat"))
                    && repeat == true
                {
                    return Ok(());
                }
                return self
                    .state
                    .send(json!({"type":"input","grant":grant,"event":event}))
                    .await;
            }
            self.state.send(pointer.begin(id)).await?;
        }
        if let Some(position) = motion::Position::read(&event) {
            if pointer.advance(position).is_none() {
                // Mode change or full signed displacement: close this epoch
                // before the next one, preserving every input unit.
                self.state.send(pointer.end(None)).await?;
                pointer
                    .advance(position)
                    .expect("an empty epoch accepts one OS movement");
            }
            let sent = if let Some(link) = self.state.z1.get()
                && link.active()
                && pointer.send_z1(link)
            {
                self.state.stats.lock().unwrap().z1_motion_sent += 1;
                // Even a continuous 1 kHz turn gets a reliable checkpoint.
                // A local UDP write cannot tell us whether the uplink is alive.
                pointer
                    .confirm_by
                    .get_or_insert_with(|| Instant::now() + Duration::from_millis(50));
                true
            } else if let Some(channel) = channel
                && channel.buffered_amount().await <= MOTION_BUFFER
                && channel
                    .send_text(pointer.snapshot().to_string())
                    .await
                    .is_ok()
            {
                if channel.max_retransmits().is_none() {
                    pointer.confirm_at = None;
                    pointer.confirm_by = None;
                    return Ok(());
                }
                true
            } else {
                false
            };
            // Confirm the last v3 sample after a pause. A blocked channel
            // instead gets a fixed deadline, even during continuous input.
            let now = Instant::now();
            let due = if sent {
                pointer
                    .confirm_by
                    .map_or(now + MOTION_QUIET, |at| at.min(now + MOTION_QUIET))
            } else {
                let retry = now + Duration::from_millis(4);
                pointer.confirm_at.map_or(retry, |at| at.min(retry))
            };
            if pointer.confirm_at.replace(due).is_none_or(|old| due < old) {
                self.state.motion_pending.notify_one();
            }
            return Ok(());
        }
        self.state.send(pointer.end(Some(&event))).await
    }

    pub async fn request_keyframe(&self) {
        self.state.request_keyframe();
    }

    pub async fn close(&self) {
        // Mark ended before allowing a potentially slow graceful send.
        if self.state.finish("closed")
            && let Some(channel) = self.state.channel.get()
        {
            let _ = tokio::time::timeout(
                Duration::from_millis(200),
                channel.send_text(r#"{"type":"bye"}"#),
            )
            .await;
        }
        let _ = self.pc.close().await;
    }
}

impl Drop for Peer {
    fn drop(&mut self) {
        // Cancelling a pending offer/answer must also close ICE sockets.
        if self.pc.connection_state() != RTCPeerConnectionState::Closed {
            self.state.finish("closed");
            let pc = self.pc.clone();
            self.runtime.spawn(async move {
                let _ = pc.close().await;
            });
        }
    }
}

impl State {
    fn install(
        this: &Arc<Self>,
        pc: &Arc<RTCPeerConnection>,
        repair_messages: mpsc::Receiver<DataChannelMessage>,
        requested: VideoCodec,
    ) {
        let s = Arc::downgrade(this);
        pc.on_peer_connection_state_change(Box::new(move |state| {
            let s = s.clone();
            Box::pin(async move {
                if let Some(s) = s.upgrade() {
                    match state {
                        RTCPeerConnectionState::Disconnected => s.end_remote("disconnected"),
                        RTCPeerConnectionState::Failed => s.end_remote("failed"),
                        RTCPeerConnectionState::Closed => {
                            s.finish("closed");
                        }
                        _ => {}
                    }
                }
            })
        }));
        let s = Arc::downgrade(this);
        let repair_messages = Arc::new(Mutex::new(Some(repair_messages)));
        pc.on_track(Box::new(move |track, _, _| {
            let s = s.clone();
            let repair_messages = repair_messages.clone();
            Box::pin(async move {
                if let Some(s) = s.upgrade() {
                    let codec = track.codec().capability;
                    if codec.mime_type.eq_ignore_ascii_case(MIME_TYPE_OPUS)
                        && codec.clock_rate == audio::RATE
                        && codec.channels == 2
                    {
                        if !s.audio_started.swap(true, Ordering::AcqRel) {
                            tokio::spawn(s.read_audio(track));
                        }
                    } else if codec.mime_type.eq_ignore_ascii_case(requested.mime())
                        && codec.clock_rate == 90_000
                        && s.ssrc.set(track.ssrc()).is_ok()
                    {
                        s.stop_z1();
                        s.stats.lock().unwrap().codec = Some(requested);
                        let parity = repair_messages.lock().unwrap().take().unwrap();
                        tokio::spawn(s.read_video(track, parity, requested));
                    } else {
                        s.end_remote("failed");
                    }
                }
            })
        }));
        let s = Arc::downgrade(this);
        pc.on_data_channel(Box::new(move |channel| {
            let s = s.clone();
            Box::pin(async move {
                if let Some(s) = s.upgrade() {
                    if channel.label() == video_repair::CHANNEL
                        && !channel.ordered()
                        && channel.max_retransmits() == Some(0)
                        && s.repair_channel.set(channel.clone()).is_ok()
                    {
                        let next = s.parity.clone();
                        channel.on_message(Box::new(move |msg| {
                            if !msg.is_string && msg.data.len() <= video_repair::MAX_MESSAGE {
                                let _ = next.try_send(msg);
                            }
                            Box::pin(async {})
                        }));
                    } else if matches!(
                        (channel.label(), channel.max_retransmits()),
                        (motion::CHANNEL, Some(0)) | (motion::LEGACY_CHANNEL, None)
                    ) && !channel.ordered()
                        && channel.max_packet_lifetime().is_none()
                        && s.motion.set(channel.clone()).is_ok()
                    {
                        // Outgoing only. The host sends nothing on this channel.
                    } else if channel.label() != "nuvion-input-v1"
                        || s.channel.set(channel.clone()).is_err()
                    {
                        let _ = channel.close().await;
                    } else {
                        s.attach(&channel);
                    }
                }
            })
        }));
    }

    fn stop_z1(&self) {
        self.z1_fallback.store(true, Ordering::Release);
        if let Some(path) = self.z1.get() {
            path.stop();
            let mut stats = self.stats.lock().unwrap();
            stats.z1_active = false;
            stats.z1_rtt_ms = None;
        }
    }

    fn finish(&self, state: &str) -> bool {
        if self.ended.swap(true, Ordering::AcqRel) {
            return false;
        }
        self.stop_z1();
        {
            let mut slot = self.grant.lock().unwrap();
            slot.take();
            self.events.grant(None);
        }
        let audio = self.playback.lock().unwrap().take().map(|p| p.stats());
        if audio.is_some() {
            self.stats.lock().unwrap().audio = audio;
        }
        self.events.state(state);
        true
    }

    fn end_remote(&self, state: &str) {
        if self.finish(state)
            && let Some(pc) = self.pc.upgrade()
        {
            // Connection callbacks run inside the library, outside teardown.
            tokio::spawn(async move {
                let _ = pc.close().await;
            });
        }
    }

    async fn send(&self, msg: Value) -> Result<(), String> {
        if self.ended.load(Ordering::Acquire) {
            return Err("The session has ended.".into());
        }
        let channel = self
            .channel
            .get()
            .ok_or("The control channel is not open yet.")?;
        if channel.ready_state() != RTCDataChannelState::Open {
            return Err("The control channel is closed.".into());
        }
        if channel.buffered_amount().await > 128 * 1024 {
            if matches!(msg["type"].as_str(), Some("ping" | "pong")) {
                return Ok(());
            }
            self.end_remote("failed");
            return Err("The control channel is congested.".into());
        }
        let text = msg.to_string();
        // Race a short input boundary against its mandatory ordered copy.
        // Both pass through the same grant and epoch check on the host. A
        // missing or overtaking datagram is completed by the ordered stream.
        if msg["type"] == "motion-end"
            && let Some(path) = self.z1.get()
            && path.active()
            && text.len() + crate::z1::OVERHEAD <= crate::z1::UP_MTU
            && path.try_send(crate::z1::BOUNDARY, text.as_bytes()).is_ok()
        {
            self.stats.lock().unwrap().z1_boundaries_sent += 1;
        }
        channel.send_text(text).await.map_err(|e| e.to_string())?;
        Ok(())
    }

    fn attach(self: &Arc<Self>, channel: &RTCDataChannel) {
        let weak = Arc::downgrade(self);
        channel.on_close(Box::new(move || {
            let s = weak.clone();
            Box::pin(async move {
                if let Some(s) = s.upgrade() {
                    s.end_remote("disconnected");
                }
            })
        }));
        let weak = Arc::downgrade(self);
        channel.on_message(Box::new(move |data| {
            let s = weak.clone();
            Box::pin(async move {
                if data.is_string
                    && data.data.len() <= 8192
                    && let Some(s) = s.upgrade()
                    && !s.ended.load(Ordering::Acquire)
                    && let Ok(msg) = serde_json::from_slice(&data.data)
                {
                    s.message(msg).await;
                }
            })
        }));
        let weak = Arc::downgrade(self);
        channel.on_open(Box::new(move || {
            Box::pin(async move {
                if let Some(s) = weak.upgrade()
                    && !s.ended.load(Ordering::Acquire)
                {
                    s.events.state("connected");
                    tokio::spawn(s.heartbeat());
                }
            })
        }));
    }

    async fn message(&self, msg: Value) {
        match msg["type"].as_str() {
            Some("z1-fallback") => self.stop_z1(),
            Some("grant") => {
                let grant = match &msg["id"] {
                    Value::String(id) if id.len() == 36 => Some(id.to_owned()),
                    Value::Null => None,
                    _ => return,
                };
                // Serialize publication with the final revoke, including a
                // callback already in progress when the session was closed.
                let mut slot = self.grant.lock().unwrap();
                if !self.ended.load(Ordering::Acquire) {
                    *slot = grant.clone();
                    self.events.grant(grant);
                }
            }
            Some("ping") => {
                if let Some(seq) = msg["seq"].as_u64() {
                    {
                        let mut stats = self.stats.lock().unwrap();
                        stats.update_host_video(&msg["hostVideo"]);
                        self.repair_active.store(
                            stats.repair_percent.is_some_and(|p| p != 0),
                            Ordering::Release,
                        );
                        stats.update_host_profile(&msg);
                    }
                    let _ = self.send(json!({"type":"pong","seq":seq})).await;
                }
            }
            Some("pong") => {
                if let Some(seq) = msg["seq"].as_u64()
                    && let Some(elapsed) = self.ping.lock().unwrap().reply(seq, Instant::now())
                {
                    self.stats.lock().unwrap().rtt_ms = Some(elapsed.as_secs_f64() * 1000.);
                }
            }
            Some("repair-mode") => {
                if let Some(active) = msg["active"].as_bool() {
                    self.repair_active.store(active, Ordering::Release);
                }
            }
            Some("bye") => self.end_remote("closed"),
            _ => {}
        }
    }

    fn add_repair_report(&self, message: &mut Value) {
        #[cfg(feature = "qa")]
        if std::env::var_os("ZET_QA_NO_VIDEO_REPAIR").is_some() {
            return;
        }
        let stats = self.stats.lock().unwrap();
        message["videoRepair"] =
            json!({"expired":stats.packets_lost, "recovered":stats.fec_confirmed_packets});
    }

    async fn confirm_motion(&self) -> Option<Instant> {
        let mut pointer = self.pointer.lock().await;
        let due = pointer.confirm_at?;
        let valid = self
            .grant
            .lock()
            .unwrap()
            .as_deref()
            .and_then(|id| uuid::Uuid::parse_str(id).ok())
            == pointer.grant;
        if valid {
            if due > Instant::now() {
                return Some(due);
            }
            if self.channel.get()?.buffered_amount().await > MOTION_BUFFER
                || self.send(pointer.snapshot()).await.is_err()
            {
                return Some(Instant::now() + MOTION_QUIET);
            }
        }
        pointer.confirm_at = None;
        pointer.confirm_by = None;
        None
    }

    async fn heartbeat(self: Arc<Self>) {
        let mut timer = tokio::time::interval(Duration::from_secs(1));
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut seq = 0u64;
        let mut confirm: Option<Instant> = None;
        while !self.ended.load(Ordering::Acquire) {
            tokio::select! {
                _ = timer.tick() => {}
                _ = self.motion_pending.notified() => {
                    confirm = self.confirm_motion().await;
                    continue;
                }
                _ = async { tokio::time::sleep_until(confirm.unwrap().into()).await }, if confirm.is_some() => {
                    confirm = self.confirm_motion().await;
                    continue;
                }
            }
            if self.ended.load(Ordering::Acquire) {
                break;
            }
            seq += 1;
            if self.ping.lock().unwrap().sent(seq, Instant::now()) {
                self.stats.lock().unwrap().rtt_ms = None;
            }
            let grant = self.grant.lock().unwrap().clone();
            let mut ping = json!({"type":"ping","seq":seq,"grant":grant,"bufferMode":"minimum"});
            self.add_repair_report(&mut ping);
            if self.send(ping).await.is_err() {
                self.end_remote("failed");
                break;
            }
        }
    }

    fn request_keyframe(self: &Arc<Self>) {
        if self.ended.load(Ordering::Acquire) {
            return;
        }
        // Repeat only after a keyframe could have arrived. A received
        // random-access unit clears the throttle.
        let rtt = self.stats.lock().unwrap().rtt_ms;
        let retry = rtt.map_or(KEYFRAME_RETRY_MAX, |ms| {
            Duration::from_secs_f64(ms / 500.).clamp(KEYFRAME_RETRY_MIN, KEYFRAME_RETRY_MAX)
        });
        let mut last = self.recovery.lock().unwrap();
        if last.is_some_and(|t| t.elapsed() < retry) {
            return;
        }
        *last = Some(Instant::now());
        self.stats.lock().unwrap().recovery_requests += 1;
        let state = self.clone();
        tokio::spawn(async move {
            if let (Some(pc), Some(&ssrc)) = (state.pc.upgrade(), state.ssrc.get()) {
                let pli = PictureLossIndication {
                    sender_ssrc: 0,
                    media_ssrc: ssrc,
                };
                let _ = pc.write_rtcp(&[Box::new(pli)]).await;
            }
            let mut request = json!({"type":"request-keyframe"});
            state.add_repair_report(&mut request);
            let _ = state.send(request).await;
        });
    }

    fn ensure_audio(&self) -> bool {
        *self
            .audio_opened
            .get_or_init(|| match audio::Playback::start() {
                Ok(backend) => {
                    let mut slot = self.playback.lock().unwrap();
                    if self.ended.load(Ordering::Acquire) {
                        return false;
                    }
                    *slot = Some(backend);
                    true
                }
                Err(error) => {
                    self.stats.lock().unwrap().audio = Some(audio::PlaybackStats {
                        error: Some(error),
                        ..Default::default()
                    });
                    false
                }
            })
    }

    async fn read_audio(self: Arc<Self>, track: Arc<TrackRemote>) {
        if !self.ensure_audio() {
            return;
        }
        let mut buf = [0u8; 2048];
        while !self.ended.load(Ordering::Acquire) {
            let Ok((packet, _)) = track.read(&mut buf).await else {
                break;
            };
            if let Some(playback) = self.playback.lock().unwrap().as_ref() {
                playback.push(packet);
            }
        }
        let last = self.playback.lock().unwrap().take().map(|p| p.stats());
        if let Some(stats) = last {
            self.stats.lock().unwrap().audio = Some(stats);
        }
    }

    async fn read_video(
        self: Arc<Self>,
        track: Arc<TrackRemote>,
        mut parity: mpsc::Receiver<DataChannelMessage>,
        codec: VideoCodec,
    ) {
        let mut receiver = video::Receiver::new(codec);
        let supports_nack = track
            .codec()
            .capability
            .rtcp_feedback
            .iter()
            .any(|fb| fb.typ == "nack" && fb.parameter.is_empty());
        if supports_nack {
            receiver.tail_id = track
                .params()
                .header_extensions
                .iter()
                .find(|ext| ext.uri == codecs::TAIL_URI)
                .and_then(|ext| u8::try_from(ext.id).ok());
        }
        let mut output = Video(self.clone(), supports_nack);
        let mut datagram = vec![0u8; u16::MAX as usize];
        while !self.ended.load(Ordering::Acquire) {
            let packet = receiver
                .read_with_repair(
                    track.read(&mut datagram),
                    &mut parity,
                    &self.repair_active,
                    &mut output,
                )
                .await;
            let Ok((packet, _)) = packet else {
                self.end_remote("disconnected");
                break;
            };
            let rtt = {
                let mut stats = self.stats.lock().unwrap();
                stats.received_bytes += packet.payload.len() as u64;
                stats.rtt_ms
            };
            receiver.set_rtt(rtt.map(|ms| Duration::from_secs_f64(ms / 1000.)));
            receiver.set_repair_enabled(self.repair_active.load(Ordering::Acquire));
            receiver.push(packet, Instant::now(), &mut output);
        }
    }
}

struct Video(Arc<State>, bool);
impl video::Output for Video {
    fn video_full(&self) -> bool {
        self.0.events.video_full()
    }
    fn unit(
        &mut self,
        bytes: &mut Vec<u8>,
        stamp: u32,
        elapsed: Duration,
        is_picture: bool,
        random_access: bool,
    ) {
        if self.0.ended.load(Ordering::Acquire) {
            return;
        }
        if random_access {
            self.0.recovery.lock().unwrap().take();
        }
        if is_picture {
            #[cfg(all(feature = "qa", target_os = "macos"))]
            udp::assembled(stamp, self.0.z1.get().is_some_and(|p| p.active()));
            let mut stats = self.0.stats.lock().unwrap();
            stats.frames_received += 1;
            stats.buffer_total_ms += elapsed.as_secs_f64() * 1000.;
        }
        if self.0.events.frame(bytes, stamp) {
            self.0.request_keyframe();
        }
    }
    fn loss(&mut self, packets: u16) {
        // Start retaining media before requesting a fresh IDR. The host can
        // protect it before the reliable mode notification reaches us.
        if self.0.repair_channel.get().is_some() {
            self.0.repair_active.store(true, Ordering::Release);
        }
        self.0.stats.lock().unwrap().packets_lost += u64::from(packets);
    }
    fn nack(&mut self, missing: &[u16]) {
        if !self.1 {
            return;
        }
        let (Some(pc), Some(&media_ssrc)) = (self.0.pc.upgrade(), self.0.ssrc.get()) else {
            return;
        };
        let packet = TransportLayerNack {
            sender_ssrc: 0,
            media_ssrc,
            nacks: nack_pairs_from_sequence_numbers(missing),
        };
        self.0.stats.lock().unwrap().nack_requested_packets += missing.len() as u64;
        tokio::spawn(async move {
            let _ = pc.write_rtcp(&[Box::new(packet)]).await;
        });
    }
    fn filled_after_nack(&mut self) {
        if self.1 || self.0.z1.get().is_some_and(|path| path.active()) {
            self.0.stats.lock().unwrap().filled_after_nack += 1;
        }
    }
    fn fec_recovered(&mut self) {
        self.0.stats.lock().unwrap().fec_recovered_packets += 1;
    }
    fn fec_confirmed(&mut self, packets: u16) {
        self.0.stats.lock().unwrap().fec_confirmed_packets += u64::from(packets);
    }
    fn recover(&mut self) {
        self.0.request_keyframe();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rtt_survives_intervening_heartbeats_and_expires_an_unanswered_probe() {
        let mut probe = RttProbe::default();
        let start = Instant::now();
        let second = Duration::from_secs(1);
        assert!(!probe.sent(1, start));
        assert!(!probe.sent(2, start + second));
        assert!(probe.reply(2, start + second).is_none());
        assert_eq!(probe.reply(1, start + 2 * second), Some(2 * second));
        assert!(probe.reply(1, start + 2 * second).is_none());
        assert!(!probe.sent(3, start + 2 * second));
        assert!(probe.sent(13, start + 12 * second));
        assert!(probe.reply(3, start + 12 * second).is_none());
        assert_eq!(probe.reply(13, start + 13 * second), Some(second));
    }

    #[test]
    fn reports_host_target_for_current_and_legacy_profiles() {
        let mut stats = RtcStats::default();
        for (msg, expected) in [
            (
                json!({"videoProfile":"game-120","targetFps":165}),
                Some(165),
            ),
            (json!({"videoProfile":"game-120"}), Some(120)),
            (json!({"videoProfile":"game-60","targetFps":1}), None),
            (json!({"videoProfile":"desktop"}), Some(60)),
            (json!({}), None),
        ] {
            stats.update_host_profile(&msg);
            assert_eq!(stats.target_fps, expected);
        }
    }
    #[test]
    fn host_video_snapshot_expires_when_peer_omits_or_withdraws_metrics() {
        let mut s = RtcStats::default();
        s.update_host_video(&json!({"captureFps":57,"encodedFps":38,"sendQueueMs":210.2,"requestedBitrateCapKbps":25000,"encoderImplementation":"nvd3d11h264enc","captureToEncodedMs":4.25,"rtpWriteMs":0.8,"encodedToLastRtpMs":9.25,"encodedToLastRtpP95Ms":14,"pacerWaitMs":0,"wgcHighRateActive":true,"controlStatus":"multiple-displays"}));
        assert_eq!(s.control_status, Some(ControlStatus::MultipleDisplays));
        assert_eq!(s.requested_bitrate_cap_kbps, Some(25_000.));
        assert_eq!(s.encoder_implementation.as_deref(), Some("nvd3d11h264enc"));
        assert_eq!(s.host_capture_to_encoded_ms, Some(4.25));
        assert_eq!(s.host_rtp_write_ms, Some(0.8));
        assert_eq!(s.host_encoded_to_last_rtp_ms, Some(9.25));
        assert_eq!(s.host_encoded_to_last_rtp_p95_ms, Some(14.));
        assert_eq!(s.host_pacer_wait_ms, Some(0.));
        assert_eq!(s.wgc_high_rate_active, Some(true));
        assert_eq!(
            (s.host_capture_fps, s.host_encoded_fps, s.host_send_queue_ms),
            (Some(57.), Some(38.), Some(210.2))
        );
        s.update_host_video(&json!({"windowsCaptureApi":"dxgi","dxgiEventActive":true,"captureFps":13,"encodedFps":60}));
        assert_eq!(s.dxgi_event_active, Some(true));
        assert_eq!(s.host_encoded_to_last_rtp_ms, None);
        assert_eq!(s.host_encoded_to_last_rtp_p95_ms, None);
        assert_eq!(s.host_pacer_wait_ms, None);
        assert_eq!(s.windows_capture_api, Some(WindowsCaptureApi::Dxgi));
        assert_eq!(s.host_capture_fps, Some(13.0));
        assert!(s.wgc_high_rate_active.is_none());
        s.update_host_video(&json!({"windowsCaptureApi":"dxgi","dxgiEventActive":false}));
        assert_eq!(s.dxgi_event_active, Some(false));
        s.update_host_video(&json!({"encodedFps":0,"captureFps":-1,"sendQueueMs":"5"}));
        assert_eq!(s.dxgi_event_active, None);
        assert!(s.windows_capture_api.is_none());
        assert_eq!(
            (s.host_capture_fps, s.host_encoded_fps, s.host_send_queue_ms),
            (None, Some(0.), None)
        );
        s.update_host_video(&Value::Null);
        assert!(s.control_status.is_none());
        assert!(s.host_encoded_fps.is_none());
        assert!(s.requested_bitrate_cap_kbps.is_none());
        assert!(s.wgc_high_rate_active.is_none());
        assert!(s.encoder_implementation.is_none());
        assert!(s.host_capture_to_encoded_ms.is_none());
        assert!(s.host_rtp_write_ms.is_none());
    }
}
