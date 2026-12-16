//! Z1 is an optional datagram path within an already approved direct session.
//! The existing authenticated signaling carries ephemeral public keys. The
//! reliable channel remains authoritative for grants, clicks and session life.
pub(crate) mod sound;
mod wire;

use crate::direct_media::bind_udp;
use ring::{agreement, hkdf};
use std::{
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{net::UdpSocket, sync::mpsc, time};
use uuid::Uuid;
pub(crate) use wire::*;

// Sender and receiver must agree when a delivery sample is for draining
// the queue only. It must never be treated as evidence of spare capacity.
pub(crate) const QUEUE_GROWTH_US: i64 = 5_000;

pub(crate) struct KeyPair {
    pub public: [u8; 32],
    private: agreement::EphemeralPrivateKey,
}

impl KeyPair {
    pub fn new() -> Option<Self> {
        let private = agreement::EphemeralPrivateKey::generate(
            &agreement::X25519,
            &ring::rand::SystemRandom::new(),
        )
        .ok()?;
        let public = private
            .compute_public_key()
            .ok()?
            .as_ref()
            .try_into()
            .ok()?;
        Some(Self { public, private })
    }

    fn agree(self, peer: [u8; 32], session: Uuid, host: bool) -> Option<(Seal, Open)> {
        let public = agreement::UnparsedPublicKey::new(&agreement::X25519, peer);
        let (server, client) = if host {
            (self.public, peer)
        } else {
            (peer, self.public)
        };
        agreement::agree_ephemeral(self.private, &public, |secret| {
            let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, session.as_bytes()).extract(secret);
            let key = |role: &[u8]| {
                let info: &[&[u8]] = &[b"Zet Z1 v1", &server, &client, role];
                let okm = prk.expand(info, &ring::aead::CHACHA20_POLY1305).ok()?;
                Some(ring::aead::LessSafeKey::new(okm.into()))
            };
            let down = key(b"host")?;
            let up = key(b"viewer")?;
            let (send, receive) = if host { (down, up) } else { (up, down) };
            Some((Seal::new(send), Open::new(receive)))
        })
        .ok()?
    }
}

pub(crate) struct Link {
    pub socket: Arc<UdpSocket>,
    pub peer: SocketAddr,
    pub tx: Seal,
    active: AtomicBool,
    pub batching: AtomicBool,
    connected: bool,
}

impl Link {
    fn new(socket: Arc<UdpSocket>, peer: SocketAddr, tx: Seal, connected: bool) -> Arc<Self> {
        Arc::new(Self {
            socket,
            peer,
            tx,
            connected,
            active: AtomicBool::new(false),
            batching: AtomicBool::new(!connected && crate::direct_media::batch::enabled()),
        })
    }

    pub fn active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }

    pub fn stop(&self) {
        self.active.store(false, Ordering::Release);
    }

    pub fn try_send(&self, kind: u8, data: &[u8]) -> io::Result<()> {
        let mut packet = [0; MTU];
        let n = self.tx.seal(kind, data, &mut packet)?;
        if self.connected {
            self.socket.try_send(&packet[..n]).map(|_| ())
        } else {
            self.socket.try_send_to(&packet[..n], self.peer).map(|_| ())
        }
    }
}

pub(crate) struct Viewer {
    pub link: Arc<Link>,
    pub rx: Open,
}

impl Viewer {
    pub async fn prepare(peer: SocketAddr, host: [u8; 32], id: Uuid) -> Option<([u8; 32], Self)> {
        let local = if peer.is_ipv4() {
            IpAddr::V4(Ipv4Addr::UNSPECIFIED)
        } else {
            IpAddr::V6(Ipv6Addr::UNSPECIFIED)
        };
        let socket = bind_udp(SocketAddr::new(local, 0)).ok()?;
        socket.connect(peer).await.ok()?;
        let keys = KeyPair::new()?;
        let public = keys.public;
        let (tx, rx) = keys.agree(host, id, false)?;
        Some((
            public,
            Self {
                link: Link::new(Arc::new(socket), peer, tx, true),
                rx,
            },
        ))
    }

