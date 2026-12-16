//! Session-scoped UDP path for WebRTC when the host forwards a fixed UDP port.
//! ICE, DTLS and SRTP still terminate at the two peers. Neither endpoint is
//! taken from a packet payload: each must send an authenticated connectivity
//! check from the IP already identified on its side of the signalling exchange.
pub(crate) mod batch;

use crate::z1;
use hmac::{Hmac, Mac};
use sha1::Sha1;
use socket2::{Domain, Protocol, Socket, Type};
use std::sync::Arc;
use std::{
    io,
    net::{IpAddr, SocketAddr},
};
use tokio::sync::mpsc;
use tokio::{net::UdpSocket, task::JoinHandle};

type Integrity = Hmac<Sha1>;

// A keyframe burst overflows the 64 KB default buffers on Windows.
const SOCKET_BUFFER: usize = 4 << 20;

pub(crate) fn bind_udp(address: SocketAddr) -> io::Result<UdpSocket> {
    let socket = Socket::new(
        Domain::for_address(address),
        Type::DGRAM,
        Some(Protocol::UDP),
    )?;
    // The OS may clamp the size; a smaller buffer still works.
    let _ = socket.set_recv_buffer_size(SOCKET_BUFFER);
    let _ = socket.set_send_buffer_size(SOCKET_BUFFER);
    socket.set_nonblocking(true)?;
    socket.bind(&address.into())?;
    UdpSocket::from_std(socket.into())
}

pub struct IceCredentials {
    pub ufrag: String,
    pub password: String,
}

impl IceCredentials {
    pub(crate) fn validate(&self) -> io::Result<()> {
        if !(4..=256).contains(&self.ufrag.len())
            || !(22..=256).contains(&self.password.len())
            || !self
                .ufrag
                .bytes()
                .chain(self.password.bytes())
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'+' | b'/'))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Invalid ICE credentials.",
            ));
        }
        Ok(())
    }
}

pub struct MediaBridge {
    public: Option<Arc<UdpSocket>>,
    z1: Option<mpsc::Sender<z1::Incoming>>,
    public_addr: SocketAddr,
    worker: Option<JoinHandle<()>>,
}

impl MediaBridge {
    pub async fn bind(listen: SocketAddr) -> io::Result<Self> {
        let public = bind_udp(listen)?;
        Ok(Self {
            public_addr: public.local_addr()?,
            public: Some(Arc::new(public)),
            z1: None,
            worker: None,
        })
    }

    pub fn prepare_z1(&mut self) -> Option<z1::Route> {
        let socket = self.public.as_ref()?.clone();
        let (sender, inbox) = mpsc::channel(128);
        self.z1 = Some(sender);
        Some(z1::Route { socket, inbox })
    }

    pub fn public_addr(&self) -> SocketAddr {
        self.public_addr
    }

    /// Call after local approval. Return the address to use as the sole remote
    /// UDP candidate in the host peer's copy of the answer.
    pub async fn activate(
        &mut self,
        host_interface: IpAddr,
        tcp_peer: IpAddr,
        host: IceCredentials,
        client: IceCredentials,
    ) -> io::Result<SocketAddr> {
        if host_interface.is_unspecified() || tcp_peer.is_unspecified() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "ICE path requires actual signalling addresses",
            ));
        }
        if self.public.is_none() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "ICE path already active",
            ));
        }
        let local = bind_udp(SocketAddr::new(host_interface, 0))?;
        let local_addr = local.local_addr()?;
        let local_path = Path::new(host_interface, &client, &host)?;
        let remote_path = Path::new(tcp_peer, &host, &client)?;
        let public = self.public.take().expect("checked above");
        let z1 = self.z1.take();
        self.worker = Some(tokio::spawn(async move {
            if let Err(error) = relay(local, local_path, public, remote_path, z1).await {
                eprintln!("Zet: the session's UDP connection failed: {error}");
            }
        }));
        Ok(local_addr)
    }

    pub async fn shutdown(mut self) {
        if let Some(worker) = self.worker.take() {
            worker.abort();
            let _ = worker.await;
        }
    }
}

impl Drop for MediaBridge {
    fn drop(&mut self) {
        if let Some(worker) = &self.worker {
            worker.abort();
        }
    }
}

struct Path {
    expected_ip: IpAddr,
    username: Vec<u8>,
    integrity: Integrity,
    source: Option<SocketAddr>,
    first_check: Option<Vec<u8>>,
}

impl Path {
    fn new(ip: IpAddr, receiver: &IceCredentials, sender: &IceCredentials) -> io::Result<Self> {
        // RFC 8445 §9.1.1: USERNAME is remote-ufrag:local-ufrag. The STUN
        // short-term password belongs to the recipient of the request.
        receiver.validate()?;
        sender.validate()?;
        Ok(Self {
            expected_ip: ip.to_canonical(),
            username: format!("{}:{}", receiver.ufrag, sender.ufrag).into_bytes(),
            integrity: Integrity::new_from_slice(receiver.password.as_bytes())
                .expect("HMAC permits arbitrary key lengths"),
            source: None,
            first_check: None,
        })
    }

