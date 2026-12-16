use crate::{
    address_book::{self, Computer, Edit},
    direct::{self, Identity},
    direct_sdp::{ClientVideo, Invitation},
    metrics::{Baseline, Recording, debug_text},
    player::{Event, Player},
    rtc::{Events, Peer},
};
use serde::Serialize;
use serde_json::Value;
use std::{
    net::SocketAddr,
    path::PathBuf,
    sync::{Arc, Mutex, Weak},
    time::Duration,
};
use tokio::{
    sync::{mpsc, watch},
    time::{self, Instant},
};
use uuid::Uuid;

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    pub phase: &'static str,
    pub message: String,
    pub control: bool,
    pub finished: bool,
    pub stats: Value,
    pub recording: bool,
    pub saved_log: Option<PathBuf>,
}

impl Default for Snapshot {
    fn default() -> Self {
        Self {
            phase: "idle",
            message: "".into(),
            control: false,
            finished: true,
            stats: Value::Null,
            recording: false,
            saved_log: None,
        }
    }
}

#[derive(Default)]
struct View {
    snapshot: Snapshot,
    log: Option<Recording>,
    connected_once: bool,
    address_change: Option<Edit>,
}

#[derive(Clone, Copy)]
struct DisplaySettings {
    debug: bool,
    vsync: bool,
    #[cfg(target_os = "macos")]
    metalfx: bool,
    #[cfg(target_os = "macos")]
    frame_generation: bool,
}

impl Default for DisplaySettings {
    fn default() -> Self {
        Self {
            debug: false,
            vsync: true,
            #[cfg(target_os = "macos")]
            metalfx: false,
            #[cfg(target_os = "macos")]
            frame_generation: false,
        }
    }
}

pub struct Session {
    stop: watch::Sender<Option<String>>,
    done: watch::Sender<bool>,
    display: watch::Sender<DisplaySettings>,
    view: Mutex<View>,
    // Only recording operations take this lock. The session can update input
    // and statistics while the blocking I/O worker writes a large log.
    recording_io: Mutex<()>,
    downloads: PathBuf,
}

impl Session {
    #[cfg(all(feature = "qa", target_os = "macos"))]
    pub fn start(
        address: &str,
        host_name: String,
        key: String,
        video: ClientVideo,
        previous: Option<&Arc<Self>>,
        downloads: PathBuf,
    ) -> Result<Arc<Self>, String> {
        Self::open(
            crate::address_book::endpoint(address)?,
            host_name,
            key,
            None,
            video,
            previous,
            downloads,
        )
    }

    pub fn connect(
        computer: &Computer,
        identity: Identity,
        video: ClientVideo,
        previous: Option<&Arc<Self>>,
        downloads: PathBuf,
    ) -> Result<Arc<Self>, String> {
        identity.validate()?;
        Self::open(
            computer.address,
            computer.name.clone(),
            computer
                .credential
                .clone()
                .ok_or("Pair this computer first.")?,
            Some(identity),
            video,
            previous,
            downloads,
        )
    }

    fn open(
        address: SocketAddr,
        host_name: String,
        key: String,
        identity: Option<Identity>,
        video: ClientVideo,
        previous: Option<&Arc<Self>>,
        downloads: PathBuf,
    ) -> Result<Arc<Self>, String> {
        video.validate()?;
        if let Some(old) = previous {
            let v = old.view.lock().unwrap();
            if !v.snapshot.finished {
                return Err("A session for this computer is already open.".into());
            }
            if v.snapshot.recording {
                return Err("Save this computer’s recording first.".into());
            }
        }
        let s = Arc::new(Self {
            stop: watch::channel(None).0,
            done: watch::channel(false).0,
            display: watch::channel(DisplaySettings::default()).0,
            downloads,
            recording_io: Mutex::new(()),
            view: Mutex::new(View {
                snapshot: Snapshot {
                    phase: "waiting",
                    finished: false,
                    message: "Contacting the host…".into(),
                    ..Default::default()
                },
                ..Default::default()
            }),
        });
        let task = s.clone();
        tokio::spawn(async move {
            let result = task.run(address, host_name, key, identity, video).await;
            let _ = tokio::task::spawn_blocking(move || task.finish(result)).await;
        });
        Ok(s)
    }

