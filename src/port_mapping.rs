//! Starting a network-facing IPv4 host requests a leased TCP/UDP pair. The
//! worker is the only writer. Closing its owner releases the rules; a process
//! crash leaves the router's finite lease as the backstop.
use igd_next::{
    AddPortError, GatewayIpVersion, PortMappingProtocol as Protocol, SearchOptions,
    aio::{
        Gateway, Provider,
        tokio::{Tokio, search_gateway},
    },
};
use serde::Serialize;
use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4},
    time::Duration,
};
use tokio::{
    net::UdpSocket,
    sync::{oneshot, watch},
    task::JoinHandle,
};
use uuid::Uuid;

const LEASE_SECONDS: u32 = 300;
const PROTOCOLS: [Protocol; 2] = [Protocol::TCP, Protocol::UDP];

#[derive(Clone, Serialize)]
#[serde(tag = "state", rename_all = "camelCase")]
pub(crate) enum MappingStatus {
    Searching,
    Active { address: SocketAddrV4 },
    Failed { message: String },
}

pub(crate) struct Mapping {
    cancel: oneshot::Sender<()>,
    status: watch::Receiver<MappingStatus>,
    worker: JoinHandle<()>,
}

impl Mapping {
    pub(crate) fn start(bind: SocketAddr) -> Option<Self> {
        let SocketAddr::V4(bind) = bind else {
            return None;
        };
        if bind.ip().is_loopback() || bind.port() == 0 {
            return None;
        }
        Some(Self::with_gateway(discover(bind)))
    }

    fn with_gateway(
        discovery: impl Future<Output = Result<(Gateway<Tokio>, SocketAddrV4), String>> + Send + 'static,
    ) -> Self {
        let (cancel, mut cancelled) = oneshot::channel();
        let (updates, status) = watch::channel(MappingStatus::Searching);
        let worker = tokio::spawn(async move {
            // Discovery and address checks do not modify the router.
            let result = tokio::select! {
                biased;
                _ = &mut cancelled => return,
                found = discovery => found,
            };
            let result = match result {
                Ok((router, internal)) => {
                    let name = format!("Zet-{}", &Uuid::new_v4().simple().to_string()[..16]);
                    let mut lease = Lease {
                        router,
                        internal,
                        name,
                        attempted: [false; 2],
                    };
                    let result = lease.maintain(&mut cancelled, &updates).await;
                    lease.release().await;
                    result
                }
                Err(error) => Err(error),
            };
            if let Err(message) = result {
                updates.send_replace(MappingStatus::Failed { message });
            }
        });
        Self {
            cancel,
            status,
            worker,
        }
    }

    pub(crate) fn status(&self) -> MappingStatus {
        self.status.borrow().clone()
    }

    pub(crate) async fn stop(self) {
        // Dropping Mapping also drops the sole sender without aborting cleanup.
        let _ = self.cancel.send(());
        let _ = self.worker.await;
    }
}

async fn discover(bind: SocketAddrV4) -> Result<(Gateway<Tokio>, SocketAddrV4), String> {
    let mut opts = SearchOptions::default();
    opts.bind_addr = SocketAddrV4::new(*bind.ip(), 0).into();
    opts.gateway_ip_version = GatewayIpVersion::V4;
    opts.timeout = Some(Duration::from_secs(5));
    let gw = search_gateway(opts).await.map_err(|_| "The router did not respond to UPnP discovery. Check its UPnP settings or configure TCP and UDP port forwarding manually.")?;
    // The OS chooses the source address for this gateway. UDP connect sends
    // no datagrams. This avoids advertising a VPN or loopback address.
    let route = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))
        .await
        .map_err(|e| e.to_string())?;
    route.connect(gw.addr).await.map_err(|e| e.to_string())?;
    let SocketAddr::V4(mut local) = route.local_addr().map_err(|e| e.to_string())? else {
        return Err("Could not find the local IPv4 interface used to reach the router.".into());
    };
    if !bind.ip().is_unspecified() && local.ip() != bind.ip() {
        return Err("The selected listening address is unreachable through this router. Choose a LAN address or 0.0.0.0.".into());
    }
    local.set_port(bind.port());
    Ok((gw, local))
}

