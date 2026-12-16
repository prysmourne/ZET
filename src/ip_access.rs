//! A running host owns both sockets and their automatic IPv4 router lease.
use crate::{
    direct::{DEFAULT_PORT, DirectHost, FALLBACK_PORT, HostIdentity},
    direct_media::MediaBridge,
    direct_sdp::Invitation,
    port_mapping::Mapping,
};
use std::{io, net::SocketAddr};
use tokio::net::TcpListener;

#[cfg(test)]
mod tests;

// Keep both real sockets through startup. A probe followed by a second bind
// would let two hosts choose the same port or publish a TCP-only endpoint.
struct Sockets {
    tcp: TcpListener,
    media: MediaBridge,
}

fn port_conflict(e: &io::Error) -> bool {
    // Windows can report WSAEACCES for an exclusively held or excluded port.
    matches!(
        e.kind(),
        io::ErrorKind::AddrInUse | io::ErrorKind::PermissionDenied
    )
}

impl Sockets {
    async fn bind(address: SocketAddr) -> io::Result<Self> {
        let mut conflicts = Vec::new();
        loop {
            let media = MediaBridge::bind(address).await.map_err(|e| {
                io::Error::new(e.kind(), format!("Could not open UDP port {address}: {e}"))
            })?;
            let actual = media.public_addr();
            match TcpListener::bind(actual).await {
                Ok(tcp) => return Ok(Self { tcp, media }),
                // Port zero selects a free *UDP* port. Hold failed candidates
                // until the OS chooses another one, then release them together.
                // Bound temporary descriptors if the local TCP pool is exhausted.
                Err(e) if address.port() == 0 && port_conflict(&e) && conflicts.len() < 16 => {
                    conflicts.push(media)
                }
                Err(e) => {
                    return Err(io::Error::new(
                        e.kind(),
                        format!("Could not open TCP port {actual}: {e}"),
                    ));
                }
            }
        }
    }

    async fn automatic(mut address: SocketAddr, preferred: [u16; 2]) -> io::Result<Self> {
        for port in preferred {
            address.set_port(port);
            match Self::bind(address).await {
                Err(e) if port_conflict(&e) => continue,
                result => return result,
            }
        }
        address.set_port(0);
        Self::bind(address).await
    }
}

pub(crate) struct Binding {
    pub signaling: DirectHost,
    offer: Invitation,
    pub(crate) z1: Option<crate::z1::Route>,
    media: MediaBridge,
    pub mapping: Option<Mapping>,
}

impl Binding {
    pub async fn for_host(
        bind: SocketAddr,
        offer: Invitation,
        host: Option<HostIdentity>,
        hevc_available: bool,
        port_mapping: bool,
    ) -> Result<Self, String> {
        let sockets = if bind.port() == 0 {
            Sockets::automatic(bind, [DEFAULT_PORT, FALLBACK_PORT]).await
        } else {
            Sockets::bind(bind).await
        }
        .map_err(|e| e.to_string())?;
        Self::start(sockets, offer, host, hevc_available, port_mapping)
    }

    #[cfg(test)]
    pub async fn listen(
        bind: SocketAddr,
        offer: Invitation,
        host: Option<HostIdentity>,
    ) -> Result<Self, String> {
        let sockets = Sockets::bind(bind).await.map_err(|e| e.to_string())?;
        Self::start(sockets, offer, host, false, false)
    }

    fn start(
        sockets: Sockets,
        offer: Invitation,
        host: Option<HostIdentity>,
        hevc_available: bool,
        port_mapping: bool,
    ) -> Result<Self, String> {
        offer.ice()?.validate().map_err(|e| e.to_string())?;
        let Sockets { tcp, media } = sockets;
        let signaling = DirectHost::from_listener(tcp, &offer, hevc_available, host)?;
        let mapping = if port_mapping {
            Mapping::start(signaling.local_addr())
        } else {
            None
        };
        Ok(Self {
            signaling,
            z1: None,
            media,
            offer,
            mapping,
        })
    }

    pub fn addresses(&self) -> Vec<SocketAddr> {
        let bind = self.signaling.local_addr();
        if !bind.ip().is_unspecified() {
            return vec![bind];
        }
        let mut addresses: Vec<_> = if_addrs::get_if_addrs()
            .unwrap_or_default()
            .into_iter()
            .filter(|a| {
                a.is_oper_up()
                    && !a.is_loopback()
                    && !a.is_link_local()
                    && a.ip().is_ipv4() == bind.is_ipv4()
            })
            .map(|a| SocketAddr::new(a.ip(), bind.port()))
            .collect();
        addresses.sort_unstable();
        addresses.dedup();
        addresses
    }

    pub async fn answer(&mut self) -> Result<Option<Invitation>, String> {
        let Some((code, remote, local)) = self.signaling.answer() else {
            return Ok(None);
        };
        let answer = Invitation::read(&code, "answer")?;
        if answer.id != self.offer.id {
            return Err("The answer belongs to a different session.".into());
        }
        if self.offer.z1.is_some() && answer.z1.is_some() {
            self.z1 = self.media.prepare_z1();
        }
        let addr = self
            .media
            .activate(local, remote, self.offer.ice()?, answer.ice()?)
            .await
            .map_err(|e| e.to_string())?;
        Ok(Some(answer.routed(addr)))
    }

    pub async fn close(self) {
        tokio::join!(self.signaling.stop(), self.media.shutdown(), async {
            if let Some(mapping) = self.mapping {
                mapping.stop().await;
            }
        });
    }
}
