//! A thumbnail is requested only from a saved, authenticated host. Each host
//! provider belongs to one local hosting run, including all its media sessions.
use crate::{address_book::Computer, capture::Source, direct};
use eframe::egui::{ColorImage, Context, TextureHandle, TextureOptions};
use image::{
    ColorType, ImageDecoder, ImageEncoder, Limits, RgbImage,
    codecs::png::{PngDecoder, PngEncoder},
};
use std::{
    collections::HashMap,
    io::Cursor,
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicU16, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    sync::{Mutex, oneshot},
    task::JoinHandle,
};
use uuid::Uuid;

pub(crate) const WIDTH: u32 = 256;
pub(crate) const HEIGHT: u32 = 144;
const MAX_PNG: usize = 128 * 1024;
pub(crate) const DEFAULT_MINUTES: u16 = 5;
pub(crate) const LEGACY_REFRESH: Duration = Duration::from_secs(DEFAULT_MINUTES as u64 * 60);
const OFFLINE_RETRY: Duration = Duration::from_secs(30);
const PARALLEL_FETCHES: usize = 4;

/// Preserve the source aspect ratio, including a portrait window on a landscape card.
pub(crate) fn fit(w: u32, h: u32) -> Option<(u32, u32)> {
    if w == 0 || h == 0 {
        return None;
    }
    let (w, h) = (u64::from(w), u64::from(h));
    let (mw, mh) = (u64::from(WIDTH), u64::from(HEIGHT));
    let (n, d) = if w <= mw && h <= mh {
        (1, 1)
    } else if w * mh >= h * mw {
        (mw, w)
    } else {
        (mh, h)
    };
    Some(((w * n / d).max(1) as u32, (h * n / d).max(1) as u32))
}

fn encode(image: &RgbImage) -> Option<Vec<u8>> {
    let (w, h) = image.dimensions();
    let mut png = Vec::new();
    PngEncoder::new(&mut png)
        .write_image(image.as_raw(), w, h, ColorType::Rgb8.into())
        .ok()?;
    (png.len() <= MAX_PNG).then_some(png)
}

