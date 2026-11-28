use super::*;

/// A saved key's public lookup ID precedes Noise. The peer must prove it
/// holds the PSK before it receives the computer name or request body.
/// Reuse the verified transport for the first request on the selected port.
pub(crate) struct Authenticated {
    pub address: SocketAddr,
    stream: TcpStream,
    transport: TransportState,
}

impl Authenticated {
    pub async fn for_pair(addresses: &[SocketAddr], code: &str) -> Result<Self, String> {
        let key = Key::parse(code)?;
        if key.id.is_some() {
            return Err("Use the key displayed on the host to add a computer.".into());
        }
        Self::locate(addresses, &key).await
    }

    pub async fn for_view(addresses: &[SocketAddr], code: &str) -> Result<Self, String> {
        let key = Key::parse(code)?;
        if key.id.is_none() {
            return Err("This computer has not been paired.".into());
        }
        Self::locate(addresses, &key).await
    }

    async fn locate(addresses: &[SocketAddr], key: &Key) -> Result<Self, String> {
        let mut failures = Vec::new();
        for (i, &address) in addresses.iter().enumerate() {
            let attempt = Self::open(address, key);
            let result = if i + 1 == addresses.len() {
                attempt.await
            } else {
                // An unrelated service may accept TCP and never speak Noise.
                timeout(Duration::from_secs(3), attempt)
                    .await
                    .unwrap_or_else(|_| Err(format!("Timed out authenticating Zet at {address}.")))
            };
            match result {
                Ok(verified) => return Ok(verified),
                Err(e) => failures.push(e),
            }
        }
        Err(failures.join(" "))
    }

    pub(super) async fn open(address: SocketAddr, key: &Key) -> Result<Self, String> {
        let connect_error = |e: io::Error| {
            let reason = match e.kind() {
                io::ErrorKind::ConnectionRefused => "connection refused",
                io::ErrorKind::TimedOut => "timed out",
                io::ErrorKind::HostUnreachable | io::ErrorKind::NetworkUnreachable => "no route",
                _ => return format!("TCP connection to {address} failed ({e})."),
            };
            format!(
                "TCP connection to {address} failed ({reason}). Check the address, host firewall and TCP port forwarding. For a private VPN, use the host’s VPN address."
            )
        };
        let mut stream = timeout(EXCHANGE_TIMEOUT, TcpStream::connect(address))
            .await
            .map_err(|_| connect_error(io::ErrorKind::TimedOut.into()))?
            .map_err(connect_error)?;
        stream.set_nodelay(true).map_err(|e| e.to_string())?;
        let transport = timeout(EXCHANGE_TIMEOUT, async {
            if let Some(id) = key.id {
                stream.write_all(SAVED_HELLO).await.map_err(|e| e.to_string())?;
                stream.write_all(id.as_bytes()).await.map_err(|e| e.to_string())?;
            }
            handshake(&mut stream, &key.psk, None).await.map_err(|_| {
                format!("TCP port {address} is reachable, but Zet could not authenticate the key. Check the key and the forwarded port.")
            })
        }).await.map_err(|_| format!("TCP port {address} answered but the Zet handshake timed out. Check which application owns that port."))??;
        Ok(Self {
            address,
            stream,
            transport,
        })
    }

    pub(super) async fn send(mut self, request: &[u8]) -> Result<Vec<u8>, String> {
        timeout(EXCHANGE_TIMEOUT, async {
            transmit(&mut self.stream, &mut self.transport, request).await
                .map_err(|_| "Could not send the request to the host.")?;
            receive(&mut self.stream, &mut self.transport).await
                .map_err(|_| "The host did not acknowledge the request. Check that both computers run a compatible version of Zet.".to_owned())
        }).await.map_err(|_| format!("The authenticated host at {} did not answer in time.", self.address))?
    }

    async fn named(self, request: Uuid, tag: u8, identity: &Identity) -> Result<Vec<u8>, String> {
        identity.validate()?;
        let text = serde_json::to_string(identity).map_err(|e| e.to_string())?;
        self.send(&encode(tag, Some(request), &text)).await
    }
    pub async fn pair(
        self,
        request: Uuid,
        identity: &Identity,
    ) -> Result<Option<PairedHost>, String> {
        read_pair(&self.named(request, REQUEST_PAIR, identity).await?)
    }
    pub async fn view(self, request: Uuid, identity: &Identity) -> Result<Option<String>, String> {
        read_offer(&self.named(request, REQUEST_VIEW, identity).await?)
    }
}
