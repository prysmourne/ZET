//! Attended IP signaling. Noise authenticates every exchange. Pairing a client
//! permits requests and previews. Automatic sessions require explicit per-device trust.
mod endpoints;
mod pairing;
mod requests;
mod trust;
pub(crate) use endpoints::Authenticated;
pub use pairing::{Identity, PairedHost};
pub use requests::{Request, RequestKind};
pub use trust::{TrustedDevice, forget_trusted, trusted_devices};

use crate::{
    direct_sdp::{Invitation, MAX_CODE},
    preview::{LEGACY_REFRESH, Preview, SourcePreview, Thumbnail},
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use pairing::{InstallationKey, Key, SAVED_HELLO};
#[cfg(test)]
use requests::MAX_PEER_REQUESTS;
use requests::{Answer, Inbox, Peer, Response};
use snow::{Builder, HandshakeState, TransportState};
use std::{
    collections::HashMap,
    io,
    net::{IpAddr, SocketAddr},
    path::Path,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::{Notify, Semaphore, SemaphorePermit, oneshot},
    task::{JoinHandle, JoinSet},
    time::timeout,
};
use uuid::Uuid;
use webrtc::sdp::description::session::SessionDescription;

pub const DEFAULT_PORT: u16 = 1337;
pub(crate) const FALLBACK_PORT: u16 = 31337;
const MAX_JOBS: usize = 8;
// Connections that have not proven a key yet, per source address.
const MAX_UNVERIFIED_PER_IP: usize = 2;
// Authenticated peers from one address cannot hold every slot either.
const MAX_PER_IP: usize = 3;
const MAX_PENDING_CONNECTIONS: usize = 4 * MAX_JOBS;
const HELLO_TIMEOUT: Duration = Duration::from_secs(2);
const EXCHANGE_TIMEOUT: Duration = Duration::from_secs(10);
const PREVIEW_TIMEOUT: Duration = Duration::from_secs(7);
const PATTERN: &str = "Noise_NNpsk0_25519_ChaChaPoly_BLAKE2s";
const PROLOGUE: &[u8] = b"Nuvion direct signaling v2";
const TAG_SIZE: usize = 16;
const MAX_RECORD: usize = u16::MAX as usize - TAG_SIZE;
const GET_OFFER: u8 = 1;
const OFFER: u8 = 2;
const SUBMIT_ANSWER: u8 = 3;
const ACCEPTED: u8 = 4;
const FINISHED: u8 = 5;
const WAITING: u8 = 6;
const BUSY: u8 = 7;
const REQUEST_PAIR: u8 = 8;
const PAIRED: u8 = 9;
const REQUEST_VIEW: u8 = 10;
const DENIED: u8 = 11;
const GET_PREVIEW: u8 = 12;
const PREVIEW: u8 = 13;
const CANCEL: u8 = 14;
const PREVIEW_TTL: u8 = 15;
const PREVIEW_UNCHANGED: u8 = 16;
// GET_PREVIEW previously ignored its UUID. Old hosts accept the capability
// marker and reply with PREVIEW; old clients always send the nil UUID.
const WANT_PREVIEW_TTL: Uuid = Uuid::from_bytes(*b"ZetPreviewTTL/v1");
// A client that lost its local thumbnail may ask once more for this generation.
const WANT_PREVIEW_FULL: Uuid = Uuid::from_bytes(*b"ZetPreviewNew/v1");
const REQUEST_ID_SIZE: usize = 16;

pub(super) struct HostIdentity {
    name: String,
    installation: InstallationKey,
    trust: trust::TrustStore,
    preview: Option<Arc<SourcePreview>>,
}

impl HostIdentity {
    pub fn load(
        dir: &Path,
        identity: Identity,
        preview: Option<Arc<SourcePreview>>,
    ) -> Result<Self, String> {
        identity.validate()?;
        Ok(Self {
            name: identity.name,
            trust: trust::TrustStore::new(dir),
            installation: InstallationKey::load(dir)
                .map_err(|e| format!("Could not open the host's pairing key: {e}"))?,
            preview,
        })
    }
}

struct ListenerState {
    offer: String,
    session: Option<(Uuid, bool)>,
    onboarding: [u8; 32],
    host: Option<HostIdentity>,
    inbox: Mutex<Inbox>,
    listening: AtomicBool,
    answered: Arc<Notify>,
}

pub struct DirectHost {
    address: SocketAddr,
    code: String,
    tcp_seen: Arc<AtomicBool>,
    shared: Arc<ListenerState>,
    // Dropping the sender also cancels listener and in-flight exchanges.
    cancel: Option<oneshot::Sender<()>>,
    task: JoinHandle<()>,
}

impl DirectHost {
    #[cfg(test)]
    pub async fn start(bind: SocketAddr, offer: String) -> Result<Self, String> {
        Self::listen(bind, offer, None).await
    }

    #[cfg(test)]
    pub(super) async fn listen(
        bind: SocketAddr,
        offer: String,
        host: Option<HostIdentity>,
    ) -> Result<Self, String> {
        let listener = TcpListener::bind(bind)
            .await
            .map_err(|e| format!("Could not open TCP port {bind}: {e}"))?;
        Self::serve_offer(listener, offer, None, host)
    }

    pub(super) fn from_listener(
        listener: TcpListener,
        offer: &Invitation,
        hevc_available: bool,
        host: Option<HostIdentity>,
    ) -> Result<Self, String> {
        Self::serve_offer(
            listener,
            offer.encoded()?,
            Some((offer.id, hevc_available)),
            host,
        )
    }

    fn serve_offer(
        listener: TcpListener,
        offer: String,
        session: Option<(Uuid, bool)>,
        host: Option<HostIdentity>,
    ) -> Result<Self, String> {
        validate_code(&offer)?;
        let mut onboarding = [0; 32];
        getrandom::fill(&mut onboarding).map_err(|_| "Could not create a connection key.")?;
        let address = listener.local_addr().map_err(|e| e.to_string())?;
        let code = URL_SAFE_NO_PAD.encode(onboarding);
        let shared = Arc::new(ListenerState {
            offer,
            session,
            onboarding,
            host,
            inbox: Mutex::default(),
            listening: AtomicBool::new(true),
            answered: Arc::default(),
        });
        let tcp_seen = Arc::new(AtomicBool::new(false));
        let (cancel, done) = oneshot::channel();
        let task = tokio::spawn(serve(listener, shared.clone(), tcp_seen.clone(), done));
        Ok(Self {
            address,
            code,
            tcp_seen,
            shared,
            cancel: Some(cancel),
            task,
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.address
    }
    pub fn pairing_code(&self) -> &str {
        &self.code
    }
    pub fn tcp_seen(&self) -> bool {
        self.tcp_seen.load(Ordering::Relaxed)
    }
    pub fn requests(&self) -> Vec<Request> {
        self.shared.inbox.lock().unwrap().visible()
    }

    pub fn approve_request(&self, ip: IpAddr, request: Uuid) -> Result<(), String> {
        self.shared
            .inbox
            .lock()
            .unwrap()
            .decide(ip, request, true, false, Instant::now())
    }

    pub fn approve_trusting(
        &self,
        ip: IpAddr,
        request: Uuid,
    ) -> impl std::future::Future<Output = Result<(), String>> + Send + 'static {
        let shared = self.shared.clone();
        async move {
            tokio::task::spawn_blocking(move || {
                let host = shared
                    .host
                    .as_ref()
                    .ok_or("This host cannot remember device trust.")?;
                let target =
                    shared
                        .inbox
                        .lock()
                        .unwrap()
                        .trust_target(ip, request, Instant::now())?;
                let file = host
                    .trust
                    .prepare(&target)
                    .map_err(|e| format!("Could not save device trust: {e}"))?;
                let mut inbox = shared.inbox.lock().unwrap();
                let now = Instant::now();
                // Cancellation, expiry or a competing View may have won while the
                // file was being written. Nothing durable is published until here.
                if !shared.listening.load(Ordering::Acquire)
                    || inbox.trust_target(ip, request, now)? != target
                {
                    return Err("The host or this request is no longer available.".into());
                }
                host.trust
                    .commit(target.id, file)
                    .map_err(|e| format!("Could not save device trust: {e}"))?;
                inbox.decide(ip, request, true, true, now)
            })
            .await
            .map_err(|e| e.to_string())?
        }
    }

    pub async fn watch_paired_viewer(
        &self,
        stop: impl Fn() + Send + Sync + 'static,
    ) -> Result<Option<trust::Watch>, String> {
        let device = self.shared.inbox.lock().unwrap().paired_viewer();
        if let (Some(host), Some((device, trusted))) = (&self.shared.host, device) {
            return host.trust.watch(device, trusted, stop).await.map(Some);
        }
        Ok(None)
    }

    pub fn reject_request(&self, ip: IpAddr, request: Uuid) -> Result<(), String> {
        self.shared
            .inbox
            .lock()
            .unwrap()
            .decide(ip, request, false, false, Instant::now())
    }

    pub fn answer(&self) -> Option<Answer> {
        self.shared.inbox.lock().unwrap().answer()
    }

    pub fn answer_signal(&self) -> Arc<Notify> {
        self.shared.answered.clone()
    }

    pub fn suspend(&mut self) {
        self.shared.listening.store(false, Ordering::Release);
        if let Some(cancel) = self.cancel.take() {
            let _ = cancel.send(());
        }
    }

    pub async fn stop(mut self) {
        self.suspend();
        let _ = self.task.await;
    }
}

async fn serve(
    listener: TcpListener,
    shared: Arc<ListenerState>,
    tcp_seen: Arc<AtomicBool>,
    mut cancel: oneshot::Receiver<()>,
) {
    // While a viewer is connected, keep the same TCP endpoint for authenticated
    // previews and attended pairing; the exclusive media slot refuses other viewers.
    struct SourceSlots {
        admitted: Arc<Semaphore>,
        active: Semaphore,
        hello: Semaphore,
    }
    let workers = Arc::new(Semaphore::new(MAX_JOBS));
    let mut groups: HashMap<IpAddr, Weak<SourceSlots>> = HashMap::new();
    let mut jobs = JoinSet::new();
    loop {
        tokio::select! {
            biased;
            _ = &mut cancel => break,
            _ = jobs.join_next(), if !jobs.is_empty() => {},
            connection = listener.accept(), if jobs.len() < MAX_PENDING_CONNECTIONS => {
                let (stream, peer) = match connection {
                    Ok(pair) => pair,
                    Err(_) => { tokio::time::sleep(Duration::from_millis(100)).await; continue; }
                };
                tcp_seen.store(true, Ordering::Relaxed);
                groups.retain(|_, group| group.strong_count() != 0);
                let entry = groups.entry(address_group(peer.ip())).or_default();
                let group = entry.upgrade().unwrap_or_else(|| {
                    let group = Arc::new(SourceSlots {
                        admitted: Arc::new(Semaphore::new(MAX_PENDING_CONNECTIONS / 2)),
                        active: Semaphore::new(MAX_PER_IP),
                        hello: Semaphore::new(MAX_UNVERIFIED_PER_IP),
                    });
                    *entry = Arc::downgrade(&group);
                    group
                });
                // A burst of genuine clients behind one NAT can queue briefly.
                // No source can occupy every worker or all pending handshakes.
                let Ok(ticket) = group.admitted.clone().try_acquire_owned() else { continue; };
                let workers = workers.clone();
                let shared = shared.clone();
                let deadline = tokio::time::Instant::now() + HELLO_TIMEOUT;
                jobs.spawn(async move {
                    let _ticket = ticket;
                    let Ok((_source, hello, _worker)) = tokio::time::timeout_at(deadline, async {
                        (group.active.acquire().await.unwrap(), group.hello.acquire().await.unwrap(), workers.acquire().await.unwrap())
                    }).await else { return; };
                    let _ = handle(stream, peer.ip(), shared, hello, deadline).await;
                });
            }
        }
    }
    jobs.shutdown().await;
}

/// IPv6 hosts usually own a whole /64, so limits count the prefix.
fn address_group(ip: IpAddr) -> IpAddr {
    let IpAddr::V6(v6) = ip else { return ip };
    if let Some(v4) = v6.to_ipv4_mapped() {
        return v4.into();
    }
    let mut bytes = v6.octets();
    bytes[8..].fill(0);
    bytes.into()
}

async fn handle(
    mut stream: TcpStream,
    ip: IpAddr,
    shared: Arc<ListenerState>,
    hello: SemaphorePermit<'_>,
    deadline: tokio::time::Instant,
) -> io::Result<()> {
    let local = stream.local_addr()?.ip();
    stream.set_nodelay(true)?;
    // A genuine client sends its whole first handshake message right after connecting.
    let (first, device, psk) = tokio::time::timeout_at(deadline, async {
        let mut first = [0; HANDSHAKE_LEN];
        stream.read_exact(&mut first[..SAVED_HELLO.len()]).await?;
        let (device, psk) = if &first[..SAVED_HELLO.len()] == SAVED_HELLO {
            let host = shared.host.as_ref().ok_or_else(invalid_message)?;
            let mut bytes = [0; 16];
            stream.read_exact(&mut bytes).await?;
            let id = Uuid::from_bytes(bytes);
            stream.read_exact(&mut first).await?;
            (Some(id), host.installation.psk(id))
        } else {
            stream.read_exact(&mut first[SAVED_HELLO.len()..]).await?;
            (None, shared.onboarding)
        };
        Ok::<_, io::Error>((first, device, psk))
    })
    .await??;
    let (mut transport, request) = timeout(EXCHANGE_TIMEOUT, async {
        let mut transport = handshake(&mut stream, &psk, Some(first)).await?;
        drop(hello);
        let request = receive(&mut stream, &mut transport).await?;
        Ok::<_, io::Error>((transport, request))
    })
    .await??;

    // A device removed from trust in Settings keeps its key but loses its pairing.
    if let (Some(host), Some(id)) = (&shared.host, device)
        && host.trust.revoked(id).await
    {
        shared.inbox.lock().unwrap().revoked(id);
        return timeout(
            EXCHANGE_TIMEOUT,
            transmit(&mut stream, &mut transport, &[DENIED]),
        )
        .await?;
    }

    let (tag, payload) = request.split_first().ok_or_else(invalid_message)?;
    let (id, payload) = payload
        .split_at_checked(REQUEST_ID_SIZE)
        .ok_or_else(invalid_message)?;
    let peer = Peer {
        ip,
        request: Uuid::from_slice(id).map_err(|_| invalid_message())?,
        device,
    };
    let mut sent_preview = None;
    let reply = match *tag {
        GET_OFFER | REQUEST_PAIR | REQUEST_VIEW => {
            let (identity, kind) = match *tag {
                GET_OFFER if payload.is_empty() && device.is_none() => (
                    Identity {
                        name: "Computer".into(),
                    },
                    RequestKind::View,
                ),
                REQUEST_PAIR if device.is_none() && shared.host.is_some() => {
                    (read_identity(payload)?, RequestKind::Pair)
                }
                REQUEST_VIEW if device.is_some() => (read_identity(payload)?, RequestKind::View),
                _ => return Err(invalid_message()),
            };
            let trusted = if *tag == REQUEST_VIEW
                && let (Some(host), Some(id)) = (&shared.host, device)
            {
                host.trust.allows(id).await
            } else {
                false
            };
            let known = shared.inbox.lock().unwrap().knows(peer);
            let name_taken = match &shared.host {
                Some(host) if !trusted && !known => {
                    host.trust.name_taken(identity.name.clone(), device).await
                }
                _ => false,
            };
            let status = shared.inbox.lock().unwrap().poll(
                peer,
                identity,
                kind,
                Instant::now(),
                trusted,
                name_taken,
            );
            match status {
                Response::Status(OFFER) => encode(OFFER, None, &shared.offer),
                Response::Status(status) => vec![status],
                Response::Paired(id) => {
                    let host = shared.host.as_ref().ok_or_else(invalid_message)?;
                    if host.trust.revoked(id).await {
                        shared.inbox.lock().unwrap().revoked(id);
                        vec![DENIED]
                    } else {
                        let info = host.installation.issue(id, &host.name);
                        encode(
                            PAIRED,
                            None,
                            &serde_json::to_string(&info).map_err(io::Error::other)?,
                        )
                    }
                }
            }
        }
        GET_PREVIEW if payload.is_empty() => {
            let device = device.ok_or_else(invalid_message)?;
            let frame = if let Some(source) = shared.host.as_ref().and_then(|h| h.preview.as_ref())
            {
                // Respond while a slow native capture is still running. Its worker
                // retains the shared cache, including across a renewed listener.
                timeout(
                    Duration::from_secs(4),
                    source.image(device, peer.request == WANT_PREVIEW_FULL),
                )
                .await
                .unwrap_or_else(|_| Preview::empty(source.interval()))
            } else {
                Preview::empty(LEGACY_REFRESH)
            };
            let negotiated = matches!(peer.request, WANT_PREVIEW_TTL | WANT_PREVIEW_FULL);
            let (tag, png) = match &frame.image {
                Thumbnail::Full(png) => {
                    sent_preview = Some((device, png.clone()));
                    (PREVIEW_TTL, Some(png.as_ref()))
                }
                Thumbnail::Unchanged => (PREVIEW_UNCHANGED, None),
                Thumbnail::Unavailable => (PREVIEW_TTL, None),
            };
            let header = if negotiated { 5 } else { 1 };
            let mut data = Vec::with_capacity(header + png.map_or(0, <[u8]>::len));
            if negotiated {
                data.push(tag);
                // Round upward: a client checking just before expiry should not
                // have to request the same image a second time.
                let seconds = frame.refresh_after.as_secs()
                    + u64::from(frame.refresh_after.subsec_nanos() != 0);
                data.extend_from_slice(&(seconds.max(1) as u32).to_be_bytes());
            } else {
                data.push(PREVIEW);
            }
            if let Some(png) = png {
                data.extend_from_slice(png);
            }
            data
        }
        CANCEL if payload.is_empty() => {
            shared.inbox.lock().unwrap().cancel(peer);
            vec![ACCEPTED]
        }
        SUBMIT_ANSWER => {
            let answer = std::str::from_utf8(payload).map_err(|_| invalid_message())?;
            validate_code(answer).map_err(|_| invalid_message())?;
            let offered = shared.inbox.lock().unwrap().offered_trust(peer);
            let revoked =
                if let (Some(true), Some(host), Some(id)) = (offered, &shared.host, device) {
                    !host.trust.allows(id).await
                } else {
                    false
                };
            if offered.is_none() {
                vec![BUSY]
            } else if revoked
                || shared
                    .session
                    .is_some_and(|(id, hevc)| !accepts_answer(answer, id, hevc))
            {
                // An obsolete or incomplete response releases this approval only.
                // Never acknowledge it or commit it to the running host's media slot.
                shared.inbox.lock().unwrap().cancel(peer);
                vec![DENIED]
            } else if submit_answer(
                &shared.inbox,
                peer,
                local,
                answer,
                transmit(&mut stream, &mut transport, &[ACCEPTED]),
            )
            .await
            {
                shared.answered.notify_one();
                return Ok(());
            } else {
                vec![BUSY]
            }
        }
        _ => return Err(invalid_message()),
    };
    let result = timeout(
        EXCHANGE_TIMEOUT,
        transmit(&mut stream, &mut transport, &reply),
    )
    .await;
    if !matches!(result, Ok(Ok(())))
        && let Some((device, png)) = sent_preview
        && let Some(source) = shared.host.as_ref().and_then(|h| h.preview.as_ref())
    {
        source.failed_delivery(device, &png).await;
    }
    result?
}

fn accepts_answer(code: &str, session: Uuid, hevc_available: bool) -> bool {
    let Ok(answer) = Invitation::read(code, "answer") else {
        return false;
    };
    if answer.id != session || !answer.ice().is_ok_and(|ice| ice.validate().is_ok()) {
        return false;
    }
    let Ok(sdp) = SessionDescription::unmarshal(&mut io::Cursor::new(answer.sdp().as_bytes()))
    else {
        return false;
    };
    // Even a view-only session waits for the SCTP data channel to open.
    let control = sdp.media_descriptions.iter().any(|media| {
        let name = &media.media_name;
        name.media == "application"
            && name.port.value != 0
            && name
                .protos
                .iter()
                .any(|proto| proto.eq_ignore_ascii_case("SCTP"))
    });
    control && crate::rtc::codecs::accepted_video(&sdp, hevc_available).is_some()
}

fn read_identity(bytes: &[u8]) -> io::Result<Identity> {
    let identity: Identity = serde_json::from_slice(bytes).map_err(|_| invalid_message())?;
    identity.validate().map_err(|_| invalid_message())?;
    Ok(identity)
}

async fn submit_answer(
    inbox: &Mutex<Inbox>,
    peer: Peer,
    local: IpAddr,
    answer: &str,
    ack: impl std::future::Future<Output = io::Result<()>>,
) -> bool {
    if !inbox.lock().unwrap().begin_answer(peer) {
        return false;
    }
    // Even when the peer misses its ACK it already has the SDP required for ICE.
    let _ = timeout(EXCHANGE_TIMEOUT, ack).await;
    inbox
        .lock()
        .unwrap()
        .finish_answer((answer.to_owned(), peer.ip, local));
    true
}

pub async fn pair(
    endpoint: SocketAddr,
    key: &str,
    request: Uuid,
    identity: &Identity,
) -> Result<Option<PairedHost>, String> {
    Authenticated::for_pair(&[endpoint], key)
        .await?
        .pair(request, identity)
        .await
}

fn read_pair(reply: &[u8]) -> Result<Option<PairedHost>, String> {
    match reply.split_first() {
        Some((&PAIRED, bytes)) => {
            let host: PairedHost =
                serde_json::from_slice(bytes).map_err(|_| "Invalid pairing response.")?;
            Identity {
                name: host.name.clone(),
            }
            .validate()?;
            if Key::parse(&host.credential)?.id.is_none() {
                return Err("Host returned an invalid device credential.".into());
            }
            Ok(Some(host))
        }
        Some((&WAITING, [])) => Ok(None),
        _ => Err(status_error(reply)),
    }
}

pub async fn cancel_pair(endpoint: SocketAddr, key: &str, request: Uuid) -> Result<(), String> {
    let reply = exchange(endpoint, key, &encode(CANCEL, Some(request), "")).await?;
    if reply == [ACCEPTED] {
        Ok(())
    } else {
        Err(status_error(&reply))
    }
}

/// Without a cached image the host resends the current frame instead of Unchanged.
pub(crate) async fn preview(
    endpoint: SocketAddr,
    credential: &str,
    has_image: bool,
) -> Result<Preview<Vec<u8>>, String> {
    let deadline = tokio::time::Instant::now() + PREVIEW_TIMEOUT;
    let mut preview = tokio::time::timeout_at(
        deadline,
        read_preview(endpoint, credential, WANT_PREVIEW_TTL),
    )
    .await
    .map_err(|e| e.to_string())??;
    if !has_image && matches!(preview.image, Thumbnail::Unchanged) {
        // Ask for the normal TTL first. Older hosts reply to the new marker with
        // their legacy format, which does not carry their actual refresh policy.
        let received = Instant::now();
        if let Ok(Ok(retry)) = tokio::time::timeout_at(
            deadline,
            read_preview(endpoint, credential, WANT_PREVIEW_FULL),
        )
        .await
        {
            preview.image = retry.image;
        }
        preview.refresh_after = preview.refresh_after.saturating_sub(received.elapsed());
    }
    Ok(preview)
}

#[cfg(test)]
pub(crate) async fn legacy_preview(
    endpoint: SocketAddr,
    credential: &str,
) -> Result<Option<Vec<u8>>, String> {
    // Exercise the request and response format used by the shipped 0.6.0–0.6.2 clients.
    read_preview(endpoint, credential, Uuid::nil())
        .await
        .map(|frame| match frame.image {
            Thumbnail::Full(png) => Some(png),
            _ => None,
        })
}

pub(super) async fn read_preview(
    endpoint: SocketAddr,
    credential: &str,
    id: Uuid,
) -> Result<Preview<Vec<u8>>, String> {
    if Key::parse(credential)?.id.is_none() {
        return Err("This computer has not been paired.".into());
    }
    let reply = exchange(endpoint, credential, &encode(GET_PREVIEW, Some(id), "")).await?;
    decode_preview(reply, id)
}

fn decode_preview(mut reply: Vec<u8>, id: Uuid) -> Result<Preview<Vec<u8>>, String> {
    let (header, refresh_after, unchanged) = match reply.as_slice() {
        [PREVIEW, ..] => (1, LEGACY_REFRESH, false),
        [
            tag @ (PREVIEW_TTL | PREVIEW_UNCHANGED),
            a,
            b,
            c,
            d,
            body @ ..,
        ] if matches!(id, WANT_PREVIEW_TTL | WANT_PREVIEW_FULL)
            && (*tag == PREVIEW_TTL || body.is_empty()) =>
        {
            let seconds = u32::from_be_bytes([*a, *b, *c, *d]).clamp(1, u32::from(u16::MAX) * 60);
            (
                5,
                Duration::from_secs(u64::from(seconds)),
                *tag == PREVIEW_UNCHANGED,
            )
        }
        _ => return Err(status_error(&reply)),
    };
    let image = if unchanged {
        Thumbnail::Unchanged
    } else if reply.len() > header {
        Thumbnail::Full(reply.split_off(header))
    } else {
        Thumbnail::Unavailable
    };
    Ok(Preview {
        refresh_after,
        image,
    })
}

fn status_error(reply: &[u8]) -> String {
    match reply {
        [DENIED] => "The host declined your request.",
        [BUSY] => "The host is busy. Try again when the current session ends.",
        [FINISHED] => "The host has already accepted an answer for this session.",
        _ => "The host returned an unexpected response. Make sure both computers are running Zet.",
    }
    .into()
}

pub async fn fetch_offer(
    endpoint: SocketAddr,
    code: &str,
    request: Uuid,
) -> Result<Option<String>, String> {
    let reply = exchange(endpoint, code, &encode(GET_OFFER, Some(request), "")).await?;
    read_offer(&reply)
}

pub(super) async fn view_offer(
    endpoint: SocketAddr,
    code: &str,
    request: Uuid,
    identity: &Identity,
) -> Result<Option<String>, String> {
    Authenticated::for_view(&[endpoint], code)
        .await?
        .view(request, identity)
        .await
}

fn read_offer(reply: &[u8]) -> Result<Option<String>, String> {
    match reply.split_first() {
        Some((&OFFER, body)) => {
            let offer = std::str::from_utf8(body).map_err(|_| "Invalid host offer.")?;
            validate_code(offer)?;
            Ok(Some(offer.to_owned()))
        }
        Some((&WAITING, [])) => Ok(None),
        _ => Err(status_error(reply)),
    }
}

pub async fn send_answer(
    endpoint: SocketAddr,
    code: &str,
    request: Uuid,
    answer: &str,
) -> Result<(), String> {
    validate_code(answer)?;
    let reply = exchange(
        endpoint,
        code,
        &encode(SUBMIT_ANSWER, Some(request), answer),
    )
    .await?;
    if reply == [ACCEPTED] {
        Ok(())
    } else {
        Err(status_error(&reply))
    }
}

fn validate_code(s: &str) -> Result<(), String> {
    if s.is_empty()
        || s.len() > MAX_CODE
        || !s
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        Err("Invalid WebRTC session description.".into())
    } else {
        Ok(())
    }
}

fn encode(tag: u8, request: Option<Uuid>, code: &str) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(1 + request.map_or(0, |_| REQUEST_ID_SIZE) + code.len());
    bytes.push(tag);
    if let Some(request) = request {
        bytes.extend_from_slice(request.as_bytes());
    }
    bytes.extend_from_slice(code.as_bytes());
    bytes
}