    fn authenticate(&self, packet: &[u8]) -> bool {
        const HEADER: usize = 20;
        if packet.len() < HEADER || packet[..2] != [0, 1] // Binding Request
            || packet[4..8] != [0x21, 0x12, 0xa4, 0x42]
            || usize::from(u16::from_be_bytes([packet[2], packet[3]])) != packet.len() - HEADER
            || !packet.len().is_multiple_of(4)
        {
            return false;
        }

        let mut offset = HEADER;
        let mut saw_username = false;
        while offset < packet.len() {
            // The entire datagram and every padded attribute are 4-byte aligned.
            let kind = u16::from_be_bytes([packet[offset], packet[offset + 1]]);
            let size = usize::from(u16::from_be_bytes([packet[offset + 2], packet[offset + 3]]));
            let end = offset + 4 + size;
            let Some(value) = packet.get(offset + 4..end) else {
                return false;
            };
            match kind {
                0x0006 => {
                    if saw_username || value != self.username {
                        return false;
                    }
                    saw_username = true;
                }
                0x0008 => {
                    if !saw_username || size != 20 {
                        return false;
                    }
                    // RFC 8489 §14.5: write the length through MESSAGE-INTEGRITY
                    // in the header, but hash only bytes before the attribute.
                    let mut mac = self.integrity.clone();
                    mac.update(&packet[..2]);
                    mac.update(&((end - HEADER) as u16).to_be_bytes());
                    mac.update(&packet[4..offset]);
                    return mac.verify_slice(value).is_ok();
                }
                _ => {}
            }
            offset = end.next_multiple_of(4);
        }
        false
    }

    fn accepts(&mut self, from: SocketAddr, packet: &[u8]) -> bool {
        if let Some(source) = self.source {
            return source == from;
        }
        if from.ip().to_canonical() != self.expected_ip || !self.authenticate(packet) {
            return false;
        }
        self.source = Some(from);
        true
    }
}

// Windows may report ICMP errors from a previous datagram on recv_from.
// ICE retransmits checks; such an error is not a closed socket.
fn packet_error(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::Interrupted
            | io::ErrorKind::ConnectionRefused
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::NetworkUnreachable
            | io::ErrorKind::HostUnreachable
    )
}