    pub fn respond(&self, challenge: &[u8]) {
        if challenge.len() == 16 && self.link.try_send(READY, challenge).is_ok() {
            self.link.active.store(true, Ordering::Release);
        }
    }
}

// Only short viewer messages pass through the fixed-port relay. Video never
// enters this queue. Forwarding cannot stall ICE, even if the viewer goes away.
pub(crate) const UP_MTU: usize = 320;
pub(crate) struct Incoming {
    pub peer: SocketAddr,
    pub size: usize,
    pub bytes: [u8; UP_MTU],
}

pub(crate) struct Route {
    pub socket: Arc<UdpSocket>,
    pub inbox: mpsc::Receiver<Incoming>,
}

impl Route {
    pub async fn accept(
        mut self,
        key: KeyPair,
        peer: [u8; 32],
        id: Uuid,
    ) -> Option<(Arc<Link>, Open, mpsc::Receiver<Incoming>)> {
        let (tx, mut rx) = key.agree(peer, id, true)?;
        let mut challenge = [0; 16];
        // Reply only after authenticating the hello. Do not send media to the
        // observed mapping until the owner of the keys proves return reachability.
        let mut candidate = None;
        let peer = time::timeout(Duration::from_millis(850), async {
            while let Some(mut item) = self.inbox.recv().await {
                let Some((kind, data)) = rx.open(&mut item.bytes[..item.size]) else {
                    continue;
                };
                match kind {
                    HELLO if data.len() == challenge.len() => {
                        if candidate != Some(item.peer) {
                            getrandom::fill(&mut challenge).ok()?;
                            candidate = Some(item.peer);
                        }
                        let mut packet = [0; MTU];
                        let n = tx.seal(CHALLENGE, &challenge, &mut packet).ok()?;
                        let _ = self.socket.send_to(&packet[..n], item.peer).await;
                    }
                    READY if candidate == Some(item.peer) && data == challenge => {
                        return candidate;
                    }
                    _ => {}
                }
            }
            None
        })
        .await
        .ok()??;
        let link = Link::new(self.socket, peer, tx, false);
        link.active.store(true, Ordering::Release);
        Some((link, rx, self.inbox))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matching_public_keys_cannot_cross_the_approved_session() {
        let host = KeyPair::new().unwrap();
        let viewer = KeyPair::new().unwrap();
        let public = host.public;
        let (tx, _) = host.agree(viewer.public, Uuid::new_v4(), true).unwrap();
        let (_, mut rx) = viewer.agree(public, Uuid::new_v4(), false).unwrap();
        let mut packet = [0; MTU];
        let n = tx.seal(VIDEO, b"picture", &mut packet).unwrap();
        assert!(rx.open(&mut packet[..n]).is_none());
    }

    #[test]
    fn encrypted_packets_are_directional_session_bound_and_replay_safe() {
        let host = KeyPair::new().unwrap();
        let viewer = KeyPair::new().unwrap();
        let session = Uuid::new_v4();
        let public = host.public;
        let (tx, mut wrong) = host.agree(viewer.public, session, true).unwrap();
        let (_, mut rx) = viewer.agree(public, session, false).unwrap();
        let packet = |body: &[u8]| {
            let mut p = [0; MTU];
            let n = tx.seal(VIDEO, body, &mut p).unwrap();
            p[..n].to_vec()
        };
        let mut a = packet(b"first");
        let b = packet(b"second");
        assert!(wrong.open(&mut b.clone()).is_none());
        for i in 0..b.len() {
            let mut bad = b.clone();
            bad[i] ^= 0x80;
            assert!(rx.open(&mut bad).is_none());
        }
        assert_eq!(rx.open(&mut b.clone()).unwrap().1, b"second");
        assert!(rx.open(&mut b.clone()).is_none());
        assert_eq!(rx.open(&mut a).unwrap().1, b"first");
        let old = packet(b"stale");
        for _ in 0..2048 {
            assert!(rx.open(&mut packet(b"new")).is_some());
        }
        assert!(rx.open(&mut old.clone()).is_none());
        assert!(
            KeyPair::new()
                .unwrap()
                .agree([0; 32], session, false)
                .is_none()
        );
    }
}
