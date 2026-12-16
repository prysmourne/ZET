//! A native host shares a locally selected source with one approved
//! viewer at a time. Input has a separate, revocable lease.
mod bitrate;
mod capture_stats;
mod control;
mod media;
mod stream_stats;
mod transport;
mod z1;

use self::{
    bitrate::initial_bitrate,
    capture_stats::CaptureInterval,
    control::Control,
    stream_stats::Counters,
    transport::{Event, InputSink, Message, Transport},
};
use crate::{
    capture::{self, Config, Frame, Source, SourceKind, Stream},
    direct::{HostIdentity, Identity, Request},
    direct_sdp::{FPS_RANGE, Invitation},
    input::{ControlStatus, InputEvent},
    ip_access::Binding,
    metrics::Recording,
    port_mapping::MappingStatus,
    preview::SourcePreview,
    resolution::Dimensions,
};
pub(crate) use bitrate::BITRATE_PRESETS;
use serde_json::{Value, json};
use std::{
    net::{IpAddr, SocketAddr},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::{
    sync::{Notify, mpsc, watch},
    time::{self, MissedTickBehavior},
};
use uuid::Uuid;

// The encoder needs a moment to deliver a requested IDR. A request inside
// this interval waits for it instead of being lost.
const KEYFRAME_INTERVAL: Duration = Duration::from_millis(300);

#[derive(Clone, Debug)]
pub struct HostOptions {
    pub limit: Option<Dimensions>,
    pub fps: u16,
    pub bitrate_mbps: Option<u8>,
    pub game: bool,
    pub system_audio: bool,
    pub bind: SocketAddr,
    pub port_mapping: bool,
}

impl HostOptions {
    fn validate(&self) -> Result<(), String> {
        if let Some(size) = self.limit {
            size.validate()?;
        }
        if !FPS_RANGE.contains(&self.fps)
            || self
                .bitrate_mbps
                .is_some_and(|v| !BITRATE_PRESETS.contains(&v))
        {
            return Err("Check the resolution, bitrate and frame rate (30–240 FPS).".into());
        }
        Ok(())
    }
    fn profile(&self, fps: u16) -> &'static str {
        if !self.game {
            "desktop"
        } else if fps <= 60 {
            "game-60"
        } else {
            "game-120"
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum HostPhase {
    #[default]
    Preparing,
    Waiting,
    Connecting,
    Connected,
    Closed,
    Failed,
}

#[derive(Clone, Default)]
pub struct HostSnapshot {
    pub phase: HostPhase,
    pub message: String,
    pub key: String,
    pub bound: Option<SocketAddr>,
    pub addresses: Vec<SocketAddr>,
    pub requests: Vec<Request>,
    pub mapping: Option<MappingStatus>,
    pub control_status: ControlStatus,
    pub control: bool,
    pub tcp_seen: bool,
    // The launcher can take many snapshots between telemetry samples.
    pub stats: Arc<Value>,
    pub recording: bool,
    pub saved_log: Option<PathBuf>,
}

enum Command {
    Approve(IpAddr, Uuid, bool),
    Reject(IpAddr, Uuid),
    Control(bool, u64),
}

struct Shared {
    allow_control: bool,
    source_kind: SourceKind,
    view: Mutex<HostSnapshot>,
    windows_capture: std::sync::OnceLock<Value>,
    control: Mutex<Control>,
    record: Mutex<Option<(PathBuf, Recording)>>,
    write: Mutex<()>,
    stop: watch::Sender<Option<String>>,
    done: watch::Sender<bool>,
    input_failed: Notify,
}

impl Shared {
    fn new(allow_control: bool, source_kind: SourceKind) -> Self {
        Self {
            allow_control,
            source_kind,
            view: Mutex::new(HostSnapshot::default()),
            windows_capture: Default::default(),
            control: Mutex::default(),
            record: Mutex::default(),
            write: Mutex::default(),
            stop: watch::channel(None).0,
            done: watch::channel(false).0,
            input_failed: Notify::new(),
        }
    }
    fn note(&self, message: String) {
        self.view.lock().unwrap().message = message;
    }

    fn input(&self, grant: Uuid, event: InputEvent) {
        let mut control = self.control.lock().unwrap();
        let geometry = control.geometry;
        if let Err(err) = control.input(grant, event, geometry) {
            control.invalidate();
            let mut view = self.view.lock().unwrap();
            view.control = false;
            view.message = err;
            self.input_failed.notify_one();
        }
    }

    fn revoke(&self) -> u64 {
        let mut control = self.control.lock().unwrap();
        let revision = control.invalidate();
        self.view.lock().unwrap().control = false;
        revision
    }

    fn grant(
        &self,
        revision: u64,
        geometry: Option<control::Geometry>,
    ) -> Result<Option<Uuid>, String> {
        if !self.allow_control || self.source_kind != SourceKind::Display {
            return Ok(None);
        }
        let mut control = self.control.lock().unwrap();
        let id = control.grant(revision, geometry)?;
        if id.is_some() {
            self.view.lock().unwrap().control = true;
        }
        Ok(id)
    }

    fn control_status(
        &self,
        sent_frame: bool,
        geometry: Option<control::Geometry>,
    ) -> ControlStatus {
        if !self.allow_control {
            return ControlStatus::Demonstration;
        }
        if !cfg!(any(windows, target_os = "macos")) {
            return ControlStatus::UnsupportedHost;
        }
        match self.source_kind {
            SourceKind::Window => ControlStatus::Window,
            SourceKind::Device => ControlStatus::Device,
            SourceKind::Display if !sent_frame => ControlStatus::WaitingForFrame,
            SourceKind::Display => match (capture::active_display_count(), geometry) {
                (Some(n), _) if n > 1 => ControlStatus::MultipleDisplays,
                (Some(1), Some(_)) => ControlStatus::Ready,
                _ => ControlStatus::DisplayUnavailable,
            },
        }
    }

    fn grant_trusted(
        &self,
        pending: &mut bool,
        geometry: Option<control::Geometry>,
    ) -> Result<Option<Uuid>, String> {
        if !*pending
            || !self.allow_control
            || !cfg!(any(windows, target_os = "macos"))
            || geometry.is_none()
        {
            return Ok(None);
        }
        *pending = false;
        // Revision zero belongs to the fresh session. Any local grant or revoke
        // invalidates it synchronously, including while the first frame is sent.
        self.grant(0, geometry)
    }

    fn record(&self, directory: Option<PathBuf>) {
        let _io = self.write.lock().unwrap();
        let previous = self.record.lock().unwrap().take();
        if let Some((dir, mut log)) = previous {
            match log.save(&dir) {
                Ok(path) => {
                    let mut v = self.view.lock().unwrap();
                    v.saved_log = Some(path);
                    v.recording = false;
                }
                Err(err) => {
                    *self.record.lock().unwrap() = Some((dir, log));
                    self.note(err);
                }
            }
        } else if let Some(dir) = directory {
            let mut v = self.view.lock().unwrap();
            if v.phase == HostPhase::Connected && self.stop.borrow().is_none() {
                *self.record.lock().unwrap() =
                    Some((dir, Recording::host(&v.stats, self.windows_capture.get())));
                v.recording = true;
                v.saved_log = None;
            }
        }
    }

    fn sample(&self, value: Value, capture: CaptureInterval) {
        if let Some((_, log)) = self.record.lock().unwrap().as_mut() {
            let mut row = value.clone();
            capture.add_to(&mut row);
            log.sample(row);
        }
        self.view.lock().unwrap().stats = Arc::new(value);
    }
}

pub struct Host {
    shared: Arc<Shared>,
    commands: mpsc::UnboundedSender<Command>,
    runtime: tokio::runtime::Handle,
}

impl Host {
    #[cfg(all(feature = "qa", target_os = "macos"))]
    pub fn start(source: Source, options: HostOptions) -> Result<Self, String> {
        Self::launch(source, options, None, true)
    }
    pub fn start_named(
        source: Source,
        options: HostOptions,
        identity: Identity,
        allow_control: bool,
        previews: Arc<SourcePreview>,
    ) -> Result<Self, String> {
        identity.validate()?;
        Self::launch(source, options, Some((identity, previews)), allow_control)
    }
    fn launch(
        source: Source,
        options: HostOptions,
        pairing: Option<(Identity, Arc<SourcePreview>)>,
        allow_control: bool,
    ) -> Result<Self, String> {
        options.validate()?;
        let runtime =
            tokio::runtime::Handle::try_current().map_err(|_| "Zet networking is unavailable.")?;
        let shared = Arc::new(Shared::new(allow_control, source.kind()));
        let (commands, queue) = mpsc::unbounded_channel();
        runtime.spawn(serve(shared.clone(), source, options, pairing, queue));
        Ok(Self {
            shared,
            commands,
            runtime,
        })
    }
    pub fn snapshot(&self) -> HostSnapshot {
        self.shared.view.lock().unwrap().clone()
    }
    #[cfg(all(feature = "qa", target_os = "macos"))]
    pub fn approve(&self, ip: IpAddr, request: Uuid) {
        self.approve_with_trust(ip, request, false);
    }
    pub fn approve_with_trust(&self, ip: IpAddr, request: Uuid, trust: bool) {
        let _ = self.commands.send(Command::Approve(ip, request, trust));
    }
    pub fn reject(&self, ip: IpAddr, request: Uuid) {
        let _ = self.commands.send(Command::Reject(ip, request));
    }
    pub fn set_control(&self, allowed: bool) {
        // Revoke locally before a network backlog or an earlier enable can
        // deliver another input. The revision fences queued UI grant operations.
        let revision = self.shared.revoke();
        let _ = self.commands.send(Command::Control(allowed, revision));
    }
    pub fn record(&self, dir: PathBuf) {
        let shared = self.shared.clone();
        self.runtime
            .spawn_blocking(move || shared.record(Some(dir)));
    }
    pub fn stop(&self) {
        self.shared.revoke();
        transport::end(&self.shared.stop, String::new());
    }
    pub fn completion(&self) -> watch::Receiver<bool> {
        self.shared.done.subscribe()
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        self.stop();
    }
}

async fn serve(
    shared: Arc<Shared>,
    selected: Source,
    mut options: HostOptions,
    pairing: Option<(Identity, Arc<SourcePreview>)>,
    mut commands: mpsc::UnboundedReceiver<Command>,
) {
    let mut stop = shared.stop.subscribe();
    let mut binding = None;
    let mut rtc = None;
    let run = async {
        let id = Uuid::new_v4();
        let (tx, mut events) = mpsc::channel(256);
        let hevc_available = capture::supports_hevc(&selected, options.fps).await;
        let endpoint = shared.clone();
        let input: InputSink = Arc::new(move |grant, event| endpoint.input(grant, event));
        rtc = Some(
            Transport::new(
                tx,
                shared.stop.clone(),
                input.clone(),
                Some(options.bind.ip()),
                options.system_audio,
                hevc_available,
            )
            .await?,
        );
        let rtc = rtc.as_mut().unwrap();
        let keys = crate::z1::KeyPair::new();
        let mut offer = rtc.offer(id).await?;
        offer.z1 = keys.as_ref().map(|k| k.public);
        let identity = if let Some((identity, previews)) = pairing {
            let dir = crate::address_book::directory()?;
            Some(
                tokio::task::spawn_blocking(move || {
                    HostIdentity::load(&dir, identity, Some(previews))
                })
                .await
                .map_err(|e| e.to_string())??,
            )
        } else {
            None
        };
        binding = Some(
            Binding::for_host(
                options.bind,
                offer,
                identity,
                hevc_available,
                options.port_mapping,
            )
            .await?,
        );
        let binding = binding.as_mut().unwrap();
        {
            let mut v = shared.view.lock().unwrap();
            v.key = binding.signaling.pairing_code().to_owned();
            v.bound = Some(binding.signaling.local_addr());
            v.addresses = binding.addresses();
            v.phase = HostPhase::Waiting;
            v.message.clear();
        }
        let answer = wait_for_answer(&shared, binding, &mut commands).await?;
        let endpoint = shared.clone();
        let trusted_view = binding
            .signaling
            .watch_paired_viewer(move || {
                endpoint.revoke();
                transport::end(&endpoint.stop, "Trusted access was removed.".into());
            })
            .await?;
        let fps = answer.video.fps.map_or(options.fps, |n| n.min(options.fps));
        if let Some(request) = answer.video.resolution {
            options.limit = request.limit();
        }
        {
            let mut v = shared.view.lock().unwrap();
            v.requests = binding.signaling.requests();
            v.phase = HostPhase::Connecting;
            v.message = "Connecting the encrypted video stream…".into();
        }
        let codec = rtc.answer(&answer).await?;
        time::timeout(Duration::from_secs(25), async {
            while let Some(event) = events.recv().await {
                if matches!(event, Event::Open) {
                    return Ok(());
                }
            }
            Err("The control channel closed.".to_string())
        })
        .await
        .map_err(|_| "The client could not establish a UDP connection to the host.")??;
        if let (Some(keys), Some(public), Some(route)) = (keys, answer.z1, binding.z1.take()) {
            rtc.start_z1(route, keys, public, id, input).await;
        }
        shared.note("Starting capture of the selected source…".into());
        let rates = bitrate::MediaRates::new(
            initial_bitrate(
                options.bitrate_mbps,
                options.limit.map(|s| (s.width, s.height)),
                fps,
            ),
            rtc.sound_stats().is_some(),
            Default::default(),
            rtc.using_z1(),
        );
        let source = Stream::start(
            selected,
            Config {
                codec,
                limit: options.limit,
                fps,
                bitrate_bps: rates.video,
            },
        )
        .await?;
        #[cfg(windows)]
        shared.windows_capture.get_or_init(|| {
            json!({
                "source": source.capture_description(),
                "activeApi": source.capture_backend(),
                "adapters": source.adapter_description()
            })
        });
        rtc.start_audio();
        {
            let mut v = shared.view.lock().unwrap();
            v.phase = HostPhase::Connected;
            v.message = "Client connected. Sharing the selected source.".into();
            let (width, height) = source.dimensions();
            v.stats = Arc::new(json!({
                "codec": codec.mime(),
                "width": width,
                "height": height,
                "captureWidthLimit": options.limit.map(|s| s.width),
                "captureHeightLimit": options.limit.map(|s| s.height),
                "targetFps": fps,
                "videoProfile": options.profile(fps),
                "videoBitrateLimitMbps": options.bitrate_mbps
            }));
        }
        let queue = SessionQueue {
            commands,
            events,
            automatic_input: trusted_view.as_ref().is_some_and(|watch| watch.trusted()),
        };
        // Keep the revocation guard alive across ICE, capture and media delivery.
        stream(&shared, source, rtc, binding, &options, fps, queue).await
    };
    let result = tokio::select! {
        biased;
        result = stop.wait_for(Option::is_some) => {
            match result.ok().and_then(|slot| slot.clone()) {
                Some(reason) if !reason.is_empty() => Err(reason),
                _ => Ok(()),
            }
        }
        result = run => result,
    };
    shared.revoke();
    {
        let mut v = shared.view.lock().unwrap();
        v.control_status = ControlStatus::WaitingForFrame;
        v.key.clear();
        v.requests.clear();
        v.mapping = None;
        match result {
            Ok(()) => {
                v.phase = HostPhase::Closed;
                v.message = "Screen sharing ended.".into();
            }
            Err(e) => {
                v.phase = HostPhase::Failed;
                v.message = e;
            }
        }
    }
    let save = shared.clone();
    tokio::join!(close_network(rtc, binding), async {
        let _ = tokio::task::spawn_blocking(move || save.record(None)).await;
    });
    shared.done.send_replace(true);
}

async fn close_network(rtc: Option<Transport>, mut binding: Option<Binding>) {
    // Stop admissions and preview jobs immediately. Keep only the UDP bridge
    // and its mapping alive until the peer connection has finished closing.
    if let Some(binding) = &mut binding {
        binding.signaling.suspend();
    }
    if let Some(rtc) = rtc {
        rtc.close().await;
    }
    if let Some(binding) = binding {
        binding.close().await;
    }
}

fn update_requests(view: &mut HostSnapshot, binding: &Binding) {
    view.requests = binding.signaling.requests();
    view.tcp_seen = binding.signaling.tcp_seen();
    view.mapping = binding.mapping.as_ref().map(|m| m.status());
}

fn handle_request(
    shared: &Arc<Shared>,
    command: Command,
    binding: &mut Binding,
) -> Result<(), String> {
    match command {
        Command::Approve(ip, id, false) => binding.signaling.approve_request(ip, id),
        Command::Approve(ip, id, true) => {
            // File creation/fsync must not stall the currently streaming viewer.
            let decision = binding.signaling.approve_trusting(ip, id);
            let shared = shared.clone();
            tokio::spawn(async move {
                if let Err(e) = decision.await {
                    shared.note(e);
                }
            });
            Ok(())
        }
        Command::Reject(ip, id) => binding.signaling.reject_request(ip, id),
        Command::Control(..) => Ok(()),
    }
}

async fn wait_for_answer(
    shared: &Arc<Shared>,
    binding: &mut Binding,
    commands: &mut mpsc::UnboundedReceiver<Command>,
) -> Result<Invitation, String> {
    let answered = binding.signaling.answer_signal();
    // Request cards have no change signal of their own.
    let mut poll = time::interval(Duration::from_millis(125));
    poll.set_missed_tick_behavior(MissedTickBehavior::Skip);
    if let Some(answer) = binding.answer().await? {
        return Ok(answer);
    }
    loop {
        tokio::select! {
            _=answered.notified()=>if let Some(answer) = binding.answer().await? { return Ok(answer); },
            _=poll.tick()=>update_requests(&mut shared.view.lock().unwrap(),binding),
            command=commands.recv()=>{
                if let Err(error)=handle_request(shared,command.ok_or("Host window closed.")?,binding) {shared.note(error);}
            }
        }
    }
}

struct SessionQueue {
    commands: mpsc::UnboundedReceiver<Command>,
    events: mpsc::Receiver<Event>,
    automatic_input: bool,
}

enum Update {
    Sample,
    RtcpKeyframe,
    KeyframeDue,
    Feedback,
    InputFailed,
    Frame(Frame),
    Sent(transport::SentFrame),
    Remote(Event),
    Local(Command),
}

#[derive(Clone, Copy)]
enum KeyframePath {
    Rtcp = 1,
    Control = 2,
}

struct KeyframeRequests {
    next_allowed: Instant,
    served: u8,
    pending: u8,
}

impl KeyframeRequests {
    fn new(now: Instant) -> Self {
        Self {
            next_allowed: now,
            served: 0,
            pending: 0,
        }
    }

    fn take_due(&mut self, path: Option<KeyframePath>, now: Instant) -> bool {
        if let Some(path) = path {
            let bit = path as u8;
            // Zet sends one loss report over both RTCP and the control channel.
            // A repeat on the same path is a retry. Keep it until its deadline.
            if now < self.next_allowed && self.served & bit == 0 {
                self.served |= bit;
            } else {
                self.pending |= bit;
            }
        }
        if self.pending == 0 || now < self.next_allowed {
            return false;
        }
        self.served = std::mem::take(&mut self.pending);
        self.next_allowed = now + KEYFRAME_INTERVAL;
        true
    }
}

async fn stream(
    shared: &Arc<Shared>,
    mut source: Stream,
    rtc: &mut Transport,
    binding: &mut Binding,
    options: &HostOptions,
    fps: u16,
    mut queue: SessionQueue,
) -> Result<(), String> {
    let now = Instant::now();
    let mut counters = Counters::new(
        now,
        source.stats(),
        initial_bitrate(options.bitrate_mbps, Some(source.dimensions()), fps),
        rtc.sound_stats().is_some(),
        rtc.using_z1(),
    );
    source.set_bitrate(counters.rates.video);
    let mut pacer = transport::Pacer::new(now, fps);
    // A separate task keeps pacing frames while this loop awaits other work.
    // Dropping it, including when the stream ends, stops the frame at once.
    struct Sending(tokio::task::JoinHandle<Result<transport::SentFrame, String>>);
    impl Drop for Sending {
        fn drop(&mut self) {
            self.0.abort();
        }
    }
    let mut sending: Option<Sending> = None;
    let mut tick = time::interval_at(
        time::Instant::now() + Duration::from_secs(1),
        Duration::from_secs(1),
    );
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut feedback = time::interval(Duration::from_millis(if rtc.using_z1() { 25 } else { 100 }));
    feedback.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut presented_source = false;
    let mut keyframes = KeyframeRequests::new(now);
    loop {
        let busy = sending.is_some();
        let update = tokio::select! {
            _ = tick.tick() => Update::Sample,
            _ = rtc.keyframe_requested() => Update::RtcpKeyframe,
            _ = async { time::sleep_until(keyframes.next_allowed.into()).await }, if keyframes.pending != 0 => Update::KeyframeDue,
            _ = feedback.tick() => Update::Feedback,
            _ = rtc.pressure() => Update::Feedback,
            _ = shared.input_failed.notified() => Update::InputFailed,
            frame = source.next_frame(), if !busy => Update::Frame(frame?),
            // The branch expression is evaluated even when disabled, so unwrap lazily.
            result = async { (&mut sending.as_mut().unwrap().0).await }, if busy => {
                Update::Sent(result.map_err(|e| e.to_string())??)
            }
            event = queue.events.recv() => Update::Remote(event.ok_or("The control channel closed.")?),
            command = queue.commands.recv() => match command {
                Some(cmd) => Update::Local(cmd),
                None => return Ok(()),
            },
        };
        if !busy && rtc.fallback_if_needed().await? {
            source.request_keyframe();
        }
        let mut input_error = Ok(());
        let mut repair = None;
        let mut ready_for_input = false;
        match update {
            Update::Sample => {
                let now = Instant::now();
                let geometry = source.control_geometry();
                let status = shared.control_status(presented_source, geometry);
                ready_for_input = status == ControlStatus::Ready;
                {
                    let mut v = shared.view.lock().unwrap();
                    update_requests(&mut v, binding);
                    v.control_status = status;
                }
                {
                    let mut control = shared.control.lock().unwrap();
                    control.geometry = geometry;
                    input_error = control.validate(geometry, now);
                }
                let seq = counters.ping(now);
                let (mut row, capture) = counters.sample(&source, options, fps, rtc, now).await;
                row["controlStatus"] = json!(status);
                row["transport"] = json!(if rtc.using_z1() { "Z1" } else { "WebRTC" });
                rtc.try_send(json!({
                    "type": "ping",
                    "seq": seq,
                    "grant": null,
                    "captureWidthLimit": options.limit.map(|s| s.width),
                    "captureHeightLimit": options.limit.map(|s| s.height),
                    "targetFps": fps,
                    "videoProfile": options.profile(fps),
                    "videoBitrateLimitMbps": options.bitrate_mbps,
                    "hostVideo": {
                        "controlStatus": status,
                        "captureFps": if row["windowsCaptureApi"] == "dxgi" {
                            &row["desktopUpdateFps"]
                        } else {
                            &row["sourceFps"]
                        },
                        "windowsCaptureApi": row["windowsCaptureApi"],
                        "dxgiEventActive": row["dxgiEventActive"],
                        "wgcHighRateActive": row["wgcHighRateActive"],
                        "encodedFps": row["fps"],
                        "encoderImplementation": row["encoderImplementation"],
                        "captureToEncodedMs": row["captureToEncodedMs"],
                        "rtpWriteMs": row["rtpWriteMs"],
                        "encodedToLastRtpMs": row["encodedToLastRtpMs"],
                        "encodedToLastRtpP95Ms": row["encodedToLastRtpP95Ms"],
                        "pacerWaitMs": row["pacerWaitMs"],
                        "requestedBitrateCapKbps": row["requestedBitrateCapKbps"],
                        "repairPercent": row["repairPercent"],
                        "systemAudio": row["systemAudio"],
                        "sendQueueMs": row["sendQueueMs"]
                    }
                }))
                .await?;
                shared.sample(row, capture);
            }
            Update::Feedback => {
                let now = Instant::now();
                input_error = shared.control.lock().unwrap().release_idle(now);
                counters.react(&source, rtc, now);
            }
            Update::InputFailed => {
                if !shared.view.lock().unwrap().control {
                    rtc.send(json!({"type":"grant","id":null})).await?;
                }
            }
            Update::Frame(frame) => {
                let now = Instant::now();
                let z1 = rtc.using_z1();
                let pace = counters.pacing_rate(z1);
                pacer.prepare(
                    now,
                    fps,
                    pace,
                    frame.annex_b.len(),
                    counters.can_finish_early(now),
                    if z1 { 0 } else { counters.burst_rate(now) },
                );
                sending = Some(Sending(rtc.send_frame(frame, pacer, pace)?));
            }
            Update::Sent(sent) => {
                sending = None;
                pacer = sent.pacer;
                if counters.sent(&sent) && !presented_source {
                    presented_source = true;
                    let geometry = source.control_geometry();
                    let status = shared.control_status(true, geometry);
                    ready_for_input = status == ControlStatus::Ready;
                    shared.control.lock().unwrap().geometry = geometry;
                    shared.view.lock().unwrap().control_status = status;
                }
            }
            Update::Remote(Event::Message(msg)) => match msg {
                Message::Ping {
                    seq,
                    grant,
                    buffer,
                    video_repair,
                } => {
                    if let Some(report) = video_repair {
                        counters
                            .feedback(report, Instant::now(), &source, rtc)
                            .await?;
                    }
                    counters.buffer = match buffer.as_deref() {
                        Some("minimum") => Some("minimum"),
                        Some("auto") => Some("auto"),
                        Some("unsupported") => Some("unsupported"),
                        _ => None,
                    };
                    input_error =
                        shared
                            .control
                            .lock()
                            .unwrap()
                            .renew(grant, seq, source.control_geometry());
                    rtc.try_send(json!({"type": "pong", "seq": seq})).await?;
                }
                Message::Pong { seq } => counters.pong(seq, Instant::now(), rtc.z1_rtt_ms()),
                Message::Input { .. }
                | Message::MotionBegin { .. }
                | Message::Motion { .. }
                | Message::MotionEnd { .. } => {}
                Message::RequestKeyframe { video_repair } => {
                    if let Some(report) = video_repair {
                        counters
                            .feedback(report, Instant::now(), &source, rtc)
                            .await?;
                    }
                    repair = Some(KeyframePath::Control);
                }
                Message::Z1Fallback => rtc.stop_z1(),
                Message::Bye => return Ok(()),
            },
            Update::Local(Command::Control(true, revision)) if presented_source => {
                match shared.grant(revision, source.control_geometry()) {
                    Ok(Some(id)) => rtc.send(json!({"type": "grant", "id": id})).await?,
                    Ok(None) => {}
                    Err(err) => input_error = Err(err),
                }
            }
            Update::Local(Command::Control(true, _)) => {
                shared.note("Wait for the first video frame.".into())
            }
            Update::Local(Command::Control(false, _)) => {
                rtc.send(json!({"type": "grant", "id": null})).await?
            }
            Update::Local(cmd @ (Command::Approve(..) | Command::Reject(..))) => {
                if let Err(err) = handle_request(shared, cmd, binding) {
                    shared.note(err);
                }
            }
            Update::RtcpKeyframe => repair = Some(KeyframePath::Rtcp),
            Update::KeyframeDue => {}
            Update::Remote(Event::Open) => {}
        }
        if queue.automatic_input && ready_for_input {
            // Sending the sample may have yielded while the display changed.
            match shared.grant_trusted(&mut queue.automatic_input, source.control_geometry()) {
                Ok(Some(id)) => rtc.send(json!({"type":"grant","id":id})).await?,
                Ok(None) => {}
                Err(e) => input_error = Err(e),
            }
        }
        if let Err(err) = input_error {
            shared.revoke();
            shared.note(err);
            rtc.send(json!({"type":"grant","id":null})).await?;
        }
        if (repair.is_some() || keyframes.pending != 0)
            && keyframes.take_due(repair, Instant::now())
        {
            source.request_keyframe();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mid_session_recording_keeps_display_and_stage_diagnostics_in_the_host_file() {
        use capture::{PipelineStats, Stats, WgcStats};

        let dir = tempfile::tempdir().unwrap();
        let host = Shared::new(false, SourceKind::Display);
        host.view.lock().unwrap().phase = HostPhase::Connected;
        let display = json!({"source": {"kind": "display"}, "adapters": null});
        host.windows_capture.set(display.clone()).unwrap();
        host.record(Some(dir.path().to_owned()));
        let start = Instant::now();
        let before = Stats {
            pipeline: Some(PipelineStats::default()),
            wgc: Some((start, WgcStats::default())),
            ..Default::default()
        };
        let after = Stats {
            pipeline: Some(PipelineStats {
                encoder_out: 13,
                ..Default::default()
            }),
            wgc: Some((
                start + Duration::from_secs(1),
                WgcStats {
                    arrivals: 14,
                    frames: 13,
                    ..Default::default()
                },
            )),
            ..before
        };
        let row = json!({"fps": 13.0});
        host.sample(row.clone(), CaptureInterval::new(before, after, 1.0));
        host.record(None);
        let view = host.view.lock().unwrap();
        assert_eq!(*view.stats, row);
        assert!(Arc::ptr_eq(&view.stats, &view.clone().stats));
        let saved: Value =
            serde_json::from_slice(&std::fs::read(view.saved_log.as_ref().unwrap()).unwrap())
                .unwrap();
        assert_eq!(saved["windowsCapture"], display);
        assert_eq!(saved["samples"][0]["wgc"]["arrivalFps"], 14.0);
        assert_eq!(
            saved["samples"][0]["capturePipeline"]["encoderOutFps"],
            13.0
        );
    }

    #[test]
    fn keyframe_requests_pair_both_paths_but_keep_a_real_retry() {
        let start = Instant::now();
        let due = start + KEYFRAME_INTERVAL;
        for (first, second) in [
            (KeyframePath::Rtcp, KeyframePath::Control),
            (KeyframePath::Control, KeyframePath::Rtcp),
        ] {
            let mut requests = KeyframeRequests::new(start);
            assert!(requests.take_due(Some(first), start));
            assert!(!requests.take_due(Some(second), start + Duration::from_millis(10)));
            assert_eq!(requests.pending, 0);
            assert!(!requests.take_due(None, due));
            // Legacy peers can retry on just one path. The companion for
            // the deferred request must not generate yet another keyframe.
            assert!(requests.take_due(Some(first), due));
            assert!(!requests.take_due(Some(first), due + Duration::from_millis(10)));
            let retry = due + KEYFRAME_INTERVAL;
            assert!(requests.take_due(None, retry));
            assert!(!requests.take_due(Some(second), retry + Duration::from_millis(5)));
            assert!(!requests.take_due(None, retry + KEYFRAME_INTERVAL));
        }
    }

    #[test]
    fn demonstration_never_grants_control_even_if_a_grant_is_requested() {
        let host = Shared::new(false, SourceKind::Display);
        let revision = host.revoke();
        assert_eq!(
            host.control_status(true, Some((1920, 1080))),
            ControlStatus::Demonstration
        );
        assert_eq!(host.grant(revision, Some((1920, 1080))).unwrap(), None);
        assert!(!host.view.lock().unwrap().control);
        // Remote Access still needs a valid monitor.
        let remote = Shared::new(true, SourceKind::Display);
        assert!(remote.grant(remote.revoke(), None).is_err());
    }

    #[test]
    fn reported_source_availability_does_not_grant_control() {
        let size = Some((1920, 1080));
        for (kind, reason) in [
            (SourceKind::Window, ControlStatus::Window),
            (SourceKind::Device, ControlStatus::Device),
        ] {
            let remote = Shared::new(true, kind);
            let status = remote.control_status(true, size);
            assert_eq!(
                status,
                if cfg!(target_os = "linux") {
                    ControlStatus::UnsupportedHost
                } else {
                    reason
                }
            );
            assert_eq!(remote.grant(0, size).unwrap(), None);
            assert!(!remote.view.lock().unwrap().control);
        }
        let remote = Shared::new(true, SourceKind::Display);
        assert_eq!(
            remote.control_status(false, size),
            if cfg!(target_os = "linux") {
                ControlStatus::UnsupportedHost
            } else {
                ControlStatus::WaitingForFrame
            }
        );
    }

    #[test]
    fn trusted_input_needs_a_controllable_display_and_local_revoke_always_wins() {
        let size = Some((1920, 1080));
        let demo = Shared::new(false, SourceKind::Display);
        let mut pending = true;
        assert_eq!(demo.grant_trusted(&mut pending, size).unwrap(), None);
        let remote = Shared::new(true, SourceKind::Display);
        assert_eq!(remote.grant_trusted(&mut pending, None).unwrap(), None);
        assert!(pending);
        assert_eq!(remote.grant_trusted(&mut false, size).unwrap(), None);
        remote.revoke();
        assert_eq!(remote.grant_trusted(&mut pending, size).unwrap(), None);
        assert_eq!(pending, !cfg!(any(windows, target_os = "macos")));
        assert!(!remote.view.lock().unwrap().control);
    }

    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    #[ignore = "requires one interactive display and the native permission to open input"]
    fn trusted_remote_display_opens_exactly_one_native_lease() {
        #[cfg(windows)]
        let size = {
            use windows_sys::Win32::UI::WindowsAndMessaging::{
                GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN,
            };
            unsafe {
                (
                    GetSystemMetrics(SM_CXSCREEN) as u32,
                    GetSystemMetrics(SM_CYSCREEN) as u32,
                )
            }
        };
        #[cfg(target_os = "macos")]
        let size = {
            let bounds = core_graphics::display::CGDisplay::main().bounds().size;
            (bounds.width as u32, bounds.height as u32)
        };
        let host = Shared::new(true, SourceKind::Display);
        let mut pending = true;
        let lease = host
            .grant_trusted(&mut pending, Some(size))
            .unwrap()
            .unwrap();
        assert!(!pending);
        assert!(host.view.lock().unwrap().control);
        assert_eq!(host.grant_trusted(&mut pending, Some(size)).unwrap(), None);
        host.control
            .lock()
            .unwrap()
            .renew(Some(lease), 1, Some(size))
            .unwrap();
        host.revoke();
        assert!(!host.view.lock().unwrap().control);
        assert_eq!(host.grant_trusted(&mut true, Some(size)).unwrap(), None);
    }
}