    #[cfg(any(test, all(feature = "qa", target_os = "macos")))]
    pub fn snapshot(&self) -> Snapshot {
        self.inspect(Clone::clone)
    }

    pub fn inspect<T>(&self, read: impl FnOnce(&Snapshot) -> T) -> T {
        read(&self.view.lock().unwrap().snapshot)
    }

    pub fn set_debug_info(&self, enabled: bool) {
        self.display.send_if_modified(|display| {
            let changed = display.debug != enabled;
            display.debug = enabled;
            changed
        });
    }

    #[cfg(target_os = "macos")]
    pub fn set_video_effects(&self, metalfx: bool, frame_generation: bool) {
        self.display.send_if_modified(|display| {
            let changed =
                display.metalfx != metalfx || display.frame_generation != frame_generation;
            display.metalfx = metalfx;
            display.frame_generation = frame_generation;
            changed
        });
    }

    pub fn set_vsync(&self, enabled: bool) {
        self.display.send_if_modified(|display| {
            let changed = display.vsync != enabled;
            display.vsync = enabled;
            changed
        });
    }

    fn update_debug_bar(&self, player: &Player, enabled: bool) {
        let text = enabled.then(|| self.inspect(debug_text));
        player.set_debug_info(text.as_deref());
    }

    pub(crate) fn take_address_change(&self) -> Option<Edit> {
        self.view.lock().unwrap().address_change.take()
    }

    pub fn stop(&self, reason: String) {
        self.stop.send_if_modified(|value| {
            if value.is_some() {
                return false;
            }
            *value = Some(reason);
            true
        });
    }

    pub fn completion(&self) -> watch::Receiver<bool> {
        self.done.subscribe()
    }

    pub fn record(&self) -> Result<(), String> {
        let _write = self.recording_io.lock().unwrap();
        let mut v = self.view.lock().unwrap();
        if let Some(log) = v.log.take() {
            drop(v);
            return self.save(log);
        }
        if v.snapshot.phase != "connected" || self.stop.borrow().is_some() {
            return Err("Recording is available during a connected session.".into());
        }
        v.log = Some(Recording::new(&v.snapshot.stats));
        v.snapshot.recording = true;
        v.snapshot.saved_log = None;
        Ok(())
    }

    fn save(&self, mut log: Recording) -> Result<(), String> {
        let result = log.save(&self.downloads);
        let mut v = self.view.lock().unwrap();
        match result {
            Ok(path) => {
                v.snapshot.saved_log = Some(path);
                v.snapshot.recording = false;
                Ok(())
            }
            Err(e) => {
                v.log = Some(log);
                v.snapshot.message = e.clone();
                Err(e)
            }
        }
    }

    fn finish(&self, result: Result<(), String>) {
        let _write = self.recording_io.lock().unwrap();
        let log = self.view.lock().unwrap().log.take();
        let saved = log.map(|log| self.save(log)).transpose();
        let mut v = self.view.lock().unwrap();
        v.snapshot.finished = true;
        v.snapshot.control = false;
        match result {
            Ok(()) => {
                v.snapshot.phase = "closed";
                if saved.is_ok() {
                    v.snapshot.message = "Session ended.".into();
                }
            }
            Err(message) => {
                v.snapshot.phase = "failed";
                v.snapshot.message = message;
            }
        }
        self.done.send_replace(true);
    }

    fn stop_result(&self) -> Result<(), String> {
        match self.stop.borrow().as_deref() {
            Some(text) if !text.is_empty() => Err(text.to_owned()),
            _ => Ok(()),
        }
    }

