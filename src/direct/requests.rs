use super::{BUSY, DENIED, FINISHED, Identity, OFFER, TrustedDevice, WAITING};
use std::{
    collections::VecDeque,
    net::IpAddr,
    time::{Duration, Instant},
};
use uuid::Uuid;

const TTL: Duration = Duration::from_secs(30);
// Bound memory for authenticated peers polling from many request identities.
const MAX_REQUESTS: usize = 64;
// One peer cannot crowd out the cards of other peers.
pub(super) const MAX_PEER_REQUESTS: usize = 4;

pub(super) type Answer = (String, IpAddr, IpAddr);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RequestKind {
    Pair,
    View,
}

#[derive(Clone)]
pub struct Request {
    pub ip: IpAddr,
    pub id: Uuid,
    pub identity: Identity,
    pub kind: RequestKind,
    pub can_trust: bool,
    /// The ID a trust decision applies to. The display name is chosen by the peer.
    pub device: Option<Uuid>,
    /// A trusted device with another ID already uses this name.
    pub name_taken: bool,
}

impl Request {
    pub fn fingerprint(&self) -> Option<String> {
        let hex = self.device?.simple().to_string().to_ascii_uppercase();
        Some(format!("{}-{}", &hex[..4], &hex[4..8]))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Peer {
    pub ip: IpAddr,
    pub request: Uuid,
    pub device: Option<Uuid>,
}

struct Entry {
    // This handle belongs to the current UI card. A stale click can never
    // accept a re-created request even if it reuses the same wire UUID.
    id: Uuid,
    peer: Peer,
    identity: Identity,
    kind: RequestKind,
    name_taken: bool,
    seen: Instant,
    decision: Decision,
}

impl Entry {
    // A pairing card's handle becomes the issued device ID.
    fn device(&self) -> Option<Uuid> {
        match self.kind {
            RequestKind::Pair => Some(self.id),
            RequestKind::View => self.peer.device,
        }
    }
}

enum Decision {
    Pending,
    Rejected,
    Paired(Uuid),
}

#[derive(Clone, Copy)]
struct Selection {
    owner: Peer,
    // Kept through the answer so an ordinary manual approval never inherits input.
    trusted: bool,
}

#[derive(Default)]
enum Media {
    #[default]
    Available,
    Offered(Selection, Uuid, Instant),
    Acknowledging(Selection),
    Answered(Selection, Answer),
}

pub(super) enum Response {
    Status(u8),
    Paired(Uuid),
}

#[derive(Default)]
pub(super) struct Inbox {
    requests: Vec<Entry>,
    // Polls and cancellation use separate TCP exchanges. Remember a cancel
    // briefly so an earlier poll arriving out of order cannot reopen its card.
    cancelled: VecDeque<(Peer, Instant)>,
    media: Media,
}

impl Inbox {
    fn expire(&mut self, now: Instant) {
        self.requests.retain(|e| now.duration_since(e.seen) < TTL);
        while self
            .cancelled
            .front()
            .is_some_and(|(_, seen)| now.duration_since(*seen) >= TTL)
        {
            self.cancelled.pop_front();
        }
        if matches!(self.media, Media::Offered(_, _, seen) if now.duration_since(seen) >= TTL) {
            self.media = Media::Available;
        }
    }

    pub fn visible(&mut self) -> Vec<Request> {
        self.expire(Instant::now());
        self.requests
            .iter()
            .filter(|e| matches!(e.decision, Decision::Pending))
            .map(|e| Request {
                ip: e.peer.ip,
                id: e.id,
                identity: e.identity.clone(),
                kind: e.kind,
                can_trust: e.device().is_some(),
                device: e.device(),
                name_taken: e.name_taken,
            })
            .collect()
    }

    pub fn knows(&self, peer: Peer) -> bool {
        self.requests
            .iter()
            .any(|e| e.peer.ip == peer.ip && e.peer.request == peer.request)
    }

    pub fn poll(
        &mut self,
        peer: Peer,
        identity: Identity,
        kind: RequestKind,
        now: Instant,
        trusted: bool,
        name_taken: bool,
    ) -> Response {
        self.expire(now);
        if self.cancelled.iter().any(|(who, _)| *who == peer) {
            return Response::Status(DENIED);
        }
        let trusted = trusted && kind == RequestKind::View && peer.device.is_some();
        // Forgetting an offered but not yet joined device returns it to the
        // ordinary approval path. A manual approval does not depend on trust.
        if let Media::Offered(selection, _, _) = self.media
            && selection.owner == peer
            && selection.trusted
            && !trusted
        {
            self.media = Media::Available;
        }
        // Keep the first identity attached to this request until it expires.
        if let Some(e) = self
            .requests
            .iter_mut()
            .find(|e| e.peer.ip == peer.ip && e.peer.request == peer.request)
        {
            if e.peer != peer || e.kind != kind || e.identity != identity {
                return Response::Status(DENIED);
            }
            return match e.decision {
                Decision::Pending => {
                    e.seen = now;
                    Response::Status(WAITING)
                }
                Decision::Rejected => Response::Status(DENIED),
                Decision::Paired(id) => Response::Paired(id),
            };
        }
        if kind == RequestKind::View {
            match &mut self.media {
                Media::Offered(selection, _, seen) if selection.owner == peer => {
                    *seen = now;
                    return Response::Status(OFFER);
                }
                Media::Acknowledging(selection) if selection.owner == peer => {
                    return Response::Status(FINISHED);
                }
                Media::Available if trusted => {
                    self.offer(peer, Uuid::new_v4(), now, true);
                    return Response::Status(OFFER);
                }
                Media::Available => {}
                _ => return Response::Status(BUSY),
            }
        }
        let same_peer = |e: &&Entry| match peer.device {
            Some(device) => e.peer.device == Some(device),
            None => e.peer.device.is_none() && e.peer.ip == peer.ip && e.identity == identity,
        };
        if self.requests.len() >= MAX_REQUESTS
            || self.requests.iter().filter(same_peer).count() >= MAX_PEER_REQUESTS
            || (peer.device.is_none()
                && self
                    .requests
                    .iter()
                    .filter(|e| {
                        e.peer.device.is_none()
                            && super::address_group(e.peer.ip) == super::address_group(peer.ip)
                    })
                    .count()
                    >= MAX_REQUESTS / 2)
        {
            return Response::Status(BUSY);
        }
        self.requests.push(Entry {
            id: Uuid::new_v4(),
            peer,
            identity,
            kind,
            name_taken,
            seen: now,
            decision: Decision::Pending,
        });
        Response::Status(WAITING)
    }

    fn pending(&self, ip: IpAddr, id: Uuid) -> Result<usize, String> {
        self.requests
            .iter()
            .position(|e| e.peer.ip == ip && e.id == id && matches!(e.decision, Decision::Pending))
            .ok_or_else(|| "The request has expired or already been answered.".into())
    }

    pub fn trust_target(
        &mut self,
        ip: IpAddr,
        id: Uuid,
        now: Instant,
    ) -> Result<TrustedDevice, String> {
        self.expire(now);
        let entry = &self.requests[self.pending(ip, id)?];
        let device = entry
            .device()
            .ok_or("Trust requires a saved device credential.")?;
        if entry.kind == RequestKind::View && !matches!(self.media, Media::Available) {
            return Err("Another viewer is already connected.".into());
        }
        Ok(TrustedDevice {
            id: device,
            name: entry.identity.name.clone(),
        })
    }

    fn offer(&mut self, peer: Peer, id: Uuid, now: Instant, trusted: bool) {
        self.media = Media::Offered(
            Selection {
                owner: peer,
                trusted,
            },
            id,
            now,
        );
        self.requests
            .retain(|e| e.kind != RequestKind::View || !matches!(e.decision, Decision::Pending));
    }

    pub fn decide(
        &mut self,
        ip: IpAddr,
        request: Uuid,
        accept: bool,
        trust: bool,
        now: Instant,
    ) -> Result<(), String> {
        self.expire(now);
        if accept
            && matches!(self.media, Media::Offered(selection,id,_) if selection.owner.ip==ip && id==request)
        {
            return Ok(());
        }
        let index = self.pending(ip, request)?;
        let entry = &mut self.requests[index];
        entry.seen = now;
        if !accept {
            entry.decision = Decision::Rejected;
        } else if entry.kind == RequestKind::Pair {
            // The host generated this UUID when it created the card. Only the
            // requester receives the associated Noise key after local approval.
            entry.decision = Decision::Paired(entry.id);
        } else {
            if !matches!(self.media, Media::Available) {
                return Err("Another viewer is already connected.".into());
            }
            let owner = entry.peer;
            self.offer(owner, request, now, trust && owner.device.is_some());
        }
        Ok(())
    }

    pub fn cancel(&mut self, peer: Peer) {
        let now = Instant::now();
        self.expire(now);
        self.cancelled.retain(|(who, _)| *who != peer);
        if self.cancelled.len() == MAX_REQUESTS {
            self.cancelled.pop_front();
        }
        self.cancelled.push_back((peer, now));
        self.requests.retain(|e| e.peer != peer);
        if matches!(self.media, Media::Offered(selection, _, _) if selection.owner == peer) {
            self.media = Media::Available;
        }
    }

    pub fn revoked(&mut self, device: Uuid) {
        self.requests.retain(|entry| entry.device() != Some(device));
        if matches!(self.media, Media::Offered(selection, _, _) if selection.owner.device == Some(device))
        {
            self.media = Media::Available;
        }
    }

    pub fn offered_trust(&self, peer: Peer) -> Option<bool> {
        match &self.media {
            Media::Offered(selection, _, _) if selection.owner == peer => Some(selection.trusted),
            _ => None,
        }
    }

    pub fn begin_answer(&mut self, peer: Peer) -> bool {
        self.expire(Instant::now());
        if let Media::Offered(selection, _, _) = self.media
            && selection.owner == peer
        {
            self.media = Media::Acknowledging(selection);
            return true;
        }
        false
    }
    pub fn finish_answer(&mut self, answer: Answer) {
        let Media::Acknowledging(selection) = self.media else {
            unreachable!("acknowledging answer owns the media slot")
        };
        self.media = Media::Answered(selection, answer);
    }
    pub fn answer(&self) -> Option<Answer> {
        if let Media::Answered(_, answer) = &self.media {
            Some(answer.clone())
        } else {
            None
        }
    }
    pub fn paired_viewer(&self) -> Option<(Uuid, bool)> {
        match &self.media {
            Media::Answered(selection, _) => {
                selection.owner.device.map(|id| (id, selection.trusted))
            }
            _ => None,
        }
    }
}