async fn exchange(endpoint: SocketAddr, code: &str, request: &[u8]) -> Result<Vec<u8>, String> {
    Authenticated::open(endpoint, &Key::parse(code)?)
        .await?
        .send(request)
        .await
}

fn invalid_message() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid Zet signaling message")
}

async fn handshake(
    stream: &mut TcpStream,
    key: &[u8; 32],
    first: Option<[u8; HANDSHAKE_LEN]>,
) -> io::Result<TransportState> {
    let builder = Builder::new(PATTERN.parse().expect("valid built-in Noise pattern"))
        .prologue(PROLOGUE)
        .and_then(|b| b.psk(0, key))
        .map_err(io::Error::other)?;
    let mut noise = if first.is_none() {
        builder.build_initiator()
    } else {
        builder.build_responder()
    }
    .map_err(io::Error::other)?;
    if let Some(first) = first {
        noise
            .read_message(&first, &mut [])
            .map_err(io::Error::other)?;
        write_handshake(stream, &mut noise).await?;
    } else {
        write_handshake(stream, &mut noise).await?;
        read_handshake(stream, &mut noise).await?;
    }
    noise.into_transport_mode().map_err(io::Error::other)
}

// Both fixed NNpsk0 handshake messages contain an ephemeral key and an
// AEAD tag over an empty payload. No peer-controlled length/allocation here.
const HANDSHAKE_LEN: usize = 32 + TAG_SIZE;
async fn write_handshake(stream: &mut TcpStream, state: &mut HandshakeState) -> io::Result<()> {
    let mut buf = [0; HANDSHAKE_LEN];
    let n = state
        .write_message(&[], &mut buf)
        .map_err(io::Error::other)?;
    debug_assert_eq!(n, HANDSHAKE_LEN);
    stream.write_all(&buf[..n]).await
}
async fn read_handshake(stream: &mut TcpStream, state: &mut HandshakeState) -> io::Result<()> {
    let mut buf = [0; HANDSHAKE_LEN];
    stream.read_exact(&mut buf).await?;
    state
        .read_message(&buf, &mut [])
        .map_err(io::Error::other)?;
    Ok(())
}