    async fn run(
        self: &Arc<Self>,
        address: SocketAddr,
        host_name: String,
        key: String,
        identity: Option<Identity>,
        video: ClientVideo,
    ) -> Result<(), String> {
        if video.codec == crate::video_codec::VideoCodec::H265
            && !tokio::task::spawn_blocking(Player::supports_hevc)
                .await
                .map_err(|e| e.to_string())?
        {
            return Err("H.265 decoding is unavailable on this client. Install a compatible decoder or select H.264 in Streaming settings.".into());
        }
        let mut stop = self.stop.subscribe();
        let request = Uuid::new_v4();
        let mut first = if identity.is_some() {
            let candidates = address_book::saved_endpoints(address);
            Some(tokio::select! {
                biased;
                _ = stopped(&mut stop) => return self.stop_result(),
                found = direct::Authenticated::for_view(&candidates, &key) => found?,
            })
        } else {
            None
        };
        let verified = first.as_ref().map_or(address, |c| c.address);
        if verified != address {
            self.view.lock().unwrap().address_change = Some(Edit::Relocate {
                from: address,
                to: verified,
                credential: key.clone(),
            });
        }
        let address = verified;
        let mut delivered = false;
        let offer = loop {
            let poll = async {
                if let (Some(connection), Some(identity)) = (first.take(), &identity) {
                    return connection.view(request, identity).await;
                }
                match &identity {
                    Some(identity) => direct::view_offer(address, &key, request, identity).await,
                    None => direct::fetch_offer(address, &key, request).await,
                }
            };
            let result = tokio::select! {
                biased;
                _=stopped(&mut stop)=>break None,
                result=poll=>result?,
            };
            if let Some(raw) = result {
                break Some(Invitation::read(&raw, "offer")?.routed(address));
            }
            delivered = true;
            self.view.lock().unwrap().snapshot.message =
                "Waiting for the owner to accept your request.".into();
            tokio::select! {
                _=stopped(&mut stop)=>break None,
                _=time::sleep(Duration::from_millis(900))=>{}
            }
        };
        let Some(offer) = offer else {
            if delivered || identity.is_some() {
                let _ = time::timeout(
                    Duration::from_secs(1),
                    direct::cancel_pair(address, &key, request),
                )
                .await;
            }
            return self.stop_result();
        };
        {
            let mut v = self.view.lock().unwrap();
            v.snapshot.phase = "connecting";
            v.snapshot.message = "Opening the game window…".into();
        }
        let (send, events) = mpsc::channel(256);
        let prepare = async {
            let player = Arc::new(Player::new(
                self.stop.clone(),
                send,
                &host_name,
                false,
                video.codec,
            )?);
            let hooks = Arc::new(Hooks {
                session: self.clone(),
                player: Arc::downgrade(&player),
            });
            let (peer, sdp) = time::timeout(
                Duration::from_secs(20),
                Peer::start(offer.sdp(), hooks, video.codec),
            )
            .await
            .map_err(|_| "WebRTC negotiation timed out.".to_owned())??;
            let mut answer = Invitation::new(offer.id, "answer", sdp, video);
            let viewer = if video.prefer_z1
                && let Some(key) = offer.z1
            {
                crate::z1::Viewer::prepare(address, key, offer.id)
                    .await
                    .map(|(public, viewer)| {
                        answer.z1 = Some(public);
                        viewer
                    })
            } else {
                None
            };
            Ok((player, peer, answer.encoded()?, viewer))
        };
        let negotiated = tokio::select! {
            biased;
            _ = stopped(&mut stop) => None,
            result = prepare => Some(result),
        };
        let (player, peer, answer, viewer) = match negotiated {
            Some(Ok(ready)) => ready,
            failure => {
                // Release this viewer's offer immediately so another codec can be tried.
                let _ = time::timeout(
                    Duration::from_secs(1),
                    direct::cancel_pair(address, &key, request),
                )
                .await;
                return failure.map_or_else(|| self.stop_result(), |v| v.map(|_| ()));
            }
        };
        let peer = Arc::new(peer);
        let mut input = tokio::task::JoinSet::new();
        input.spawn(self.clone().forward(peer.clone(), events));
        if let Some(viewer) = viewer {
            input.spawn(peer.clone().read_udp(viewer, video.codec));
        }
        let mut answer_error = tokio::select! {
            _=stopped(&mut stop)=>None,
            result=direct::send_answer(address,&key,request,&answer)=>result.err(),
        };
        let mut display = self.display.subscribe();
        let settings = *display.borrow_and_update();
        #[cfg(target_os = "macos")]
        player.set_video_effects(settings.metalfx, settings.frame_generation);
        player.set_vsync(settings.vsync);
        if settings.debug {
            self.update_debug_bar(&player, true);
        }
        let deadline = Instant::now() + Duration::from_secs(25);
        let mut baseline = Baseline::new(peer.stats(), player.stats());
        let mut tick = time::interval_at(
            Instant::now() + Duration::from_secs(1),
            Duration::from_secs(1),
        );
        tick.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                biased;
                _ = stopped(&mut stop) => break,
                _ = display.changed() => {
                    let settings = *display.borrow_and_update();
                    #[cfg(target_os = "macos")]
                    player.set_video_effects(settings.metalfx, settings.frame_generation);
                    player.set_vsync(settings.vsync);
                    self.update_debug_bar(&player, settings.debug);
                }
                _ = tick.tick() => {
                    let mut sample = baseline.sample(peer.stats(), player.stats());
                    sample["vSyncRequested"] = display.borrow().vsync.into();
                    let mut v = self.view.lock().unwrap();
                    if !v.connected_once && Instant::now() >= deadline {
                        self.stop(answer_error.take().unwrap_or_else(|| "Video could not connect. Check the UDP port on the host.".into()));
                        break;
                    }
                    if let Some(log) = &mut v.log {
                        log.sample(sample.clone());
                    }
                    v.snapshot.stats = sample;
                    drop(v);
                    if display.borrow().debug {
                        self.update_debug_bar(&player, true);
                    }
                }
            }
        }
        input.shutdown().await;
        player.grant(None);
        peer.close().await;
        self.stop_result()
    }

    /// Player events leave on their own task, so a slow data channel cannot
    /// delay statistics or teardown. Motion queued meanwhile is merged.
    async fn forward(self: Arc<Self>, peer: Arc<Peer>, mut events: mpsc::Receiver<Event>) {
        let mut batch = Vec::new();
        while let Some(event) = events.recv().await {
            batch.push(event);
            for _ in 0..events.len() {
                if let Ok(event) = events.try_recv() {
                    enqueue(&mut batch, event);
                }
            }
            for event in batch.drain(..) {
                match event {
                    Event::Input { event, grant } => {
                        if let Err(reason) = peer.input(event, &grant).await {
                            self.stop(reason);
                            return;
                        }
                    }
                    Event::Keyframe => peer.request_keyframe().await,
                    Event::InputNotice(message) => {
                        self.view.lock().unwrap().snapshot.message = message
                    }
                }
            }
        }
        self.stop(String::new());
    }
}