fn wan_address(ip: IpAddr, port: u16) -> Result<SocketAddrV4, String> {
    if let IpAddr::V4(ip) = ip {
        let [a, b, _, _] = ip.octets();
        if !ip.is_private()
            && !ip.is_loopback()
            && !ip.is_link_local()
            && !ip.is_documentation()
            && a != 0
            && a < 224
            && !(a == 100 && (64..=127).contains(&b))
            && !(a == 198 && (b == 18 || b == 19))
            && ip.octets()[..3] != [192, 0, 0]
        {
            return Ok(SocketAddrV4::new(ip, port));
        }
    }
    Err("The router has no public IPv4 address for port forwarding. Double NAT or carrier-grade NAT may be in use. Connect using a shared VPN or a reachable global IPv6 address.".into())
}

struct Entry {
    internal: SocketAddrV4,
    description: String,
    enabled: bool,
    seconds: u32,
}

struct Lease {
    router: Gateway<Tokio>,
    internal: SocketAddrV4,
    name: String,
    attempted: [bool; 2],
}

impl Lease {
    async fn maintain(
        &mut self,
        cancelled: &mut oneshot::Receiver<()>,
        updates: &watch::Sender<MappingStatus>,
    ) -> Result<(), String> {
        // The library emits only arguments advertised by the gateway's schema.
        // A router omitting the lease or description cannot grant a rule we
        // can expire and identify safely.
        for (action, fields) in [
            (
                "AddPortMapping",
                &[
                    "NewExternalPort",
                    "NewProtocol",
                    "NewInternalClient",
                    "NewInternalPort",
                    "NewEnabled",
                    "NewPortMappingDescription",
                    "NewLeaseDuration",
                ][..],
            ),
            ("DeletePortMapping", &["NewExternalPort", "NewProtocol"][..]),
        ] {
            if !self
                .router
                .control_schema
                .get(action)
                .is_some_and(|schema| {
                    fields
                        .iter()
                        .all(|name| schema.iter().any(|arg| arg == name))
                })
            {
                return Err("The router cannot provide a verifiable temporary port mapping. Set up TCP and UDP port forwarding manually.".into());
            }
        }
        loop {
            let ip = tokio::select! {
                biased;
                _ = &mut *cancelled => return Ok(()),
                ip = self.router.get_external_ip() => ip.map_err(|_| "The router did not report its external IPv4 address.")?,
            };
            let external = wan_address(ip, self.internal.port())?;
            let mut shortest = LEASE_SECONDS;
            for (i, protocol) in PROTOCOLS.into_iter().enumerate() {
                if let Some(existing) = self.entry(protocol).await?
                    && !(self.attempted[i] && self.owns(&existing))
                {
                    return Err(format!(
                        "The router already has a forwarding rule for {protocol} port {}. Check the existing rule on the router.",
                        self.internal.port()
                    ));
                }
                // If AddPortMapping times out, it may already have succeeded.
                // Release re-reads the tuple and the per-session ownership tag.
                if !matches!(
                    cancelled.try_recv(),
                    Err(oneshot::error::TryRecvError::Empty)
                ) {
                    return Ok(());
                }
                self.attempted[i] = true;
                self.router.add_port(protocol, external.port(), self.internal.into(), LEASE_SECONDS, &self.name).await.map_err(|e| match e {
                    AddPortError::OnlyPermanentLeasesSupported => "The router only supports permanent port mappings. Configure port forwarding manually.".into(),
                    AddPortError::PortInUse => format!("{protocol} port {} is already in use on the router.", external.port()),
                    _ => format!("The router did not confirm the temporary mapping for {protocol} port {}.", external.port()),
                })?;
                let entry = self
                    .entry(protocol)
                    .await?
                    .filter(|e| {
                        self.owns(e) && e.enabled && (1..=LEASE_SECONDS).contains(&e.seconds)
                    })
                    .ok_or_else(|| {
                        format!("The router did not confirm the address and lease duration of the {protocol} mapping.")
                    })?;
                shortest = shortest.min(entry.seconds);
            }
            updates.send_replace(MappingStatus::Active { address: external });
            tokio::select! {
                _ = &mut *cancelled => return Ok(()),
                _ = tokio::time::sleep(Duration::from_secs(shortest.into()) / 2) => {}
            }
        }
    }

