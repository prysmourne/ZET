//! Z1 is a frame-oriented video experiment. Only the single-process synthetic QA
//! fixture creates endpoints. ICE, owner approval, control and audio stay in place.
//! No external addressing, key exchange or Internet congestion policy is implied.
use super::{MAX_AU, Output, REORDER, Unit, VideoCodec};
use crate::{capture::Frame, direct_media::bind_udp};
use ring::aead::{AES_128_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    io,
    net::{Ipv4Addr, SocketAddr},
    sync::{Arc, Mutex, OnceLock, atomic::Ordering},
    time::{Duration, Instant},
};
use tokio::net::UdpSocket;

// Network byte order. "Z1" | frame u32 | part u16 | timestamp90k u32 | bytes u32.
// The full frame length in every authenticated header determines even a lost tail.
const MTU: usize = 1200;
const HEADER: usize = 16;
const TAG: usize = 16;
const PAYLOAD: usize = MTU - HEADER - TAG;
const _: () = assert!(MAX_AU.div_ceil(PAYLOAD) <= u16::MAX as usize);

struct Endpoint {
    socket: UdpSocket,
    key: LessSafeKey,
}

pub(crate) struct Sender {
    endpoint: Arc<Endpoint>,
    origin: Option<Instant>,
    id: u32,
}
pub(crate) struct Reader(Endpoint);

async fn pair() -> io::Result<(Sender, Reader)> {
    let local = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
    let tx = bind_udp(local)?;
    let rx = bind_udp(local)?;
    tx.connect(rx.local_addr()?).await?;
    rx.connect(tx.local_addr()?).await?;
    let mut secret = [0; 16];
    getrandom::fill(&mut secret).map_err(|_| io::Error::other("Missing Z1 session entropy"))?;
    let key = LessSafeKey::new(UnboundKey::new(&AES_128_GCM, &secret).unwrap());
    let sender = Sender {
        endpoint: Arc::new(Endpoint {
            socket: tx,
            key: key.clone(),
        }),
        origin: None,
        id: 0,
    };
    Ok((sender, Reader(Endpoint { socket: rx, key })))
}

// A fresh key is used for each socket pair, in one direction only. Frame IDs
// never wrap and the sender seals each part just once, even across WouldBlock.
fn nonce(header: &[u8]) -> Nonce {
    let mut nonce = [0; 12];
    nonce[..6].copy_from_slice(&header[2..8]);
    Nonce::assume_unique_for_key(nonce)
}

fn seal(
    key: &LessSafeKey,
    id: u32,
    stamp: u32,
    size: usize,
    part: u16,
    payload: &[u8],
    packet: &mut [u8; MTU],
) -> Result<usize, String> {
    let (header, body) = packet.split_at_mut(HEADER);
    header[..2].copy_from_slice(b"Z1");
    header[2..6].copy_from_slice(&id.to_be_bytes());
    header[6..8].copy_from_slice(&part.to_be_bytes());
    header[8..12].copy_from_slice(&stamp.to_be_bytes());
    header[12..].copy_from_slice(&(size as u32).to_be_bytes());
    let (ciphertext, tail) = body.split_at_mut(payload.len());
    ciphertext.copy_from_slice(payload);
    let tag = key
        .seal_in_place_separate_tag(nonce(header), Aad::from(header as &[u8]), ciphertext)
        .map_err(|_| "Z1 encryption failed")?;
    tail[..TAG].copy_from_slice(tag.as_ref());
    Ok(HEADER + payload.len() + TAG)
}