async fn relay(
    local: UdpSocket,
    mut local_path: Path,
    public: Arc<UdpSocket>,
    mut remote_path: Path,
    z1: Option<mpsc::Sender<z1::Incoming>>,
) -> io::Result<()> {
    let mut local_buf = vec![0; 2 * batch::MAX_DATAGRAM];
    let mut public_buf = vec![0; batch::MAX_DATAGRAM];
    let mut batching = batch::enabled();
    loop {
        let (received, buf, inbound, path, outbound, opposite) = tokio::select! {
            packet = local.recv_from(&mut local_buf[..batch::MAX_DATAGRAM]) =>
                (packet, &mut local_buf, &local, &mut local_path, &*public, &mut remote_path),
            packet = public.recv_from(&mut public_buf) =>
                (packet, &mut public_buf, &*public, &mut remote_path, &local, &mut local_path),
        };
        let (size, from) = match received {
            Ok(received) => received,
            Err(error) if packet_error(&error) => continue,
            Err(error) => return Err(error),
        };
        let packet = &buf[..size];
        if std::ptr::eq(inbound, &*public) && packet.starts_with(z1::MAGIC) {
            if let Some(tx) = &z1
                && from.ip().to_canonical() == path.expected_ip
                && (z1::OVERHEAD..=z1::UP_MTU).contains(&size)
                && let Ok(slot) = tx.try_reserve()
            {
                let mut bytes = [0; z1::UP_MTU];
                bytes[..size].copy_from_slice(packet);
                slot.send(z1::Incoming {
                    peer: from,
                    size,
                    bytes,
                });
            }
            continue;
        }
        if !path.accepts(from, packet) {
            continue;
        }
        if let Some(destination) = opposite.source {
            // Forward the *first authenticated check* in each direction
            // immediately instead of losing it and waiting for ICE's retry.
            if let Some(first) = opposite.first_check.take()
                && let Err(e) = inbound.send_to(&first, from).await
                && !packet_error(&e)
            {
                return Err(e);
            }
            if batching && std::ptr::eq(inbound, &local) && batch::more(packet) {
                batch::forward(
                    inbound,
                    from,
                    outbound,
                    destination,
                    buf,
                    size,
                    &mut batching,
                )
                .await?;
            } else if let Err(e) = outbound.send_to(packet, destination).await
                && !packet_error(&e)
            {
                return Err(e);
            }
        } else if path.first_check.is_none() {
            path.first_check = Some(packet.to_vec());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{net::Ipv4Addr, time::Duration};
    use tokio::time::timeout;

    const LOOP: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);
    fn credentials(ufrag: &str) -> IceCredentials {
        IceCredentials {
            ufrag: ufrag.into(),
            password: "VOkJxbRl1RmTxUk/WvJxBt".into(),
        }
    }

    // Independent test vector from RFC 5769 §2.1 (nonzero STUN padding and
    // FINGERPRINT after MESSAGE-INTEGRITY are important compatibility cases).
    fn official_check() -> Vec<u8> {
        let hex = concat!(
            "000100582112a442b7e7a701bc34d686fa87dfae",
            "802200105354554e207465737420636c69656e74",
            "002400046e0001ff80290008932ff9b151263b36",
            "000600096576746a3a68367659202020",
            "000800149aeaa70cbfd8cb56781ef2b5b2d3f249c1b571a2",
            "80280004e57a3bcf"
        );
        (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn checks_authenticate_the_expected_direction_and_exact_source() {
        let valid = official_check();
        let mut path = Path::new(LOOP, &credentials("evtj"), &credentials("h6vY")).unwrap();
        assert!(path.authenticate(&valid));
        let mut wrong = valid.clone();
        wrong[12] ^= 1;
        assert!(!path.authenticate(&wrong));
        assert!(
            !Path::new(LOOP, &credentials("h6vY"), &credentials("evtj"))
                .unwrap()
                .authenticate(&valid)
        );
        for end in 0..valid.len() {
            assert!(!path.authenticate(&valid[..end]));
        }
        // Exercise an invalid attribute length with a valid overall STUN size.
        let mut invalid_length = valid.clone();
        invalid_length[22..24].copy_from_slice(&65535u16.to_be_bytes());
        assert!(!path.authenticate(&invalid_length));
        assert!(!path.accepts("127.0.0.2:1234".parse().unwrap(), &valid));
        let source = SocketAddr::new(LOOP, 1234);
        assert!(!path.accepts(source, &[0x16, 0xfe, 0xfd]));
        assert!(path.accepts(source, &valid));
        assert!(!path.accepts(SocketAddr::new(LOOP, 1235), &valid));
        assert!(path.accepts(source, &[0x16, 0xfe, 0xfd]));
    }

    fn signed_check(sender: &IceCredentials, target: &IceCredentials) -> Vec<u8> {
        let name = format!("{}:{}", target.ufrag, sender.ufrag);
        let mut packet = vec![0; 20];
        packet[1] = 1;
        packet[4..8].copy_from_slice(&[0x21, 0x12, 0xa4, 0x42]);
        packet.extend_from_slice(&[0, 6]);
        packet.extend_from_slice(&(name.len() as u16).to_be_bytes());
        packet.extend_from_slice(name.as_bytes());
        packet.resize(packet.len().next_multiple_of(4), 0);
        let length = (packet.len() + 24 - 20) as u16;
        packet[2..4].copy_from_slice(&length.to_be_bytes());
        let mut mac = Integrity::new_from_slice(target.password.as_bytes()).unwrap();
        mac.update(&packet);
        packet.extend_from_slice(&[0, 8, 0, 20]);
        packet.extend_from_slice(&mac.finalize().into_bytes());
        packet
    }

    async fn receive(socket: &UdpSocket) -> Vec<u8> {
        let mut buf = vec![0; 2048];
        let (n, _) = timeout(Duration::from_secs(2), socket.recv_from(&mut buf))
            .await
            .unwrap()
            .unwrap();
        buf.truncate(n);
        buf
    }

    #[tokio::test]
    async fn path_only_forwards_after_pairing_and_releases_port_on_stop() {
        let bind = SocketAddr::new(LOOP, 0);
        let mut bridge = MediaBridge::bind(bind).await.unwrap();
        let public = bridge.public_addr();
        let host = UdpSocket::bind(bind).await.unwrap();
        let client = UdpSocket::bind(bind).await.unwrap();
        let third = UdpSocket::bind(bind).await.unwrap();
        let host_check = signed_check(&credentials("host"), &credentials("peer"));
        let client_check = signed_check(&credentials("peer"), &credentials("host"));
        let local = bridge
            .activate(LOOP, LOOP, credentials("host"), credentials("peer"))
            .await
            .unwrap();
        third
            .send_to(b"early unknown packet", public)
            .await
            .unwrap();
        client.send_to(&client_check, public).await.unwrap();
        let mut unused = [0; 256];
        assert!(
            timeout(Duration::from_millis(40), client.recv_from(&mut unused))
                .await
                .is_err()
        );
        host.send_to(&host_check, local).await.unwrap();
        assert_eq!(receive(&host).await, client_check);
        assert_eq!(receive(&client).await, host_check);
        third.send_to(&client_check, public).await.unwrap();
        client
            .send_to(b"opaque encrypted input", public)
            .await
            .unwrap();
        assert_eq!(receive(&host).await, b"opaque encrypted input");
        host.send_to(b"opaque encrypted video", local)
            .await
            .unwrap();
        assert_eq!(receive(&client).await, b"opaque encrypted video");
        bridge.shutdown().await;
        UdpSocket::bind(public).await.unwrap();
        UdpSocket::bind(local).await.unwrap();
    }
}