fn enqueue(batch: &mut Vec<Event>, mut event: Event) {
    if let Event::Input { grant, event: next } = &mut event
        && let Some(Event::Input {
            grant: held,
            event: last,
        }) = batch.last_mut()
        && held == grant
        && crate::player::merge_motion(last, next)
    {
        return;
    }
    batch.push(event);
}

async fn stopped(stop: &mut watch::Receiver<Option<String>>) {
    let _ = stop.wait_for(Option::is_some).await;
}

struct Hooks {
    session: Arc<Session>,
    player: Weak<Player>,
}

impl Events for Hooks {
    #[cfg(target_os = "macos")]
    fn prepare_decoder(&self, parameters: Vec<u8>) {
        if let Some(player) = self.player.upgrade() {
            player.prepare_decoder(parameters);
        }
    }

    fn video_full(&self) -> bool {
        self.player.upgrade().is_some_and(|p| p.video_full())
    }
    fn frame(&self, bytes: &mut Vec<u8>, timestamp: u32) -> bool {
        self.player
            .upgrade()
            .is_some_and(|p| p.submit(bytes, timestamp))
    }
    fn state(&self, state: &str) {
        match state {
            "connected" => {
                let mut v = self.session.view.lock().unwrap();
                v.snapshot.phase = "connected";
                v.snapshot.message = "Game window connected.".into();
                v.connected_once = true;
            }
            "closed" => self.session.stop(String::new()),
            "disconnected" | "failed" => self
                .session
                .stop("The connection to the host was lost.".into()),
            other => self.session.stop(other.into()),
        }
    }
    fn grant(&self, id: Option<String>) {
        self.session.view.lock().unwrap().snapshot.control = id.is_some();
        if let Some(player) = self.player.upgrade() {
            player.grant(id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn queued_motion_merges_without_crossing_other_events_or_grants() {
        let input = |grant: &str, event: Value| Event::Input {
            grant: grant.into(),
            event,
        };
        let mut batch = Vec::new();
        for event in [
            input("a", json!({"type":"relative","dx":3,"dy":-1})),
            input("a", json!({"type":"relative","dx":4,"dy":-2})),
            input("a", json!({"type":"relative","dx":32767,"dy":0})),
            input("b", json!({"type":"move","x":0.1,"y":0.1})),
            input("b", json!({"type":"move","x":0.2,"y":0.3})),
            input("b", json!({"type":"button","button":0,"down":true})),
            input("b", json!({"type":"move","x":0.4,"y":0.5})),
            Event::Keyframe,
            input("b", json!({"type":"move","x":0.6,"y":0.7})),
        ] {
            enqueue(&mut batch, event);
        }
        let sent: Vec<_> = batch
            .iter()
            .map(|e| match e {
                Event::Input { event, .. } => event.clone(),
                _ => Value::Null,
            })
            .collect();
        assert_eq!(
            sent,
            [
                json!({"type":"relative","dx":7,"dy":-3}),
                json!({"type":"relative","dx":32767,"dy":0}),
                json!({"type":"move","x":0.2,"y":0.3}),
                json!({"type":"button","button":0,"down":true}),
                json!({"type":"move","x":0.4,"y":0.5}),
                Value::Null,
                json!({"type":"move","x":0.6,"y":0.7}),
            ]
        );
    }

    #[test]
    fn failed_autosave_can_be_retried_after_disconnect() {
        let dir = tempfile::tempdir().unwrap();
        let downloads = dir.path().join("unavailable");
        let s = Session {
            stop: watch::channel(None).0,
            done: watch::channel(false).0,
            display: watch::channel(DisplaySettings::default()).0,
            recording_io: Mutex::new(()),
            downloads: downloads.clone(),
            view: Mutex::new(View {
                snapshot: Snapshot {
                    phase: "connected",
                    finished: false,
                    ..Default::default()
                },
                ..Default::default()
            }),
        };
        s.record().unwrap();
        s.view
            .lock()
            .unwrap()
            .log
            .as_mut()
            .unwrap()
            .sample(json!({"height":1080,"targetFps":144}));
        assert!(s.record().is_err());
        // A live sampling tick after a failed stop must preserve the recording.
        s.view
            .lock()
            .unwrap()
            .log
            .as_mut()
            .unwrap()
            .sample(json!({"height":720}));
        s.finish(Ok(()));
        let state = s.snapshot();
        assert!(state.finished && state.recording && *s.completion().borrow());
        assert!(state.saved_log.is_none());
        assert_eq!(state.phase, "closed");
        std::fs::create_dir(&downloads).unwrap();
        s.record().unwrap();
        let state = s.snapshot();
        assert!(!state.recording);
        let export: Value =
            serde_json::from_slice(&std::fs::read(state.saved_log.unwrap()).unwrap()).unwrap();
        assert_eq!(export["samples"].as_array().unwrap().len(), 1);
        assert_eq!(export["targetFps"], 144);
        assert!(s.record().is_err());
    }
}
