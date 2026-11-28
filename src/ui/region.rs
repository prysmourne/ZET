//! Only an authenticated request's observed, public peer address is sent to the GeoIP service.
use super::{Job, finished};
use eframe::egui;
use serde::Deserialize;
use std::{
    collections::HashMap,
    net::IpAddr,
    time::{Duration, Instant},
};

fn network_label(ip: IpAddr) -> Option<&'static str> {
    match ip.to_canonical() {
        ip if ip.is_loopback() => Some("This device"),
        IpAddr::V4(v) => {
            let [a, b, c, _] = v.octets();
            if v.is_private() || v.is_link_local() || a == 100 && (64..128).contains(&b) {
                return Some("Private network");
            }
            (a == 0
                || a >= 224
                || v.is_documentation()
                || (a, b, c) == (192, 0, 0)
                || (a, b, c) == (192, 88, 99)
                || a == 198 && (18..=19).contains(&b))
            .then_some("Region unavailable")
        }
        IpAddr::V6(v) => {
            let s = v.segments();
            if v.is_unique_local() || v.is_unicast_link_local() {
                return Some("Private network");
            }
            (s[0] & 0xe000 != 0x2000
                || s[0] == 0x2001 && (s[1] == 0xdb8 || s[1] < 0x200)
                || s[0] == 0x3fff && s[1] & 0xf000 == 0)
                .then_some("Region unavailable")
        }
    }
}
#[derive(Deserialize)]
struct Reply {
    ip: IpAddr,
    region: Option<String>,
    city: Option<String>,
    country: Option<String>,
}
impl Reply {
    fn label(self, expected: IpAddr) -> Option<String> {
        if self.ip.to_canonical() != expected.to_canonical() {
            return None;
        }
        let clean = |s: Option<String>| {
            s.map(|s| s.trim().to_owned()).filter(|s| {
                !s.is_empty() && s.chars().count() <= 120 && !s.chars().any(char::is_control)
            })
        };
        match (clean(self.region), clean(self.city)) {
            (Some(r), Some(c)) if r != c => Some(format!("{r}, {c}")),
            (Some(r), _) | (_, Some(r)) => Some(r),
            _ => clean(self.country),
        }
    }
}
struct Lookup {
    label: String,
    rate_limited: bool,
}
async fn lookup(http: reqwest::Client, ip: IpAddr) -> Result<Lookup, String> {
    let mut res = http
        .get("https://api.ipapi.is/")
        .query(&[("q", ip.to_string())])
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if res.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
        return Ok(Lookup {
            label: "Region unavailable".into(),
            rate_limited: true,
        });
    }
    res.error_for_status_ref().map_err(|e| e.to_string())?;
    let mut bytes = Vec::new();
    while let Some(chunk) = res.chunk().await.map_err(|e| e.to_string())? {
        if bytes.len() + chunk.len() > 32768 {
            return Err("Oversized geolocation response".into());
        }
        bytes.extend_from_slice(&chunk);
    }
    let reply: Reply = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    Ok(Lookup {
        label: reply
            .label(ip)
            .unwrap_or_else(|| "Region unavailable".into()),
        rate_limited: false,
    })
}
#[derive(Default)]
pub(super) struct Regions {
    http: Option<reqwest::Client>,
    pending: HashMap<IpAddr, Option<Job<Lookup>>>,
    cache: HashMap<IpAddr, (Instant, String)>,
    pause_until: Option<Instant>,
}
impl Regions {
    pub fn label(&mut self, ctx: &egui::Context, peer: IpAddr, enabled: bool) -> String {
        let ip = peer.to_canonical();
        if let Some(label) = network_label(ip) {
            return label.into();
        }
        if !enabled {
            return "Lookup off".into();
        }
        let now = Instant::now();
        if let Some(job) = self.pending.get_mut(&ip)
            && let Some(result) = finished(job)
        {
            self.pending.remove(&ip);
            let ttl = if result.is_ok() { 86400 } else { 600 };
            let label = result
                .map(|v| {
                    if v.rate_limited {
                        self.pause_until = Some(now + Duration::from_secs(86400));
                    }
                    v.label
                })
                .unwrap_or_else(|_| "Region unavailable".to_owned());
            self.cache.retain(|_, (expiry, _)| *expiry > now);
            if self.cache.len() >= 256
                && let Some(old) = self.cache.iter().min_by_key(|(_, v)| v.0).map(|(k, _)| *k)
            {
                self.cache.remove(&old);
            }
            self.cache
                .insert(ip, (now + Duration::from_secs(ttl), label));
        }
        if let Some((expiry, s)) = self.cache.get(&ip)
            && *expiry > now
        {
            return s.clone();
        }
        if self.pause_until.is_some_and(|t| t > now) {
            return "Region unavailable".into();
        }
        if self.pending.len() < 3 && !self.pending.contains_key(&ip) {
            if self.http.is_none() {
                self.http = reqwest::Client::builder()
                    .https_only(true)
                    .redirect(reqwest::redirect::Policy::none())
                    .timeout(Duration::from_secs(4))
                    .build()
                    .ok();
            }
            let Some(http) = self.http.clone() else {
                return "Region unavailable".into();
            };
            self.pending
                .insert(ip, Some(Job::start(ctx, lookup(http, ip))));
        }
        "Locating…".into()
    }
    pub fn retain_pending(&mut self, requests: &[crate::direct::Request]) {
        self.pending
            .retain(|ip, _| requests.iter().any(|r| r.ip.to_canonical() == *ip));
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_public_peers_go_to_geoip() {
        for ip in [
            "127.0.0.1",
            "::1",
            "::ffff:192.168.1.1",
            "100.64.0.5",
            "169.254.2.1",
            "10.0.0.1",
            "2001:db8::1",
            "198.51.100.12",
            "fd00::2",
            "fe80::2",
        ] {
            assert!(network_label(ip.parse().unwrap()).is_some(), "{ip}");
        }
        for ip in ["1.1.1.1", "2606:4700:4700::1111"] {
            assert!(network_label(ip.parse().unwrap()).is_none());
        }
    }
    #[tokio::test]
    #[ignore = "uses the live HTTPS service for a public DNS resolver"]
    async fn live_city_lookup() {
        let http = reqwest::Client::builder()
            .https_only(true)
            .timeout(Duration::from_secs(6))
            .build()
            .unwrap();
        let result = lookup(http, "8.8.8.8".parse().unwrap()).await.unwrap();
        assert!(!result.rate_limited && result.label != "Region unavailable");
    }

    #[test]
    fn location_matches_the_observed_address() {
        let ip = "1.1.1.1".parse().unwrap();
        let reply = || {
            serde_json::from_str::<Reply>(
                r#"{"ip":"1.1.1.1","region":"Samara Oblast","city":"Syzran","country":"Russia"}"#,
            )
            .unwrap()
        };
        assert_eq!(reply().label(ip).as_deref(), Some("Samara Oblast, Syzran"));
        assert!(reply().label("8.8.8.8".parse().unwrap()).is_none());
    }
}