// Noise specifies a two-byte big-endian frame length for stream transports.
// A short authenticated plaintext frame ends the message, including an empty
// final frame if its length is an exact multiple of MAX_RECORD.
async fn transmit(
    stream: &mut TcpStream,
    transport: &mut TransportState,
    mut data: &[u8],
) -> io::Result<()> {
    loop {
        let n = data.len().min(MAX_RECORD);
        let frame_len = n + TAG_SIZE;
        let mut frame = vec![0; 2 + frame_len];
        frame[..2].copy_from_slice(&(frame_len as u16).to_be_bytes());
        transport
            .write_message(&data[..n], &mut frame[2..])
            .map_err(io::Error::other)?;
        stream.write_all(&frame).await?;
        if n < MAX_RECORD {
            return Ok(());
        }
        data = &data[n..];
    }
}
async fn receive(stream: &mut TcpStream, transport: &mut TransportState) -> io::Result<Vec<u8>> {
    let mut plain = Vec::new();
    loop {
        let frame_len = usize::from(stream.read_u16().await?);
        let n = frame_len
            .checked_sub(TAG_SIZE)
            .ok_or_else(invalid_message)?;
        if n > MAX_CODE + 1 + REQUEST_ID_SIZE - plain.len() {
            return Err(invalid_message());
        }
        let mut frame = vec![0; frame_len];
        stream.read_exact(&mut frame).await?;
        let start = plain.len();
        plain.resize(start + n, 0);
        transport
            .read_message(&frame, &mut plain[start..])
            .map_err(io::Error::other)?;
        if n < MAX_RECORD {
            return Ok(plain);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bind() -> SocketAddr {
        "127.0.0.1:0".parse().unwrap()
    }

    fn device(name: &str) -> Identity {
        Identity { name: name.into() }
    }

    #[test]
    fn preview_negotiation_accepts_the_legacy_wire_and_bounds_peer_deadlines() {
        let legacy = decode_preview(vec![PREVIEW, 137, 80], WANT_PREVIEW_TTL).unwrap();
        assert_eq!(legacy.image, Thumbnail::Full(vec![137, 80]));
        assert_eq!(legacy.refresh_after, LEGACY_REFRESH);
        assert_eq!(
            decode_preview(vec![PREVIEW], WANT_PREVIEW_TTL)
                .unwrap()
                .image,
            Thumbnail::Unavailable
        );
        for (seconds, expected) in [(0_u32, 1), (319, 319), (u32::MAX, u32::from(u16::MAX) * 60)] {
            let mut reply = vec![PREVIEW_TTL];
            reply.extend(seconds.to_be_bytes());
            assert!(decode_preview(reply.clone(), Uuid::nil()).is_err());
            let value = decode_preview(reply, WANT_PREVIEW_TTL).unwrap();
            assert_eq!(value.refresh_after, Duration::from_secs(expected.into()));
            assert_eq!(value.image, Thumbnail::Unavailable);
        }
        assert!(decode_preview(vec![PREVIEW_TTL, 0, 0], WANT_PREVIEW_TTL).is_err());
        let unchanged = vec![PREVIEW_UNCHANGED, 0, 0, 0, 30];
        assert!(decode_preview(unchanged.clone(), Uuid::nil()).is_err());
        let frame = decode_preview(unchanged, WANT_PREVIEW_TTL).unwrap();
        assert_eq!(frame.image, Thumbnail::Unchanged);
        assert_eq!(frame.refresh_after, Duration::from_secs(30));
        assert!(
            decode_preview(vec![PREVIEW_UNCHANGED, 0, 0, 0, 30, 42], WANT_PREVIEW_TTL).is_err()
        );
    }

    async fn paired_host(dir: &Path) -> DirectHost {
        DirectHost::listen(
            bind(),
            "offer".into(),
            Some(HostIdentity::load(dir, device("Office"), None).unwrap()),
        )
        .await
        .unwrap()
    }

    async fn accepted(host: &DirectHost) -> Answer {
        timeout(Duration::from_secs(2), async {
            loop {
                if let Some(answer) = host.answer() {
                    return answer;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn tcp_reachability_and_signal_authentication_have_distinct_errors() {
        let listener = TcpListener::bind(bind()).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let key = URL_SAFE_NO_PAD.encode([42; 32]);
        let id = Uuid::new_v4();
        let err = fetch_offer(addr, &key, id).await.unwrap_err();
        assert!(err.contains("Zet handshake timed out"), "{err}");
        drop(listener);
        let err = fetch_offer(addr, &key, id).await.unwrap_err();
        assert!(
            err.contains("TCP connection") && err.contains("connection refused"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn authenticated_large_codes_and_retriable_local_read() {
        let offer = "f".repeat(MAX_RECORD - 1);
        let host = DirectHost::start(bind(), offer.clone()).await.unwrap();
        let addr = host.local_addr();
        let id = Uuid::new_v4();
        let other = Uuid::new_v4();
        let key = host.pairing_code();
        assert!(
            fetch_offer(addr, &URL_SAFE_NO_PAD.encode([0; 32]), id)
                .await
                .is_err()
        );
        assert!(host.requests().is_empty());
        assert!(host.approve_request(addr.ip(), id).is_err());
        assert_eq!(fetch_offer(addr, key, id).await.unwrap(), None);
        assert_eq!(fetch_offer(addr, key, id).await.unwrap(), None);
        let visible = host.requests();
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].ip, addr.ip());
        let card = visible[0].id;
        assert!(send_answer(addr, key, id, "early").await.is_err());
        assert!(host.approve_request(addr.ip(), other).is_err());
        let declined = Uuid::new_v4();
        assert_eq!(fetch_offer(addr, key, declined).await.unwrap(), None);
        host.reject_request(addr.ip(), host.requests()[1].id)
            .unwrap();
        host.approve_request(addr.ip(), card).unwrap();
        host.approve_request(addr.ip(), card).unwrap();
        assert!(
            fetch_offer(addr, key, declined)
                .await
                .err()
                .unwrap()
                .contains("declined")
        );
        assert!(fetch_offer(addr, key, other).await.is_err());
        assert!(send_answer(addr, key, other, "other").await.is_err());
        assert!(host.answer().is_none());
        assert_eq!(
            fetch_offer(addr, key, id).await.unwrap().as_deref(),
            Some(offer.as_str())
        );
        assert_eq!(fetch_offer(addr, key, id).await.unwrap(), Some(offer));
        let answer = "a".repeat(MAX_CODE);
        send_answer(addr, key, id, &answer).await.unwrap();
        assert_eq!(accepted(&host).await, (answer, addr.ip(), addr.ip()));
        assert_eq!(host.answer().unwrap().1, addr.ip());
        assert!(TcpListener::bind(addr).await.is_err());
        host.stop().await;
        assert!(TcpListener::bind(addr).await.is_ok());
    }

    #[tokio::test]
    async fn complete_approved_answer_survives_a_lost_ack() {
        let ip = bind().ip();
        let peer = Peer {
            ip,
            request: Uuid::new_v4(),
            device: None,
        };
        let mut inbox = Inbox::default();
        let now = Instant::now();
        inbox.poll(peer, device("PC"), RequestKind::View, now, false, false);
        let card = inbox.visible()[0].id;
        inbox.decide(ip, card, true, false, now).unwrap();
        let slot = Mutex::new(inbox);
        assert!(
            submit_answer(&slot, peer, ip, "accepted", async {
                Err(io::ErrorKind::BrokenPipe.into())
            })
            .await
        );
        assert!(!submit_answer(&slot, peer, ip, "duplicate", async { Ok(()) }).await);
        assert_eq!(
            slot.lock().unwrap().answer(),
            Some(("accepted".into(), ip, ip))
        );
    }

    #[tokio::test]
    async fn single_answer_wins_even_with_simultaneous_submissions() {
        let host = DirectHost::start(bind(), "offer".into()).await.unwrap();
        let addr = host.local_addr();
        let request = Uuid::new_v4();
        let key = host.pairing_code();
        assert_eq!(fetch_offer(addr, key, request).await.unwrap(), None);
        host.approve_request(addr.ip(), host.requests()[0].id)
            .unwrap();
        let (a, b) = tokio::join!(
            send_answer(addr, key, request, "a"),
            send_answer(addr, key, request, "b")
        );
        assert_ne!(a.is_ok(), b.is_ok());
        assert_eq!(accepted(&host).await.0, if a.is_ok() { "a" } else { "b" });
    }

    #[tokio::test]
    async fn individually_approved_pair_survives_restart_but_cannot_open_video_without_new_consent()
    {
        let dir = tempfile::tempdir().unwrap();
        let h = paired_host(dir.path()).await;
        let addr = h.local_addr();
        let key = h.pairing_code().to_owned();
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        let (ada, bob) = (device("Ada's Mac"), device("Bob's laptop"));
        assert!(pair(addr, &key, a, &ada).await.unwrap().is_none());
        assert!(pair(addr, &key, b, &bob).await.unwrap().is_none());
        assert!(h.answer().is_none());
        let requests = h.requests();
        assert_eq!(requests.len(), 2);
        assert!(requests[0].identity == ada && requests[0].kind == RequestKind::Pair);
        assert!(legacy_preview(addr, &key).await.is_err());
        // Refuse preview on the receiving end as well, even with the right onboarding PSK.
        assert!(
            exchange(addr, &key, &encode(GET_PREVIEW, Some(a), ""))
                .await
                .is_err()
        );
        h.reject_request(addr.ip(), requests[1].id).unwrap();
        h.approve_request(addr.ip(), requests[0].id).unwrap();
        assert!(
            pair(addr, &key, b, &bob)
                .await
                .err()
                .unwrap()
                .contains("declined")
        );
        let saved = pair(addr, &key, a, &ada).await.unwrap().unwrap();
        assert_eq!(saved.name, "Office");
        assert_ne!(saved.credential, key);
        assert!(h.requests().is_empty());
        assert_eq!(
            pair(addr, &key, a, &ada).await.unwrap().unwrap().credential,
            saved.credential
        );
        h.stop().await;
        let h = paired_host(dir.path()).await;
        let addr = h.local_addr();
        let v = Uuid::new_v4();
        assert_ne!(h.pairing_code(), key);
        assert_eq!(legacy_preview(addr, &saved.credential).await.unwrap(), None);
        assert!(h.requests().is_empty());
        assert!(
            send_answer(addr, &saved.credential, v, "early")
                .await
                .is_err()
        );
        assert_eq!(
            view_offer(addr, &saved.credential, v, &ada).await.unwrap(),
            None
        );
        assert_eq!(h.requests()[0].kind, RequestKind::View);
        h.approve_request(addr.ip(), h.requests()[0].id).unwrap();
        assert!(fetch_offer(addr, h.pairing_code(), v).await.is_err());
        assert!(
            send_answer(addr, h.pairing_code(), v, "wrong")
                .await
                .is_err()
        );
        assert_eq!(
            view_offer(addr, &saved.credential, v, &ada).await.unwrap(),
            Some("offer".into())
        );
        send_answer(addr, &saved.credential, v, "answer")
            .await
            .unwrap();
        assert_eq!(accepted(&h).await.0, "answer");
        // Pair or refresh on the same host while the existing media slot is occupied.
        let another = Uuid::new_v4();
        assert!(
            pair(addr, h.pairing_code(), another, &bob)
                .await
                .unwrap()
                .is_none()
        );
        h.approve_request(addr.ip(), h.requests()[0].id).unwrap();
        let second = pair(addr, h.pairing_code(), another, &bob)
            .await
            .unwrap()
            .unwrap();
        assert_ne!(second.credential, saved.credential);
        assert_eq!(
            legacy_preview(addr, &second.credential).await.unwrap(),
            None
        );
        assert!(
            view_offer(addr, &second.credential, Uuid::new_v4(), &bob)
                .await
                .is_err()
        );
        let different = tempfile::tempdir().unwrap();
        let h2 = paired_host(different.path()).await;
        assert!(
            legacy_preview(h2.local_addr(), &second.credential)
                .await
                .is_err()
        );
    }

    async fn enroll(h: &DirectHost, client: &Identity, remember: bool) -> PairedHost {
        let addr = h.local_addr();
        let key = h.pairing_code();
        let req = Uuid::new_v4();
        assert!(pair(addr, key, req, client).await.unwrap().is_none());
        let card = h
            .requests()
            .into_iter()
            .find(|c| c.kind == RequestKind::Pair && c.identity == *client)
            .unwrap();
        assert!(card.can_trust && card.device == Some(card.id));
        if remember {
            h.approve_trusting(addr.ip(), card.id).await.unwrap();
        } else {
            h.approve_request(addr.ip(), card.id).unwrap();
        }
        pair(addr, key, req, client).await.unwrap().unwrap()
    }

    #[tokio::test]
    async fn checked_pair_survives_restart_but_never_trusts_the_ip_display_name_or_legacy_key() {
        use std::sync::atomic::AtomicUsize;
        let dir = tempfile::tempdir().unwrap();
        let h = paired_host(dir.path()).await;
        let name = device("Same PC");
        let a = enroll(&h, &name, true).await;
        let b = enroll(&h, &name, false).await;
        let aid = Key::parse(&a.credential).unwrap().id.unwrap();
        let bid = Key::parse(&b.credential).unwrap().id.unwrap();
        let store = trust::TrustStore::new(dir.path());
        assert_eq!(
            store.list().unwrap(),
            vec![TrustedDevice {
                id: aid,
                name: name.name.clone()
            }]
        );
        h.stop().await;
        let h = paired_host(dir.path()).await;
        let addr = h.local_addr();
        let wrong = b.credential.replace(&bid.to_string(), &aid.to_string());
        assert!(
            view_offer(addr, &wrong, Uuid::new_v4(), &name)
                .await
                .is_err()
        );
        let legacy = Uuid::new_v4();
        assert!(
            fetch_offer(addr, h.pairing_code(), legacy)
                .await
                .unwrap()
                .is_none()
        );
        let old = h.requests()[0].clone();
        assert!(!old.can_trust);
        assert!(h.approve_trusting(addr.ip(), old.id).await.is_err());
        let untrusted = Uuid::new_v4();
        assert!(
            view_offer(addr, &b.credential, untrusted, &name)
                .await
                .unwrap()
                .is_none()
        );
        let impostor = h
            .requests()
            .into_iter()
            .find(|r| r.device == Some(bid))
            .unwrap();
        assert!(impostor.name_taken && !old.name_taken);
        let hex = bid.simple().to_string().to_ascii_uppercase();
        assert_eq!(
            impostor.fingerprint(),
            Some(format!("{}-{}", &hex[..4], &hex[4..8]))
        );
        let req = Uuid::new_v4();
        assert!(
            view_offer(addr, &a.credential, req, &name)
                .await
                .unwrap()
                .is_some()
        );
        assert!(h.requests().is_empty());
        assert!(
            view_offer(addr, &b.credential, untrusted, &name)
                .await
                .is_err()
        );
        assert!(
            send_answer(addr, &b.credential, req, "wrong")
                .await
                .is_err()
        );
        send_answer(addr, &a.credential, req, "answer")
            .await
            .unwrap();
        accepted(&h).await;
        let stopped = Arc::new(AtomicUsize::new(0));
        let listener = stopped.clone();
        let _watch = h
            .watch_paired_viewer(move || {
                listener.fetch_add(1, Ordering::SeqCst);
            })
            .await
            .unwrap()
            .unwrap();
        store.forget(bid).unwrap();
        assert_eq!(stopped.load(Ordering::SeqCst), 0);
        store.forget(aid).unwrap();
        assert_eq!(stopped.load(Ordering::SeqCst), 1);
        h.stop().await;
        assert!(
            view_offer(addr, &a.credential, Uuid::new_v4(), &name)
                .await
                .is_err()
        );
        // Removing the approval also ends the pairing, across restarts.
        let h = paired_host(dir.path()).await;
        let addr = h.local_addr();
        for credential in [&a.credential, &b.credential] {
            assert!(
                view_offer(addr, credential, Uuid::new_v4(), &name)
                    .await
                    .unwrap_err()
                    .contains("declined")
            );
            assert!(preview(addr, credential, true).await.is_err());
        }
        assert!(h.requests().is_empty());
        let again = enroll(&h, &name, true).await;
        assert_ne!(Key::parse(&again.credential).unwrap().id, Some(aid));
        assert!(
            view_offer(addr, &again.credential, Uuid::new_v4(), &name)
                .await
                .unwrap()
                .is_some()
        );
    }

    #[tokio::test]
    async fn trust_on_a_saved_view_applies_to_current_session_and_pending_auto_offer_can_be_revoked()
     {
        let dir = tempfile::tempdir().unwrap();
        let h = paired_host(dir.path()).await;
        let addr = h.local_addr();
        let name = device("Mac");
        let pc = enroll(&h, &name, false).await;
        let id = Key::parse(&pc.credential).unwrap().id.unwrap();
        let req = Uuid::new_v4();
        assert!(
            view_offer(addr, &pc.credential, req, &name)
                .await
                .unwrap()
                .is_none()
        );
        let card = h.requests()[0].clone();
        assert!(card.can_trust);
        h.approve_trusting(addr.ip(), card.id).await.unwrap();
        assert!(
            view_offer(addr, &pc.credential, req, &name)
                .await
                .unwrap()
                .is_some()
        );
        send_answer(addr, &pc.credential, req, "answer")
            .await
            .unwrap();
        accepted(&h).await;
        let interrupted = Arc::new(tokio::sync::Notify::new());
        let signal = interrupted.clone();
        let _watch = h
            .watch_paired_viewer(move || signal.notify_one())
            .await
            .unwrap()
            .unwrap();
        // Simulate Settings in a different local Zet process.
        std::fs::remove_file(dir.path().join("trusted-devices").join(id.to_string())).unwrap();
        timeout(Duration::from_secs(3), interrupted.notified())
            .await
            .unwrap();
        h.stop().await;
        let h = paired_host(dir.path()).await;
        let addr = h.local_addr();
        let req = Uuid::new_v4();
        assert!(
            view_offer(addr, &pc.credential, req, &name)
                .await
                .unwrap()
                .is_none()
        );
        h.approve_trusting(addr.ip(), h.requests()[0].id)
            .await
            .unwrap();
        assert!(
            view_offer(addr, &pc.credential, req, &name)
                .await
                .unwrap()
                .is_some()
        );
        trust::TrustStore::new(dir.path()).forget(id).unwrap();
        assert!(
            send_answer(addr, &pc.credential, req, "answer")
                .await
                .is_err()
        );
        assert!(h.answer().is_none());
    }

    #[tokio::test]
    async fn failing_to_save_trust_leaves_the_request_pending_and_allows_an_ordinary_approval() {
        let dir = tempfile::tempdir().unwrap();
        let h = paired_host(dir.path()).await;
        std::fs::write(dir.path().join("trusted-devices"), b"occupied").unwrap();
        let addr = h.local_addr();
        let req = Uuid::new_v4();
        let name = device("Laptop");
        assert!(
            pair(addr, h.pairing_code(), req, &name)
                .await
                .unwrap()
                .is_none()
        );
        let card = h.requests()[0].id;
        assert!(h.approve_trusting(addr.ip(), card).await.is_err());
        assert_eq!(h.requests()[0].id, card);
        assert!(
            pair(addr, h.pairing_code(), req, &name)
                .await
                .unwrap()
                .is_none()
        );
        h.approve_request(addr.ip(), card).unwrap();
        let pc = pair(addr, h.pairing_code(), req, &name)
            .await
            .unwrap()
            .unwrap();
        let view = Uuid::new_v4();
        assert!(
            view_offer(addr, &pc.credential, view, &name)
                .await
                .unwrap()
                .is_none()
        );
        h.approve_request(addr.ip(), h.requests()[0].id).unwrap();
        send_answer(addr, &pc.credential, view, "answer")
            .await
            .unwrap();
        accepted(&h).await;
        assert!(
            h.watch_paired_viewer(|| panic!("ordinary view"))
                .await
                .unwrap()
                .is_some_and(|watch| !watch.trusted())
        );
    }

    #[tokio::test]
    async fn cancellation_and_expiry_remove_only_the_original_request() {
        let dir = tempfile::tempdir().unwrap();
        let h = paired_host(dir.path()).await;
        let addr = h.local_addr();
        let key = h.pairing_code();
        let client = device("Mac");
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        pair(addr, key, a, &client).await.unwrap();
        pair(addr, key, b, &client).await.unwrap();
        let cards = h.requests();
        cancel_pair(addr, key, a).await.unwrap();
        assert_eq!(h.requests().len(), 1);
        assert_eq!(h.requests()[0].id, cards[1].id);
        assert!(h.approve_request(addr.ip(), cards[0].id).is_err());
        let early = Uuid::new_v4();
        cancel_pair(addr, key, early).await.unwrap();
        assert!(
            pair(addr, key, early, &client)
                .await
                .err()
                .unwrap()
                .contains("declined")
        );
        assert_eq!(h.requests().len(), 1);
        let mut state = Inbox::default();
        let now = Instant::now();
        let p = Peer {
            ip: addr.ip(),
            request: a,
            device: None,
        };
        state.poll(p, client.clone(), RequestKind::View, now, false, false);
        let first = state.visible()[0].id;
        let later = now + Duration::from_secs(90);
        state.poll(p, client, RequestKind::View, later, false, false);
        assert!(state.decide(addr.ip(), first, true, false, later).is_err());
    }

    #[tokio::test]
    async fn stopping_cancels_incomplete_handshakes_and_releases_port() {
        let h = DirectHost::start(bind(), "offer".into()).await.unwrap();
        let addr = h.local_addr();
        let mut stalled = TcpStream::connect(addr).await.unwrap();
        timeout(Duration::from_secs(1), h.stop()).await.unwrap();
        assert!(TcpListener::bind(addr).await.is_ok());
        assert!(!matches!(stalled.read(&mut [0; 1]).await, Ok(1)));
    }

    #[tokio::test]
    async fn silent_connections_are_limited_per_address_and_time_out_quickly() {
        let h = DirectHost::start(bind(), "offer".into()).await.unwrap();
        let addr = h.local_addr();
        let mut stalled = Vec::new();
        for _ in 0..MAX_UNVERIFIED_PER_IP {
            stalled.push(TcpStream::connect(addr).await.unwrap());
        }
        let closed = |mut stream: TcpStream, wait| async move {
            matches!(
                timeout(wait, stream.read(&mut [0; 1])).await,
                Ok(Ok(0) | Err(_))
            )
        };
        let extra = TcpStream::connect(addr).await.unwrap();
        assert!(closed(extra, HELLO_TIMEOUT + Duration::from_secs(1)).await);
        for stream in stalled {
            assert!(closed(stream, HELLO_TIMEOUT + Duration::from_secs(1)).await);
        }
        assert_eq!(
            fetch_offer(addr, h.pairing_code(), Uuid::new_v4())
                .await
                .unwrap(),
            None
        );
    }

    #[test]
    fn several_computers_behind_one_nat_can_request_pairing() {
        let mut inbox = Inbox::default();
        let now = Instant::now();
        for n in 0..MAX_PEER_REQUESTS * 2 {
            let peer = Peer {
                ip: [10, 0, 0, 1].into(),
                request: Uuid::new_v4(),
                device: None,
            };
            assert!(matches!(
                inbox.poll(
                    peer,
                    device(&format!("Laptop {n}")),
                    RequestKind::Pair,
                    now,
                    false,
                    false
                ),
                Response::Status(WAITING)
            ));
        }
        assert_eq!(inbox.visible().len(), MAX_PEER_REQUESTS * 2);
    }

    #[test]
    fn one_peer_cannot_fill_the_request_list() {
        let mut inbox = Inbox::default();
        let now = Instant::now();
        let peer = |ip: [u8; 4], device| Peer {
            ip: ip.into(),
            request: Uuid::new_v4(),
            device,
        };
        let mut poll = |p| inbox.poll(p, device("PC"), RequestKind::View, now, false, false);
        let saved = Some(Uuid::new_v4());
        for _ in 0..MAX_PEER_REQUESTS {
            assert!(matches!(
                poll(peer([10, 0, 0, 1], None)),
                Response::Status(WAITING)
            ));
            assert!(matches!(
                poll(peer([10, 0, 0, 2], saved)),
                Response::Status(WAITING)
            ));
        }
        assert!(matches!(
            poll(peer([10, 0, 0, 1], None)),
            Response::Status(BUSY)
        ));
        // A saved device is limited by its ID, not by the address it uses.
        assert!(matches!(
            poll(peer([10, 0, 0, 3], saved)),
            Response::Status(BUSY)
        ));
        let other = Some(Uuid::new_v4());
        assert!(matches!(
            poll(peer([10, 0, 0, 1], other)),
            Response::Status(WAITING)
        ));
        assert!(matches!(
            poll(peer([10, 0, 0, 3], None)),
            Response::Status(WAITING)
        ));
    }
}