impl Sender {
    pub(crate) fn frame(
        &mut self,
        frame: Frame,
    ) -> Result<impl Future<Output = Result<u64, String>> + Send + use<>, String> {
        let size = frame.annex_b.len();
        if !(1..=MAX_AU).contains(&size) {
            return Err("Invalid Z1 frame length".into());
        }
        let start = *self.origin.get_or_insert(frame.captured_at);
        let stamp = (frame
            .captured_at
            .saturating_duration_since(start)
            .as_nanos()
            * 90_000
            / 1_000_000_000) as u32;
        self.id = self.id.checked_add(1).ok_or("Z1 session exhausted")?;
        let id = self.id;
        let endpoint = self.endpoint.clone();
        encoded(stamp, frame.encoded_at);
        Ok(async move {
            let mut packet = [0; MTU];
            for (part, bytes) in frame.annex_b.chunks(PAYLOAD).enumerate() {
                let n = seal(
                    &endpoint.key,
                    id,
                    stamp,
                    size,
                    part as u16,
                    bytes,
                    &mut packet,
                )?;
                let written = endpoint
                    .socket
                    .send(&packet[..n])
                    .await
                    .map_err(|e| e.to_string())?;
                if written != n {
                    return Err("Short Z1 datagram".into());
                }
            }
            Ok(size.div_ceil(PAYLOAD) as u64)
        })
    }
}

#[derive(Default)]
struct Assembly {
    id: u32,
    stamp: u32,
    first: Option<Instant>,
    seen: Vec<bool>,
    missing: usize,
    bytes: Vec<u8>,
    unit: Unit,
}

impl Assembly {
    fn expire(&mut self, out: &mut impl Output) {
        if self.first.take().is_some() {
            out.loss(self.missing as u16);
            self.unit.synced = false;
            out.recover();
        }
    }

    fn push(
        &mut self,
        key: &LessSafeKey,
        packet: &mut [u8],
        now: Instant,
        out: &mut impl Output,
    ) -> usize {
        if self.first.is_some_and(|first| now >= first + REORDER) {
            self.expire(out);
        }
        if !(HEADER + TAG + 1..=MTU).contains(&packet.len()) || &packet[..2] != b"Z1" {
            return 0;
        }
        let (header, body) = packet.split_at_mut(HEADER);
        let id = u32::from_be_bytes(header[2..6].try_into().unwrap());
        let part = u16::from_be_bytes(header[6..8].try_into().unwrap()) as usize;
        let stamp = u32::from_be_bytes(header[8..12].try_into().unwrap());
        let size = u32::from_be_bytes(header[12..16].try_into().unwrap()) as usize;
        let offset = part * PAYLOAD;
        if id < self.id
            || (id == self.id
                && (self.first.is_none()
                    || self.stamp != stamp
                    || self.bytes.len() != size
                    || self.seen.get(part) != Some(&false)))
            || size > MAX_AU
            || offset >= size
            || body.len() != TAG + (size - offset).min(PAYLOAD)
        {
            return 0;
        }
        let Ok(payload) = key.open_in_place(nonce(header), Aad::from(header as &[u8]), body) else {
            return 0;
        };
        if id != self.id {
            // Newer frames supersede incomplete pictures. Never forward a delta
            // from a broken reference chain, even if a whole frame disappeared.
            self.expire(out);
            if id - self.id > 1 {
                self.unit.synced = false;
                out.recover();
            }
            self.id = id;
            self.stamp = stamp;
            self.first = Some(now);
            self.missing = size.div_ceil(PAYLOAD);
            self.seen.clear();
            self.seen.resize(self.missing, false);
            self.bytes.resize(size, 0);
        }
        self.bytes[offset..offset + payload.len()].copy_from_slice(payload);
        self.seen[part] = true;
        self.missing -= 1;
        if self.missing == 0 {
            self.complete(out);
        }
        payload.len()
    }

    fn complete(&mut self, out: &mut impl Output) {
        let first = self.first.take().unwrap();
        self.unit.bytes.clear();
        self.unit.picture = None;
        // capture/macos.rs writes exactly four bytes for every Annex B start code.
        // Reuse the production NAL validation and random-access rules.
        let mut starts = memchr::memmem::find_iter(&self.bytes, &[0, 0, 0, 1]);
        let mut start = 4;
        let valid = starts.next() == Some(0)
            && starts.chain([self.bytes.len()]).all(|end| {
                let nal = &self.bytes[start..end];
                start = end + 4;
                self.unit.nal(nal)
            });
        if valid {
            self.unit.emit(self.stamp, first.elapsed(), out);
        } else {
            self.unit.synced = false;
            out.recover();
        }
    }
}