fn decode(png: Vec<u8>) -> Option<ColorImage> {
    if png.len() > MAX_PNG {
        return None;
    }
    let mut limits = Limits::default();
    limits.max_image_width = Some(WIDTH);
    limits.max_image_height = Some(HEIGHT);
    limits.max_alloc = Some(2 * 1024 * 1024);
    let decoder = PngDecoder::with_limits(Cursor::new(png), limits).ok()?;
    if decoder.color_type() != ColorType::Rgb8 {
        return None;
    }
    let (w, h) = decoder.dimensions();
    let mut rgb = vec![0; decoder.total_bytes() as usize];
    decoder.read_image(&mut rgb).ok()?;
    Some(ColorImage::from_rgb([w as usize, h as usize], &rgb))
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Thumbnail<T> {
    Full(T),
    Unchanged,
    Unavailable,
}

/// Only a successful, authenticated exchange can report the state of an image.
#[derive(Debug)]
pub(crate) struct Preview<T> {
    pub refresh_after: Duration,
    pub image: Thumbnail<T>,
}

impl<T> Preview<T> {
    pub(crate) fn empty(refresh_after: Duration) -> Self {
        Self {
            refresh_after,
            image: Thumbnail::Unavailable,
        }
    }
}

type Capture = Arc<dyn Fn() -> Option<Vec<u8>> + Send + Sync>;

pub(crate) struct SourcePreview {
    capture: Option<Capture>,
    minutes: AtomicU16,
    cached: Arc<Mutex<Option<Cached>>>,
}

struct Cached {
    at: Instant,
    png: Option<Arc<[u8]>>,
    deliveries: HashMap<Uuid, Delivery>,
}

#[derive(Default)]
struct Delivery {
    attempts: u8,
    failed: bool,
}

impl Cached {
    fn new(png: Option<Arc<[u8]>>) -> Self {
        Self {
            at: Instant::now(),
            png,
            deliveries: HashMap::new(),
        }
    }
}

impl SourcePreview {
    pub(crate) fn new(source: Option<Source>, minutes: u16) -> Self {
        let capture = source.map(|source| -> Capture {
            Arc::new(move || crate::capture::thumbnail(&source).and_then(|image| encode(&image)))
        });
        Self::with_capture(capture, minutes)
    }

    fn with_capture(capture: Option<Capture>, minutes: u16) -> Self {
        Self {
            capture,
            minutes: AtomicU16::new(minutes),
            cached: Arc::default(),
        }
    }

    pub(crate) fn set_interval(&self, minutes: u16) {
        self.minutes.store(minutes, Ordering::Relaxed);
    }

    pub(crate) fn interval(&self) -> Duration {
        Duration::from_secs(u64::from(self.minutes.load(Ordering::Relaxed)) * 60)
    }

    pub(crate) async fn image(&self, device: Uuid, resend: bool) -> Preview<Arc<[u8]>> {
        let mut cache = self.cached.clone().lock_owned().await;
        let interval = self.interval();
        if cache
            .as_ref()
            .is_none_or(|frame| frame.at.elapsed() >= interval)
        {
            // Reserve even failures and disabled previews. A detached capture still
            // owns this cache if its requesting connection or listener disappears.
            *cache = Some(Cached::new(None));
            if let Some(read) = self.capture.clone() {
                cache = match tokio::task::spawn_blocking(move || {
                    *cache = Some(Cached::new(read().map(Arc::from)));
                    cache
                })
                .await
                {
                    Ok(cache) => cache,
                    Err(_) => self.cached.clone().lock_owned().await,
                };
            }
        }
        let frame = cache.as_mut().expect("reserved preview generation");
        let image = match &frame.png {
            Some(png) => {
                // Reserve before I/O, even if the write later fails. A client
                // without a local copy can recover once per capture generation.
                let delivery = frame.deliveries.entry(device).or_default();
                if delivery.attempts == 0 || (delivery.attempts == 1 && (resend || delivery.failed))
                {
                    delivery.attempts += 1;
                    Thumbnail::Full(png.clone())
                } else {
                    Thumbnail::Unchanged
                }
            }
            None => Thumbnail::Unavailable,
        };
        Preview {
            refresh_after: self.interval().saturating_sub(frame.at.elapsed()),
            image,
        }
    }

    pub(crate) async fn failed_delivery(&self, device: Uuid, png: &Arc<[u8]>) {
        let mut cache = self.cached.lock().await;
        if let Some(frame) = cache.as_mut()
            && frame
                .png
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, png))
            && let Some(delivery) = frame.deliveries.get_mut(&device)
        {
            delivery.failed = true;
        }
    }
}

struct Received {
    due: Instant,
    online: bool,
    image: Thumbnail<ColorImage>,
}

impl Received {
    fn offline() -> Self {
        Self {
            due: Instant::now() + OFFLINE_RETRY,
            online: false,
            image: Thumbnail::Unavailable,
        }
    }
}

struct Fetch {
    task: JoinHandle<()>,
    result: oneshot::Receiver<Received>,
}

impl Fetch {
    fn new(ctx: Context, address: SocketAddr, credential: String, has_image: bool) -> Self {
        let (tx, result) = oneshot::channel();
        let task = tokio::spawn(async move {
            let value = match direct::preview(address, &credential, has_image).await {
                Ok(reply) => {
                    // The deadline is relative to receipt, even when the gallery is
                    // hidden and does not consume this result until much later.
                    let due = Instant::now() + reply.refresh_after;
                    let image = match reply.image {
                        Thumbnail::Full(png) => tokio::task::spawn_blocking(move || decode(png))
                            .await
                            .ok()
                            .flatten()
                            .map_or(Thumbnail::Unavailable, Thumbnail::Full),
                        Thumbnail::Unchanged => Thumbnail::Unchanged,
                        Thumbnail::Unavailable => Thumbnail::Unavailable,
                    };
                    Received {
                        due,
                        online: true,
                        image,
                    }
                }
                _ => Received::offline(),
            };
            if tx.send(value).is_ok() {
                ctx.request_repaint();
            }
        });
        Self { task, result }
    }
}

impl Drop for Fetch {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[derive(Default)]
struct Card {
    credential: String,
    due: Option<Instant>,
    online: Option<bool>,
    texture: Option<TextureHandle>,
    fetch: Option<Fetch>,
}

#[derive(Default)]
pub(crate) struct Gallery {
    cards: HashMap<SocketAddr, Card>,
}

impl Gallery {
    pub(crate) fn texture(&self, address: SocketAddr) -> Option<&TextureHandle> {
        self.cards.get(&address)?.texture.as_ref()
    }