    fn owns(&self, entry: &Entry) -> bool {
        entry.internal == self.internal && entry.description == self.name
    }

    async fn release(&self) {
        for (i, protocol) in PROTOCOLS.into_iter().enumerate() {
            if self.attempted[i]
                && let Ok(Some(entry)) = self.entry(protocol).await
                && self.owns(&entry)
                && self
                    .router
                    .remove_port(protocol, self.internal.port())
                    .await
                    .is_err()
            {
                eprintln!(
                    "Zet: the router did not confirm removal of the temporary {protocol} mapping."
                );
            }
        }
    }

    /// igd-next exposes enumeration but not GetSpecificPortMappingEntry.
    /// Query the actual wildcard-remote tuple before every edit. Enumeration
    /// can omit rules and would require walking the entire router table.
    async fn entry(&self, protocol: Protocol) -> Result<Option<Entry>, String> {
        let action = "GetSpecificPortMappingEntry";
        let service = &self.router.service_type;
        let port = self.internal.port();
        let xml = format!(
            r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/"><s:Body><u:{action} xmlns:u="{service}"><NewRemoteHost></NewRemoteHost><NewExternalPort>{port}</NewExternalPort><NewProtocol>{protocol}</NewProtocol></u:{action}></s:Body></s:Envelope>"#
        );
        // Discovery resolves and validates this control URL against the SSDP
        // responder. For the same port it retains only the path and query.
        let url = if self.router.control_url.starts_with('/') {
            format!("http://{}{}", self.router.addr, self.router.control_url)
        } else {
            self.router.control_url.clone()
        };
        let response = Tokio::send_async(&url, &format!("\"{service}#{action}\""), &xml)
            .await
            .map_err(|_| "Could not check the port mapping on the router.")?;
        parse_entry(&response).map_err(str::to_owned)
    }
}