impl Reader {
    pub(in crate::rtc) async fn run(
        self,
        codec: VideoCodec,
        out: &mut super::super::Video,
    ) -> io::Result<()> {
        let mut assembly = Assembly::default();
        assembly.unit.codec = codec;
        let mut packet = [0; MTU + 1];
        while !out.0.ended.load(Ordering::Acquire) {
            let receive = self.0.socket.recv(&mut packet);
            let length = if let Some(first) = assembly.first {
                let deadline = first + REORDER;
                match tokio::time::timeout_at(deadline.into(), receive).await {
                    Ok(n) => n?,
                    Err(_) => {
                        assembly.expire(out);
                        continue;
                    }
                }
            } else {
                receive.await?
            };
            let now = Instant::now();
            let accepted = assembly.push(&self.0.key, &mut packet[..length], now, out);
            if accepted != 0 {
                out.0.stats.lock().unwrap().received_bytes += accepted as u64;
            }
        }
        Ok(())
    }
}

// Both endpoints of the approved synthetic fixture run in this process. A
// one-shot handoff keeps the key out of signaling and makes the clocks comparable.
struct Trial {
    udp: bool,
    sender: Option<Sender>,
    reader: Option<Reader>,
    start: Option<Instant>,
    pending: HashMap<u32, Instant>,
    samples: Vec<f64>,
}

static TRIAL: OnceLock<Mutex<Trial>> = OnceLock::new();

pub(crate) async fn setup(udp: bool) -> Result<(), String> {
    let (sender, reader) = if udp {
        let (sender, reader) = pair().await.map_err(|e| e.to_string())?;
        (Some(sender), Some(reader))
    } else {
        (None, None)
    };
    TRIAL
        .set(Mutex::new(Trial {
            udp,
            sender,
            reader,
            start: None,
            pending: HashMap::new(),
            samples: Vec::new(),
        }))
        .map_err(|_| "Only one QA trial per process is supported".into())
}

pub(crate) fn take_sender() -> Option<Sender> {
    TRIAL.get()?.lock().unwrap().sender.take()
}

pub(crate) fn take_reader() -> Option<Reader> {
    TRIAL.get()?.lock().unwrap().reader.take()
}

pub(crate) fn encoded(stamp: u32, at: Option<Instant>) {
    if let (Some(trial), Some(at)) = (TRIAL.get(), at) {
        let mut trial = trial.lock().unwrap();
        let start = *trial.start.get_or_insert(at);
        if at.saturating_duration_since(start) >= Duration::from_secs(4) {
            trial.pending.insert(stamp, at);
        }
    }
}

pub(crate) fn assembled(stamp: u32) {
    if let Some(trial) = TRIAL.get() {
        let now = Instant::now();
        let mut trial = trial.lock().unwrap();
        if let Some(at) = trial.pending.remove(&stamp) {
            trial
                .samples
                .push(now.duration_since(at).as_secs_f64() * 1000.);
        }
    }
}