    pub(crate) fn online(&self, address: SocketAddr) -> Option<bool> {
        self.cards.get(&address)?.online
    }

    pub(crate) fn set_computers(&mut self, computers: &[Computer]) {
        // Forgetting or re-pairing a PC also cancels its fetch and drops its pixels.
        let mut previous = std::mem::take(&mut self.cards);
        self.cards = computers
            .iter()
            .filter_map(|pc| {
                let credential = pc.credential.as_ref()?;
                let card = previous
                    .remove(&pc.address)
                    .filter(|card| card.credential == *credential)
                    .unwrap_or_else(|| Card {
                        credential: credential.clone(),
                        ..Default::default()
                    });
                Some((pc.address, card))
            })
            .collect();
    }

    pub(crate) fn update(&mut self, ctx: &Context, in_use: impl Fn(&str) -> bool) {
        let mut running = 0;
        for (addr, card) in &mut self.cards {
            let Some(fetch) = &mut card.fetch else {
                continue;
            };
            let reply = match fetch.result.try_recv() {
                Ok(result) => result,
                Err(oneshot::error::TryRecvError::Empty) => {
                    running += 1;
                    continue;
                }
                Err(oneshot::error::TryRecvError::Closed) => Received::offline(),
            };
            card.fetch = None;
            card.online = Some(reply.online);
            card.due = Some(reply.due);
            match (&mut card.texture, reply.image) {
                (Some(texture), Thumbnail::Full(image)) => {
                    texture.set(image, TextureOptions::LINEAR)
                }
                (_, Thumbnail::Full(image)) => {
                    card.texture = Some(ctx.load_texture(
                        format!("PC preview {addr}"),
                        image,
                        TextureOptions::LINEAR,
                    ))
                }
                (_, Thumbnail::Unavailable) => card.texture = None,
                (_, Thumbnail::Unchanged) => {}
            }
        }
        // Each paired host owns its deadline. Prioritize unchecked cards, then the
        // earliest deadline. A live session already captures the screen. Its
        // completion wakes the gallery to resume previews at the original deadline.
        for _ in running..PARALLEL_FETCHES {
            let Some((&addr, card)) = self
                .cards
                .iter_mut()
                .filter(|(_, card)| card.fetch.is_none() && !in_use(&card.credential))
                .min_by_key(|(_, card)| card.due)
            else {
                break;
            };
            if let Some(due) = card.due {
                let remaining = due.saturating_duration_since(Instant::now());
                if !remaining.is_zero() {
                    ctx.request_repaint_after(remaining);
                    break;
                }
            }
            card.fetch = Some(Fetch::new(
                ctx.clone(),
                addr,
                card.credential.clone(),
                card.texture.is_some(),
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_aspect_fits_without_upscaling() {
        assert_eq!(fit(1920, 1080), Some((256, 144)));
        assert_eq!(fit(900, 1600), Some((81, 144)));
        assert_eq!(fit(32, 18), Some((32, 18)));
        assert_eq!(fit(1, 10_000), Some((1, 144)));
        assert_eq!(fit(0, 200), None);
    }

    #[test]
    fn accepts_bounded_rgb_only() {
        let image = RgbImage::from_pixel(20, 12, image::Rgb([5, 67, 98]));
        let thumb = decode(encode(&image).unwrap()).unwrap();
        assert_eq!(thumb.size, [20, 12]);
        assert_eq!(thumb.pixels[0].to_array(), [5, 67, 98, 255]);
        assert!(decode(encode(&RgbImage::new(WIDTH + 1, HEIGHT)).unwrap()).is_none());
        assert!(decode(vec![0; MAX_PNG + 1]).is_none());
    }

    #[tokio::test]
    async fn cancelled_request_and_concurrent_polls_share_success_and_failure() {
        use std::sync::atomic::AtomicUsize;
        let attempts = Arc::new(AtomicUsize::new(0));
        let (release, wait_for_release) = std::sync::mpsc::channel();
        let wait_for_release = std::sync::Mutex::new(wait_for_release);
        let (started, mut watching) = tokio::sync::mpsc::unbounded_channel();
        let provider = Arc::new(SourcePreview::with_capture(
            Some({
                let attempts = attempts.clone();
                Arc::new(move || {
                    let number = attempts.fetch_add(1, Ordering::Relaxed);
                    if number == 0 {
                        started.send(()).unwrap();
                        wait_for_release
                            .lock()
                            .unwrap()
                            .recv_timeout(Duration::from_secs(5))
                            .unwrap();
                        Some(vec![42])
                    } else {
                        None
                    }
                })
            }),
            5,
        ));
        let first = tokio::spawn({
            let p = provider.clone();
            async move { p.image(Uuid::new_v4(), false).await }
        });
        tokio::time::timeout(Duration::from_secs(5), watching.recv())
            .await
            .unwrap()
            .unwrap();
        first.abort();
        assert!(first.await.is_err());
        let mut clients = tokio::task::JoinSet::new();
        for _ in 0..24 {
            let p = provider.clone();
            clients.spawn(async move { p.image(Uuid::new_v4(), false).await });
        }
        release.send(()).unwrap();
        while let Some(reply) = clients.join_next().await {
            let reply = reply.unwrap();
            assert_eq!(reply.image, Thumbnail::Full(Arc::from([42])));
            assert!(reply.refresh_after > Duration::from_secs(295));
        }
        assert_eq!(attempts.load(Ordering::Relaxed), 1);
        provider.cached.lock().await.as_mut().unwrap().at =
            Instant::now() - Duration::from_secs(72);
        let client = Uuid::new_v4();
        let cached = provider.image(client, false).await;
        assert!(matches!(cached.image, Thumbnail::Full(_)));
        assert_eq!(
            provider.image(client, false).await.image,
            Thumbnail::Unchanged
        );
        assert!(cached.refresh_after <= Duration::from_secs(228));
        provider.set_interval(1); // A saved shorter host policy expires the old frame.
        assert_eq!(
            provider.image(client, false).await.image,
            Thumbnail::Unavailable
        );
        for _ in 0..40 {
            assert_eq!(
                provider.image(client, false).await.image,
                Thumbnail::Unavailable
            );
        }
        assert_eq!(attempts.load(Ordering::Relaxed), 2);
        provider.set_interval(12);
        assert!(provider.image(client, false).await.refresh_after > Duration::from_secs(715));
        assert_eq!(attempts.load(Ordering::Relaxed), 2);
    }

    #[tokio::test]
    async fn interrupted_preview_delivery_has_one_bounded_retry() {
        let source = SourcePreview::with_capture(Some(Arc::new(|| Some(vec![1, 2, 3]))), 5);
        let device = Uuid::new_v4();
        for _ in 0..2 {
            let Thumbnail::Full(png) = source.image(device, false).await.image else {
                panic!("a cached delivery was expected")
            };
            source.failed_delivery(device, &png).await;
        }
        assert_eq!(
            source.image(device, false).await.image,
            Thumbnail::Unchanged
        );
        assert_eq!(source.image(device, true).await.image, Thumbnail::Unchanged);
    }

    #[tokio::test]
    async fn two_paired_clients_and_a_reopened_listener_reuse_the_host_preview() {
        use crate::direct::{DirectHost, HostIdentity, Identity};
        use std::sync::atomic::AtomicUsize;
        use uuid::Uuid;
        let dir = tempfile::tempdir().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let expected = encode(&RgbImage::from_pixel(2, 3, image::Rgb([18, 52, 86]))).unwrap();
        let provider = Arc::new(SourcePreview::with_capture(
            Some({
                let calls = calls.clone();
                let bytes = expected.clone();
                Arc::new(move || {
                    calls.fetch_add(1, Ordering::Relaxed);
                    Some(bytes.clone())
                })
            }),
            9,
        ));
        let identity = || {
            HostIdentity::load(
                dir.path(),
                Identity {
                    name: "Host".into(),
                },
                Some(provider.clone()),
            )
            .unwrap()
        };
        let host = DirectHost::listen(
            "127.0.0.1:0".parse().unwrap(),
            "offer".into(),
            Some(identity()),
        )
        .await
        .unwrap();
        let addr = host.local_addr();
        let mut saved = Vec::new();
        for name in ["Client A", "Client B"] {
            let peer = Identity { name: name.into() };
            let request = Uuid::new_v4();
            assert!(
                direct::pair(addr, host.pairing_code(), request, &peer)
                    .await
                    .unwrap()
                    .is_none()
            );
            host.approve_request(addr.ip(), host.requests()[0].id)
                .unwrap();
            saved.push(
                direct::pair(addr, host.pairing_code(), request, &peer)
                    .await
                    .unwrap()
                    .unwrap()
                    .credential,
            );
        }
        assert!(
            direct::preview(addr, host.pairing_code(), false)
                .await
                .is_err()
        );
        let (old, new) = tokio::join!(
            direct::legacy_preview(addr, &saved[0]),
            direct::preview(addr, &saved[1], false)
        );
        assert_eq!(old.unwrap().as_ref(), Some(&expected));
        let reply = new.unwrap();
        assert_eq!(reply.image, Thumbnail::Full(expected.clone()));
        assert!(reply.refresh_after > Duration::from_secs(530));
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        host.stop().await;
        let reopened = DirectHost::listen(addr, "next-offer".into(), Some(identity()))
            .await
            .unwrap();
        // Both credentials already received this generation. Reconnect and vary
        // request UUIDs/formats; none of them may trigger another full payload.
        let mut clients = tokio::task::JoinSet::new();
        for n in 0..12 {
            let key = saved[n % 2].clone();
            clients.spawn(async move {
                if n % 3 == 0 {
                    assert!(direct::legacy_preview(addr, &key).await.unwrap().is_none());
                } else if n % 3 == 1 {
                    assert_eq!(
                        direct::read_preview(addr, &key, Uuid::new_v4())
                            .await
                            .unwrap()
                            .image,
                        Thumbnail::Unavailable
                    );
                } else {
                    assert_eq!(
                        direct::preview(addr, &key, true).await.unwrap().image,
                        Thumbnail::Unchanged
                    );
                }
            });
        }
        while let Some(result) = clients.join_next().await {
            result.unwrap();
        }
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        // A restarted viewer can recover a local texture without overriding
        // the host's interval or causing the source to be captured again.
        let restored = direct::preview(addr, &saved[1], false).await.unwrap();
        assert_eq!(restored.image, Thumbnail::Full(expected.clone()));
        assert!(restored.refresh_after > Duration::from_secs(530));
        assert_eq!(
            direct::preview(addr, &saved[1], false).await.unwrap().image,
            Thumbnail::Unchanged
        );
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        // A new capture generation releases precisely one delivery per paired device.
        provider.cached.lock().await.as_mut().unwrap().at =
            Instant::now() - Duration::from_secs(541);
        let mut storm = tokio::task::JoinSet::new();
        for n in 0..12 {
            let key = saved[n % 2].clone();
            storm.spawn(async move {
                let image = if n % 2 == 0 {
                    direct::legacy_preview(addr, &key).await.unwrap()
                } else {
                    match direct::preview(addr, &key, true).await.unwrap().image {
                        Thumbnail::Full(png) => Some(png),
                        Thumbnail::Unchanged => None,
                        Thumbnail::Unavailable => panic!("an available cached frame was lost"),
                    }
                };
                (n % 2, image)
            });
        }
        let mut sent = [0, 0];
        while let Some(result) = storm.join_next().await {
            let (which, png) = result.unwrap();
            if let Some(png) = png {
                assert_eq!(png, expected);
                sent[which] += 1;
            }
        }
        assert_eq!(sent, [1, 1]);
        assert_eq!(calls.load(Ordering::Relaxed), 2);
        reopened.stop().await;
        let disabled_policy = Arc::new(SourcePreview::new(None, 17));
        let identity = HostIdentity::load(
            dir.path(),
            Identity {
                name: "Host".into(),
            },
            Some(disabled_policy),
        )
        .unwrap();
        let disabled_host = DirectHost::listen(addr, "disabled".into(), Some(identity))
            .await
            .unwrap();
        let reply = direct::preview(addr, &saved[1], false).await.unwrap();
        assert_eq!(reply.image, Thumbnail::Unavailable);
        assert_eq!(reply.refresh_after, Duration::from_secs(17 * 60));
        disabled_host.stop().await;
        assert!(direct::preview(addr, &saved[1], false).await.is_err());
    }

    #[tokio::test]
    async fn gallery_respects_independent_host_deadlines_after_being_hidden() {
        let ctx = Context::default();
        let mut gallery = Gallery::default();
        let now = Instant::now();
        let mut computers = Vec::new();
        for (port, due) in [
            (47990, now - Duration::from_secs(1)),
            (47991, now + Duration::from_secs(160)),
        ] {
            let address = SocketAddr::from(([127, 0, 0, 1], port));
            let credential = "fake test credential".to_string();
            computers.push(Computer {
                name: port.to_string(),
                address,
                credential: Some(credential.clone()),
            });
            let (tx, result) = oneshot::channel();
            assert!(
                tx.send(Received {
                    due,
                    online: true,
                    image: Thumbnail::Unavailable
                })
                .is_ok()
            );
            gallery.cards.insert(
                address,
                Card {
                    credential,
                    fetch: Some(Fetch {
                        task: tokio::spawn(std::future::pending()),
                        result,
                    }),
                    ..Default::default()
                },
            );
        }
        gallery.set_computers(&computers);
        gallery.update(&ctx, |_| false);
        assert!(gallery.cards[&computers[0].address].fetch.is_some());
        assert!(gallery.cards[&computers[1].address].fetch.is_none());
    }

    #[tokio::test]
    async fn gallery_defers_only_active_streams_and_discards_replaced_previews() {
        let ctx = Context::default();
        let mut gallery = Gallery::default();
        let mut computers = [47990, 47991, 47992].map(|port| Computer {
            name: "Desktop".into(),
            address: SocketAddr::from(([127, 0, 0, 1], port)),
            credential: Some(port.to_string()),
        });
        gallery.set_computers(&computers);
        let [first, second, idle] = computers.each_ref().map(|pc| pc.address);
        let texture = ctx.load_texture(
            "existing preview",
            ColorImage::from_rgb([1, 1], &[1, 2, 3]),
            TextureOptions::LINEAR,
        );
        let id = texture.id();
        gallery.cards.get_mut(&first).unwrap().texture = Some(texture);

        gallery.update(&ctx, |key| matches!(key, "47990" | "47991"));
        assert!(gallery.cards[&first].fetch.is_none());
        assert!(gallery.cards[&second].fetch.is_none());
        assert!(gallery.cards[&idle].fetch.is_some());

        gallery.set_computers(&computers);
        gallery.update(&ctx, |key| key == "47991");
        assert_eq!(gallery.texture(first).unwrap().id(), id);
        assert!(gallery.cards[&first].fetch.is_some());
        assert!(gallery.cards[&second].fetch.is_none());

        computers[0].credential = Some("replacement".into());
        gallery.set_computers(&computers[..2]);
        assert!(gallery.texture(first).is_none());
        assert!(gallery.cards[&first].fetch.is_none());
        assert!(!gallery.cards.contains_key(&idle));
    }

    #[tokio::test]
    async fn gallery_keeps_unchanged_previews_and_distinguishes_unavailable_from_offline() {
        let ctx = Context::default();
        let addr = "127.0.0.1:47990".parse().unwrap();
        let computer = Computer {
            name: "Test host".into(),
            address: addr,
            credential: Some("authorized device".into()),
        };
        let mut gallery = Gallery::default();
        for (online, image, retained) in [
            (true, Thumbnail::Unchanged, true),
            (true, Thumbnail::Unavailable, false),
            (false, Thumbnail::Unavailable, false),
        ] {
            let (tx, result) = oneshot::channel();
            let due = Instant::now() + Duration::from_secs(93);
            assert!(tx.send(Received { online, due, image }).is_ok());
            gallery.cards.insert(
                addr,
                Card {
                    credential: computer.credential.clone().unwrap(),
                    texture: Some(ctx.load_texture(
                        "old",
                        ColorImage::from_rgb([1, 1], &[1, 2, 3]),
                        TextureOptions::LINEAR,
                    )),
                    fetch: Some(Fetch {
                        result,
                        task: tokio::spawn(std::future::pending()),
                    }),
                    ..Default::default()
                },
            );
            gallery.set_computers(std::slice::from_ref(&computer));
            gallery.update(&ctx, |_| false);
            assert_eq!(gallery.cards[&addr].due, Some(due));
            assert_eq!(gallery.online(addr), Some(online));
            assert_eq!(gallery.texture(addr).is_some(), retained);
        }
        gallery.set_computers(&[]);
        assert_eq!(gallery.online(addr), None);
    }
}