fn parse_entry(xml: &str) -> Result<Option<Entry>, &'static str> {
    const INVALID: &str =
        "Could not verify the port mapping owner and lease duration on the router.";
    let doc = roxmltree::Document::parse_with_options(
        xml,
        roxmltree::ParsingOptions {
            nodes_limit: 512,
            ..Default::default()
        },
    )
    .map_err(|_| INVALID)?;
    let body = doc
        .root_element()
        .children()
        .find(|n| n.is_element() && n.tag_name().name() == "Body")
        .ok_or(INVALID)?;
    let response = body.first_element_child().ok_or(INVALID)?;
    if response.tag_name().name() == "Fault" {
        let mut code = response;
        for tag in ["detail", "UPnPError", "errorCode"] {
            code = code
                .children()
                .find(|n| n.is_element() && n.tag_name().name() == tag)
                .ok_or(INVALID)?;
        }
        if code.text().map(str::trim) == Some("714") {
            return Ok(None);
        }
        return Err(INVALID);
    }
    if response.tag_name().name() != "GetSpecificPortMappingEntryResponse" {
        return Err(INVALID);
    }
    let field = |name| {
        response
            .children()
            .find(|n| n.is_element() && n.tag_name().name() == name)
            .ok_or(INVALID)
    };
    let ip = field("NewInternalClient")?
        .text()
        .ok_or(INVALID)?
        .trim()
        .parse()
        .map_err(|_| INVALID)?;
    let port = field("NewInternalPort")?
        .text()
        .ok_or(INVALID)?
        .trim()
        .parse()
        .map_err(|_| INVALID)?;
    let enabled = matches!(
        field("NewEnabled")?.text().unwrap_or("").trim(),
        "1" | "true" | "yes"
    );
    Ok(Some(Entry {
        internal: SocketAddrV4::new(ip, port),
        description: field("NewPortMappingDescription")?
            .text()
            .unwrap_or("")
            .into(),
        enabled,
        seconds: field("NewLeaseDuration")?
            .text()
            .ok_or(INVALID)?
            .trim()
            .parse()
            .map_err(|_| INVALID)?,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, extract::State, routing::post};
    use std::{
        collections::HashMap,
        sync::{Arc, Mutex},
    };
    use tokio::net::TcpListener;

    const PORT: u16 = 49990;
    const SERVICE: &str = "urn:schemas-upnp-org:service:WANIPConnection:1";

    #[derive(Default)]
    struct Records {
        descriptions: HashMap<String, String>,
        adds: usize,
        refuse_udp: bool,
        reported_seconds: Option<u32>,
    }

    async fn soap(State(state): State<Arc<Mutex<Records>>>, xml: String) -> String {
        let doc = roxmltree::Document::parse(&xml).unwrap();
        let action = doc
            .root_element()
            .first_element_child()
            .unwrap()
            .first_element_child()
            .unwrap();
        let field = |name| {
            action
                .children()
                .find(|n| n.is_element() && n.tag_name().name() == name)
                .and_then(|e| e.text())
        };
        let cmd = action.tag_name().name();
        let mut data = state.lock().unwrap();
        let fault = |code| {
            format!(
                "<s:Fault><detail><UPnPError><errorCode>{code}</errorCode><errorDescription>test</errorDescription></UPnPError></detail></s:Fault>"
            )
        };
        let out = match cmd {
            "GetExternalIPAddress" => "<GetExternalIPAddressResponse><NewExternalIPAddress>8.8.8.8</NewExternalIPAddress></GetExternalIPAddressResponse>".into(),
            "GetSpecificPortMappingEntry" => {
                let proto = field("NewProtocol").unwrap();
                data.descriptions.get(proto).map_or_else(|| fault(714), |description| {
                    let seconds = data.reported_seconds.unwrap_or(LEASE_SECONDS);
                    format!("<GetSpecificPortMappingEntryResponse><NewInternalClient>192.168.1.2</NewInternalClient><NewInternalPort>{PORT}</NewInternalPort><NewEnabled>1</NewEnabled><NewPortMappingDescription>{description}</NewPortMappingDescription><NewLeaseDuration>{seconds}</NewLeaseDuration></GetSpecificPortMappingEntryResponse>")
                })
            }
            "AddPortMapping" => {
                assert_eq!(field("NewLeaseDuration").unwrap().parse::<u32>().unwrap(), LEASE_SECONDS);
                assert_eq!(field("NewInternalClient"), Some("192.168.1.2"));
                let proto = field("NewProtocol").unwrap();
                if proto == "UDP" && data.refuse_udp { fault(718) }
                else {
                    data.adds += 1;
                    data.descriptions.insert(proto.into(),field("NewPortMappingDescription").unwrap().into());
                    "<AddPortMappingResponse/>".into()
                }
            }
            "DeletePortMapping" => {
                data.descriptions.remove(field("NewProtocol").unwrap());
                "<DeletePortMappingResponse/>".into()
            }
            _ => panic!("unexpected action {cmd}"),
        };
        format!(
            r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body>{out}</s:Body></s:Envelope>"#
        )
    }

    // A loopback HTTP service answers SOAP. No SSDP packets are sent.
    async fn fixture(initial: Records) -> (Mapping, Arc<Mutex<Records>>) {
        let records = Arc::new(Mutex::new(initial));
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new()
            .route("/control", post(soap))
            .with_state(records.clone());
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let args = |fields: &str| fields.split_ascii_whitespace().map(String::from).collect();
        let router = Gateway {
            addr,
            root_url: "/".into(),
            control_url: "/control".into(),
            control_schema_url: "/schema".into(),
            provider: Tokio,
            service_type: SERVICE.into(),
            control_schema: HashMap::from([
                (
                    "AddPortMapping".into(),
                    args(
                        "NewRemoteHost NewExternalPort NewProtocol NewInternalPort NewInternalClient NewEnabled NewPortMappingDescription NewLeaseDuration",
                    ),
                ),
                (
                    "DeletePortMapping".into(),
                    args("NewRemoteHost NewExternalPort NewProtocol"),
                ),
            ]),
        };
        let internal = SocketAddrV4::new(Ipv4Addr::new(192, 168, 1, 2), PORT);
        (
            Mapping::with_gateway(std::future::ready(Ok((router, internal)))),
            records,
        )
    }

    async fn established(mapping: &mut Mapping) -> MappingStatus {
        tokio::time::timeout(
            Duration::from_secs(5),
            mapping
                .status
                .wait_for(|s| !matches!(s, MappingStatus::Searching)),
        )
        .await
        .unwrap()
        .unwrap()
        .clone()
    }

    #[tokio::test]
    async fn starts_only_for_a_bound_network_facing_ipv4_port() {
        for endpoint in ["127.0.0.1:47990", "[::]:47990", "[::1]:47990", "0.0.0.0:0"] {
            assert!(Mapping::start(endpoint.parse().unwrap()).is_none());
        }
        // Cancel before polling discovery. This test does not contact a router.
        let mapping = Mapping::start("0.0.0.0:47990".parse().unwrap()).unwrap();
        assert!(matches!(mapping.status(), MappingStatus::Searching));
        mapping.stop().await;
    }

    #[tokio::test]
    async fn checked_pair_and_release_avoid_replaced_or_foreign_rules() {
        let (mut mapping, records) = fixture(Records::default()).await;
        assert!(
            matches!(established(&mut mapping).await, MappingStatus::Active{address} if address.port() == PORT && *address.ip()==Ipv4Addr::new(8,8,8,8))
        );
        records
            .lock()
            .unwrap()
            .descriptions
            .insert("UDP".into(), "manual replacement".into());
        mapping.stop().await;
        let records = records.lock().unwrap();
        assert_eq!(records.adds, 2);
        assert_eq!(
            records.descriptions,
            HashMap::from([("UDP".into(), "manual replacement".into())])
        );
    }

    #[tokio::test]
    async fn actual_lease_is_renewed_and_dropping_session_releases_both_rules() {
        let (mut mapping, records) = fixture(Records {
            reported_seconds: Some(2),
            ..Default::default()
        })
        .await;
        assert!(matches!(
            established(&mut mapping).await,
            MappingStatus::Active { .. }
        ));
        let mut status = mapping.status.clone();
        status.borrow_and_update();
        tokio::time::timeout(Duration::from_secs(5), status.changed())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(records.lock().unwrap().adds, 4);
        drop(mapping);
        tokio::time::timeout(Duration::from_secs(5), async {
            while status.changed().await.is_ok() {}
        })
        .await
        .unwrap();
        assert!(records.lock().unwrap().descriptions.is_empty());
    }

    #[tokio::test]
    async fn partial_and_unbounded_leases_roll_back_and_manual_rules_survive() {
        let (mut rejected, table) = fixture(Records {
            refuse_udp: true,
            ..Default::default()
        })
        .await;
        assert!(matches!(
            established(&mut rejected).await,
            MappingStatus::Failed { .. }
        ));
        assert!(table.lock().unwrap().descriptions.is_empty());
        assert_eq!(table.lock().unwrap().adds, 1);
        let (mut permanent, table) = fixture(Records {
            reported_seconds: Some(0),
            ..Default::default()
        })
        .await;
        assert!(matches!(
            established(&mut permanent).await,
            MappingStatus::Failed { .. }
        ));
        assert!(table.lock().unwrap().descriptions.is_empty());
        let initial = HashMap::from([("TCP".into(), "another service".into())]);
        let (mut busy, table) = fixture(Records {
            descriptions: initial.clone(),
            ..Default::default()
        })
        .await;
        assert!(matches!(
            established(&mut busy).await,
            MappingStatus::Failed { .. }
        ));
        assert_eq!(table.lock().unwrap().adds, 0);
        assert_eq!(table.lock().unwrap().descriptions, initial);
    }

    #[test]
    fn upstream_nat_and_unknown_soap_faults_fail_closed() {
        assert!(parse_entry("<Envelope><Body><Fault><unrelated><errorCode>714</errorCode></unrelated></Fault></Body></Envelope>").is_err());
        for ip in [
            "0.0.0.0",
            "127.0.0.1",
            "10.0.0.3",
            "172.22.1.5",
            "192.168.1.1",
            "100.64.7.2",
            "169.254.1.1",
            "255.255.255.255",
        ] {
            assert!(wan_address(ip.parse().unwrap(), PORT).is_err());
        }
        assert!(
            parse_entry(
                "<Envelope><Body><Fault><errorCode>402</errorCode></Fault></Body></Envelope>"
            )
            .is_err()
        );
    }
}