pub(crate) fn report() -> Result<Value, String> {
    let mut trial = TRIAL.get().unwrap().lock().unwrap();
    if trial.sender.is_some() || trial.reader.is_some() || trial.samples.is_empty() {
        return Err("Missing synthetic transport measurements".into());
    }
    trial.samples.sort_unstable_by(f64::total_cmp);
    let n = trial.samples.len();
    let percentile = |p: usize| trial.samples[(n * p).div_ceil(100) - 1];
    Ok(json!({
        "path": if trial.udp {"Z1"} else {"WebRTC"},
        "frames": n,
        "unmatchedAtShutdown": trial.pending.len(),
        "encodedToAssembledMs": {
            "p50": percentile(50),
            "p95": percentile(95),
            "p99": percentile(99),
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::super::tests::Frames;
    use super::*;

    fn packets(key: &LessSafeKey, id: u32, bytes: &[u8]) -> Vec<Vec<u8>> {
        bytes
            .chunks(PAYLOAD)
            .enumerate()
            .map(|(part, data)| {
                let mut raw = [0; MTU];
                let n = seal(key, id, id * 1500, bytes.len(), part as u16, data, &mut raw).unwrap();
                raw[..n].to_vec()
            })
            .collect()
    }

    fn key() -> LessSafeKey {
        let mut bytes = [0; 16];
        getrandom::fill(&mut bytes).unwrap();
        LessSafeKey::new(UnboundKey::new(&AES_128_GCM, &bytes).unwrap())
    }

    const IDR: &[u8] = &[0, 0, 0, 1, 0x65, 12];
    const DELTA: &[u8] = &[0, 0, 0, 1, 0x41, 12];

    #[test]
    fn reorder_duplicates_and_authentication() {
        let key = key();
        let now = Instant::now();
        let mut out = Frames::default();
        let mut assembly = Assembly::default();
        let mut bytes = IDR.to_vec();
        bytes.resize(PAYLOAD * 2 + 1, 42);
        let mut parts = packets(&key, 1, &bytes);
        for at in [5, 10, HEADER, MTU - 1] {
            let mut corrupt = parts[0].clone();
            corrupt[at] ^= 2;
            assert_eq!(assembly.push(&key, &mut corrupt, now, &mut out), 0);
        }
        assert!(assembly.first.is_none());
        assembly.push(&key, &mut parts[2], now, &mut out);
        let mut duplicate = parts[1].clone();
        assembly.push(&key, &mut parts[1], now, &mut out);
        assert_eq!(assembly.push(&key, &mut duplicate, now, &mut out), 0);
        assert!(out.frames.is_empty());
        assembly.push(&key, &mut parts[0], now, &mut out);
        let size = (bytes.len() - 4) as u32;
        bytes[..4].copy_from_slice(&size.to_be_bytes());
        assert_eq!(out.frames, [bytes]);
        assert_eq!(assembly.push(&key, &mut duplicate, now, &mut out), 0);
        assert_eq!(out.repairs, 0);
    }

    #[test]
    fn late_tail_and_whole_missing_frame_require_resync() {
        let key = key();
        let now = Instant::now();
        let mut out = Frames::default();
        let mut assembly = Assembly::default();
        assembly.push(&key, &mut packets(&key, 1, IDR)[0], now, &mut out);
        let mut bytes = DELTA.to_vec();
        bytes.resize(PAYLOAD + 1, 42);
        let mut parts = packets(&key, 2, &bytes);
        assembly.push(&key, &mut parts[0], now, &mut out);
        let late = now + REORDER;
        assembly.push(&key, &mut parts[1], late, &mut out);
        assert_eq!(out.lost, 1);
        for (id, payload) in [(3, DELTA), (4, IDR), (6, DELTA), (7, IDR)] {
            assembly.push(&key, &mut packets(&key, id, payload)[0], late, &mut out);
        }
        assert_eq!(out.frames.len(), 3);
        assert!(out.repairs > 0);
    }

    #[tokio::test]
    async fn encrypted_hevc_over_connected_loopback() {
        let (mut tx, rx) = pair().await.unwrap();
        assert!(tx.endpoint.socket.peer_addr().unwrap().ip().is_loopback());
        assert!(rx.0.socket.peer_addr().unwrap().ip().is_loopback());
        let mut out = Frames::default();
        let mut assembly = Assembly::default();
        assembly.unit.codec = VideoCodec::H265;
        let mut annex_b = vec![0, 0, 0, 1, 64, 1, 42, 0, 0, 0, 1, 38, 1, 10];
        annex_b.resize(PAYLOAD * 2, 12);
        let mut want = annex_b.clone();
        want[..4].copy_from_slice(&3u32.to_be_bytes());
        want[7..11].copy_from_slice(&((annex_b.len() - 11) as u32).to_be_bytes());
        let n = tx
            .frame(Frame {
                end_of_picture: true,
                annex_b,
                captured_at: Instant::now(),
                encoded_at: None,
            })
            .unwrap()
            .await
            .unwrap();
        assert_eq!(n, 2);
        let mut packet = [0; MTU + 1];
        for _ in 0..n {
            let bytes = tokio::time::timeout(Duration::from_secs(2), rx.0.socket.recv(&mut packet))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(bytes, MTU);
            assembly.push(&rx.0.key, &mut packet[..bytes], Instant::now(), &mut out);
        }
        assert_eq!(out.frames, [want]);
    }
}
