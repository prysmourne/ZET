use super::{SourceKind, gst::Input};
use crate::resolution::Dimensions;
#[path = "portal_layout.rs"]
mod portal_layout;
#[path = "v4l2.rs"]
mod v4l2;
use ashpd::desktop::{
    PersistMode, Session,
    screencast::{CursorMode, Screencast, SourceType},
};
use std::{
    fmt,
    fs::File,
    os::{
        fd::{AsFd, AsRawFd, OwnedFd},
        unix::net::UnixStream,
    },
    sync::{Arc, Mutex},
};
pub(super) use v4l2::Device as DeviceSelection;
use x11rb::{
    connection::Connection,
    cookie::Cookie,
    protocol::{
        Event,
        composite::{self, Redirect},
        randr,
        shm::{self, ConnectionExt as _},
        xfixes,
        xproto::{self, AtomEnum, ConnectionExt, MapState},
    },
    rust_connection::RustConnection,
};

#[derive(Clone, Debug)]
enum Item {
    Picker(SourceKind),
    AllPortalDisplays,
    Portal(Arc<Portal>),
    Monitor(Monitor),
    Desktop(Vec<Monitor>),
    Device(Arc<DeviceSelection>),
    SelectedDevice(Arc<DeviceSelection>),
    XWindow { id: u32, pid: Option<u32> },
    Drawable(Arc<Drawable>),
}

#[derive(Debug, Clone)]
pub struct Source {
    label: String,
    item: Item,
}

type Cast = Session<'static, Screencast<'static>>;

struct Portal {
    kind: SourceKind,
    session: SelectedSession,
    video: portal_layout::Layout,
}

// The desktop keeps a session alive until Close, including while the native
// picker is open. Guard it across cancellation of the UI selection future.
struct SelectedSession {
    cast: Option<Cast>,
    runtime: tokio::runtime::Handle,
}

impl SelectedSession {
    fn get(&self) -> &Cast {
        self.cast.as_ref().expect("session is open until drop")
    }
}

impl fmt::Debug for Portal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Portal")
    }
}

impl Drop for SelectedSession {
    fn drop(&mut self) {
        if let Some(session) = self.cast.take() {
            self.runtime.spawn(async move {
                let _ = session.close().await;
            });
        }
    }
}

async fn portal(kind: SourceKind, multiple: bool) -> Result<Source, String> {
    let (requested, label) = match kind {
        SourceKind::Display if multiple => (SourceType::Monitor, "Entire Screen"),
        SourceKind::Display => (SourceType::Monitor, "Display · PipeWire"),
        SourceKind::Window => (SourceType::Window, "Window · PipeWire"),
        SourceKind::Device => return Err("The screen picker cannot select a camera.".into()),
    };
    let run = async {
        let proxy = Screencast::new().await?;
        let session = SelectedSession {
            cast: Some(proxy.create_session().await?),
            runtime: tokio::runtime::Handle::current(),
        };
        proxy
            .select_sources(
                session.get(),
                CursorMode::Embedded,
                requested.into(),
                multiple,
                None,
                PersistMode::DoNot,
            )
            .await?
            .response()?;
        let streams = proxy.start(session.get(), None).await?.response()?;
        let streams = streams.streams();
        if (!multiple && streams.len() != 1)
            || streams
                .iter()
                .any(|s| s.source_type().is_some_and(|actual| actual != requested))
        {
            return Err(ashpd::Error::ParseError(
                "The system returned a different type of source.",
            ));
        }
        let video = portal_layout::Layout::new(
            streams
                .iter()
                .map(|s| portal_layout::Node {
                    id: s.pipe_wire_node_id(),
                    position: s.position(),
                    size: s.size(),
                })
                .collect(),
        )
        .map_err(ashpd::Error::ParseError)?;
        Ok::<_, ashpd::Error>(Source {
            label: if matches!(
                video,
                portal_layout::Layout::Desktop {
                    side_by_side: true,
                    ..
                }
            ) {
                format!("{label} · side by side")
            } else {
                label.into()
            },
            item: Item::Portal(Arc::new(Portal {
                session,
                video,
                kind,
            })),
        })
    };
    run.await
        .map_err(|e| format!("Could not select a source through the desktop portal: {e}"))
}

fn xerr(e: impl fmt::Display) -> String {
    format!("X11 capture failed: {e}")
}

fn atom(conn: &RustConnection, name: &[u8]) -> Option<u32> {
    let a = conn.intern_atom(true, name).ok()?.reply().ok()?.atom;
    (a != 0).then_some(a)
}

fn property(conn: &RustConnection, id: u32, name: u32) -> Option<xproto::GetPropertyReply> {
    conn.get_property(false, id, name, AtomEnum::ANY, 0, 4096)
        .ok()?
        .reply()
        .ok()
}

fn process(conn: &RustConnection, id: u32) -> Option<u32> {
    property(conn, id, atom(conn, b"_NET_WM_PID")?)?
        .value32()?
        .next()
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Monitor {
    root: u32,
    crtc: u32,
    panning_stamp: Option<u32>,
    outputs: Vec<u32>,
    name: String,
    x: i16,
    y: i16,
    width: u16,
    height: u16,
}

fn monitors(conn: &RustConnection, root: u32) -> Result<(Vec<Monitor>, bool), String> {
    let Some(version) = randr::query_version(conn, 1, 3)
        .ok()
        .and_then(|c| c.reply().ok())
    else {
        // A root window can span several physical monitors; never substitute it.
        return Ok((Vec::new(), false));
    };
    if (version.major_version, version.minor_version) < (1, 2) {
        return Ok((Vec::new(), false));
    }
    let modern = (version.major_version, version.minor_version) >= (1, 3);
    let (crtcs, stamp) = if modern {
        let r = randr::get_screen_resources_current(conn, root)
            .map_err(xerr)?
            .reply()
            .map_err(xerr)?;
        (r.crtcs, r.config_timestamp)
    } else {
        let r = randr::get_screen_resources(conn, root)
            .map_err(xerr)?
            .reply()
            .map_err(xerr)?;
        (r.crtcs, r.config_timestamp)
    };
    let mut found = Vec::new();
    let mut complete = true;
    for crtc in crtcs {
        let c = randr::get_crtc_info(conn, crtc, stamp)
            .map_err(xerr)?
            .reply()
            .map_err(xerr)?;
        if c.status != randr::SetConfig::SUCCESS {
            complete = false;
            continue;
        }
        if c.outputs.is_empty() || c.mode == 0 {
            continue;
        }
        if c.width < 2 || c.height < 2 || c.x < 0 || c.y < 0 {
            complete = false;
            continue;
        }
        let panning_stamp = if modern {
            // A panned or transformed CRTC can sample outside its nominal rectangle.
            // The compositor's picker handles these layouts.
            let t = randr::get_crtc_transform(conn, crtc)
                .map_err(xerr)?
                .reply()
                .map_err(xerr)?;
            let m = t.current_transform;
            if t.has_transforms
                && [
                    m.matrix11, m.matrix12, m.matrix13, m.matrix21, m.matrix22, m.matrix23,
                    m.matrix31, m.matrix32, m.matrix33,
                ] != [1 << 16, 0, 0, 0, 1 << 16, 0, 0, 0, 1 << 16]
            {
                complete = false;
                continue;
            }
            let p = randr::get_panning(conn, crtc)
                .map_err(xerr)?
                .reply()
                .map_err(xerr)?;
            if p.status != randr::SetConfig::SUCCESS || p.width != 0 || p.height != 0 {
                complete = false;
                continue;
            }
            Some(p.timestamp)
        } else {
            None
        };
        let output = randr::get_output_info(conn, c.outputs[0], stamp)
            .map_err(xerr)?
            .reply()
            .map_err(xerr)?;
        if output.status != randr::SetConfig::SUCCESS || output.crtc != crtc {
            complete = false;
            continue;
        }
        found.push(Monitor {
            root,
            crtc,
            panning_stamp,
            outputs: c.outputs,
            name: String::from_utf8_lossy(&output.name).into_owned(),
            x: c.x,
            y: c.y,
            width: c.width,
            height: c.height,
        });
    }
    Ok((found, complete))
}

fn x_sources() -> Result<Vec<Source>, String> {
    let (conn, idx) = x11rb::connect(None).map_err(xerr)?;
    let screen = &conn.setup().roots[idx];
    let mut out = Vec::new();
    let children = atom(&conn, b"_NET_CLIENT_LIST_STACKING")
        .and_then(|a| property(&conn, screen.root, a))
        .and_then(|p| p.value32().map(Iterator::collect))
        .unwrap_or_else(|| {
            conn.query_tree(screen.root)
                .ok()
                .and_then(|c| c.reply().ok())
                .map_or_else(Vec::new, |r| r.children)
        });
    let utf8_name = atom(&conn, b"_NET_WM_NAME");
    for id in children {
        let attr = conn
            .get_window_attributes(id)
            .ok()
            .and_then(|c| c.reply().ok());
        if !attr.is_some_and(|a| a.map_state == MapState::VIEWABLE && !a.override_redirect) {
            continue;
        }
        let name = utf8_name
            .and_then(|a| property(&conn, id, a))
            .filter(|p| !p.value.is_empty())
            .or_else(|| property(&conn, id, AtomEnum::WM_NAME.into()));
        if let Some(name) = name
            && !name.value.is_empty()
        {
            let pid = process(&conn, id);
            if pid != Some(std::process::id()) {
                out.push(Source {
                    label: format!("Window · {}", String::from_utf8_lossy(&name.value)),
                    item: Item::XWindow { id, pid },
                });
            }
        }
    }
    match monitors(&conn, screen.root) {
        Ok((displays, complete)) => {
            if complete && !displays.is_empty() && conn.setup().roots.len() == 1 {
                out.insert(
                    0,
                    Source {
                        label: "Entire Screen".into(),
                        item: Item::Desktop(displays.clone()),
                    },
                );
            }
            out.extend(displays.into_iter().map(|target| Source {
                label: format!("{} · {} × {}", target.name, target.width, target.height),
                item: Item::Monitor(target),
            }));
        }
        Err(e) if out.is_empty() => return Err(e),
        Err(_) => {} // XComposite windows remain usable without working RandR.
    }
    Ok(out)
}

async fn system_pickers() -> Result<Vec<Source>, String> {
    let available = async { Screencast::new().await?.available_source_types().await }
        .await
        .map_err(|e| format!("The desktop screen-sharing portal is unavailable: {e}"))?;
    let mut sources = Vec::new();
    if available.contains(SourceType::Monitor) {
        sources.push(Source {
            label: "Entire Screen".into(),
            item: Item::AllPortalDisplays,
        });
    }
    sources.extend(
        [
            (
                SourceType::Monitor,
                SourceKind::Display,
                "Choose a display in the system picker…",
            ),
            (
                SourceType::Window,
                SourceKind::Window,
                "Choose a window in the system picker…",
            ),
        ]
        .into_iter()
        .filter(|(ty, _, _)| available.contains(*ty))
        .map(|(_, kind, label)| Source {
            label: label.into(),
            item: Item::Picker(kind),
        }),
    );
    Ok(sources)
}

pub async fn sources() -> Result<Vec<Source>, String> {
    // XWayland cannot describe native Wayland surfaces.
    if std::env::var_os("WAYLAND_DISPLAY").is_some() || std::env::var_os("DISPLAY").is_none() {
        return system_pickers().await;
    }
    // On X11, a slow optional portal should not hold up native windows and
    // displays. On Wayland it is the screen provider; allow normal D-Bus activation.
    let optional_portal = async {
        tokio::time::timeout(std::time::Duration::from_secs(3), system_pickers())
            .await
            .map_err(|_| "The desktop screen-sharing portal did not respond.".to_string())?
    };
    let (native, portal) = tokio::join!(tokio::task::spawn_blocking(x_sources), optional_portal);
    match (native.map_err(xerr)?, portal) {
        (Ok(mut list), Ok(pickers)) => {
            let entire = list.iter().any(|s| matches!(s.item, Item::Desktop(_)));
            list.extend(
                pickers
                    .into_iter()
                    .filter(|s| !entire || !matches!(s.item, Item::AllPortalDisplays)),
            );
            Ok(list)
        }
        (Ok(list), Err(_)) | (Err(_), Ok(list)) => Ok(list),
        (Err(x), Err(p)) => Err(format!("{x}. {p}")),
    }
}

pub async fn devices() -> Result<Vec<Source>, String> {
    tokio::task::spawn_blocking(v4l2::devices)
        .await
        .map_err(|e| e.to_string())?
}

impl Source {
    pub fn label(&self) -> &str {
        &self.label
    }

    pub(crate) fn kind(&self) -> SourceKind {
        match &self.item {
            Item::Picker(kind) => *kind,
            Item::Portal(p) => p.kind,
            Item::Monitor(_) | Item::Desktop(_) | Item::AllPortalDisplays => SourceKind::Display,
            Item::XWindow { .. } => SourceKind::Window,
            Item::Drawable(d) => d.kind(),
            Item::Device(_) | Item::SelectedDevice(_) => SourceKind::Device,
        }
    }

    pub async fn select(self) -> Result<Self, String> {
        let item = match self.item {
            Item::Picker(kind) => return portal(kind, false).await,
            Item::AllPortalDisplays => return portal(SourceKind::Display, true).await,
            Item::XWindow { id, pid } => Item::Drawable(Arc::new(
                tokio::task::spawn_blocking(move || Drawable::window(id, pid))
                    .await
                    .map_err(xerr)??,
            )),
            Item::Monitor(monitor) => Item::Drawable(Arc::new(
                tokio::task::spawn_blocking(move || Drawable::displays(&[monitor], false))
                    .await
                    .map_err(xerr)??,
            )),
            Item::Desktop(monitors) => Item::Drawable(Arc::new(
                tokio::task::spawn_blocking(move || Drawable::displays(&monitors, true))
                    .await
                    .map_err(xerr)??,
            )),
            Item::Device(device) => Item::SelectedDevice(
                tokio::task::spawn_blocking(move || device.select())
                    .await
                    .map_err(|e| e.to_string())??,
            ),
            item => item,
        };
        Ok(Self {
            item,
            label: self.label,
        })
    }
    pub(super) fn device_gate(&self) -> Option<&super::gst::DeviceGate> {
        if let Item::SelectedDevice(device) = &self.item {
            Some(&device.gate)
        } else {
            None
        }
    }

    pub(super) fn control_geometry(&self) -> Option<(u32, u32)> {
        // Linux hosting is view-only until RemoteDesktop portal input is implemented.
        None
    }
    pub(super) fn input(&self, fps: u16, limit: Option<Dimensions>) -> Result<Input, String> {
        match &self.item {
            Item::Portal(portal) => {
                // Each PipeWire connection performs its own handshake, including
                // when retrying with another encoder. The portal session stays the same.
                let fd: OwnedFd = portal
                    .session
                    .runtime
                    .block_on(async {
                        Screencast::new()
                            .await?
                            .open_pipe_wire_remote(portal.session.get())
                            .await
                    })
                    .map_err(|e| e.to_string())?;
                // All nodes approved for this session share one restricted PipeWire
                // connection. The source plugin keys its pw_core by this descriptor.
                let description = portal.video.pipeline(fps, limit, |node| {
                    format!(
                        "pipewiresrc fd={} path={node} do-timestamp=true",
                        fd.as_raw_fd()
                    )
                })?;
                Ok(Input {
                    description,
                    geometry: portal.video.geometry(),
                    drawable: None,
                    device: None,
                    _fd: Some(fd),
                })
            }
            Item::SelectedDevice(device) => device.input(fps, limit),
            Item::Drawable(w) => {
                let (width, height) = (w.width, w.height);
                Ok(Input {
                    description: format!(
                        "appsrc name=source is-live=true format=time do-timestamp=true max-buffers=1 leaky-type=downstream caps=video/x-raw,format=BGRx,width={width},height={height},framerate={fps}/1"
                    ),
                    geometry: Some((width.into(), height.into())),
                    drawable: Some(w.clone()),
                    device: None,
                    _fd: None,
                })
            }
            _ => Err("Choose a specific source in Zet first.".into()),
        }
    }
}

enum Scope {
    Window {
        geometry: (u16, u16, u16),
    },
    Displays {
        cursor: bool,
        panning: Vec<(u32, u32)>,
        gaps: Vec<(std::ops::Range<usize>, std::ops::Range<usize>)>,
    },
}

// Windows use their named Composite pixmap. The selected CRTCs, their
// layout events, root pixels and cursor all refer to the same X connection.
pub(super) struct Drawable {
    conn: RustConnection,
    invalid: Mutex<Option<&'static str>>,
    scope: Scope,
    id: u32,
    origin: (i16, i16),
    width: u16,
    height: u16,
    shm: Option<Mutex<Shm>>,
}

// MIT-SHM 1.2 segment backed by a tmpfs file. The server writes each frame
// into it, so the pixels do not travel through the X socket.
struct Shm {
    seg: shm::Seg,
    file: File,
}

fn shared_memory(conn: &RustConnection, width: u16, height: u16) -> Option<Mutex<Shm>> {
    // Descriptors pass only over a local socket; a TCP display keeps GetImage.
    let socket = conn.stream().as_fd().try_clone_to_owned().ok()?;
    UnixStream::from(socket).local_addr().ok()?;
    let version = conn.shm_query_version().ok()?.reply().ok()?;
    if (version.major_version, version.minor_version) < (1, 2) {
        return None;
    }
    let file = tempfile::tempfile_in("/dev/shm").ok()?;
    // A sparse tmpfs file can fault in the X server if the shared-memory mount
    // fills up. Reserve the entire surface before handing the server its fd.
    rustix::fs::fallocate(
        &file,
        rustix::fs::FallocateFlags::empty(),
        0,
        u64::from(width) * u64::from(height) * 4,
    )
    .ok()?;
    let seg = conn.generate_id().ok()?;
    conn.shm_attach_fd(seg, OwnedFd::from(file.try_clone().ok()?), false)
        .ok()?
        .check()
        .ok()?;
    Some(Mutex::new(Shm { seg, file }))
}

fn read_shm_frame(file: &File, len: usize) -> Result<Vec<u8>, String> {
    // Read straight into the allocation without zeroing a full surface first.
    // spare_capacity extends the vector only by the bytes pread initialized.
    let mut pixels = Vec::with_capacity(len);
    while pixels.len() < len {
        let offset = pixels.len() as u64;
        let n = rustix::io::retry_on_intr(|| {
            rustix::io::pread(file, rustix::buffer::spare_capacity(&mut pixels), offset)
        })
        .map_err(xerr)?;
        if n == 0 {
            return Err("Unexpected X11 frame length.".into());
        }
    }
    // Vec may reserve more than requested. Publish only the selected surface.
    pixels.truncate(len);
    Ok(pixels)
}

enum Image<'a> {
    Shared(Cookie<'a, RustConnection, shm::GetImageReply>),
    Socket(Cookie<'a, RustConnection, xproto::GetImageReply>),
}

impl fmt::Debug for Drawable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.kind().fmt(f)
    }
}

fn check_pixel_format(
    conn: &RustConnection,
    screen: usize,
    id: u32,
    depth: u8,
) -> Result<(), String> {
    let setup = conn.setup();
    let visual = setup.roots[screen]
        .allowed_depths
        .iter()
        .flat_map(|d| &d.visuals)
        .find(|v| v.visual_id == id)
        .ok_or("Unknown X11 visual.")?;
    let format = setup.pixmap_formats.iter().find(|p| p.depth == depth);
    if !format.is_some_and(|p| p.bits_per_pixel == 32 && p.scanline_pad == 32)
        || setup.image_byte_order != xproto::ImageOrder::LSB_FIRST
        || (visual.red_mask, visual.green_mask, visual.blue_mask) != (0xff0000, 0x00ff00, 0x0000ff)
    {
        return Err("Use the system picker for this X11 pixel format.".into());
    }
    Ok(())
}

impl Drawable {
    fn kind(&self) -> SourceKind {
        match self.scope {
            Scope::Window { .. } => SourceKind::Window,
            Scope::Displays { .. } => SourceKind::Display,
        }
    }

    fn displays(selected: &[Monitor], entire: bool) -> Result<Self, String> {
        let (conn, idx) = x11rb::connect(None).map_err(xerr)?;
        let s = &conn.setup().roots[idx];
        let first = selected.first().ok_or("No display is available.")?;
        let root = s.root;
        if root != first.root {
            return Err("The display changed. Select it again.".into());
        }
        check_pixel_format(&conn, idx, s.root_visual, s.root_depth)?;
        randr::select_input(
            &conn,
            s.root,
            randr::NotifyMask::SCREEN_CHANGE
                | randr::NotifyMask::CRTC_CHANGE
                | randr::NotifyMask::OUTPUT_CHANGE,
        )
        .map_err(xerr)?
        .check()
        .map_err(xerr)?;
        // Drain the extension's initial notification before verifying the active identity.
        while conn.poll_for_event().map_err(xerr)?.is_some() {}
        let (current, complete) = monitors(&conn, root)?;
        let still_selected = if entire {
            complete && current == selected && conn.setup().roots.len() == 1
        } else {
            current.contains(first)
        };
        if !still_selected {
            return Err("The selected display changed. Refresh the source list.".into());
        }
        let cursor = xfixes::query_version(&conn, 1, 0)
            .ok()
            .is_some_and(|c| c.reply().is_ok());
        let left = selected.iter().map(|m| m.x).min().unwrap();
        let top = selected.iter().map(|m| m.y).min().unwrap();
        let right = selected
            .iter()
            .map(|m| i32::from(m.x) + i32::from(m.width))
            .max()
            .unwrap();
        let bottom = selected
            .iter()
            .map(|m| i32::from(m.y) + i32::from(m.height))
            .max()
            .unwrap();
        let extent = |v| u16::try_from(v).map_err(|_| "The desktop exceeds X11 image bounds.");
        let width = extent(right - i32::from(left))?;
        let height = extent(bottom - i32::from(top))?;
        let gaps = framebuffer_gaps(selected, left, top, width);
        let shm = shared_memory(&conn, width, height);
        Ok(Self {
            shm,
            conn,
            invalid: Mutex::default(),
            scope: Scope::Displays {
                cursor,
                panning: selected
                    .iter()
                    .filter_map(|m| m.panning_stamp.map(|stamp| (m.crtc, stamp)))
                    .collect(),
                gaps,
            },
            id: root,
            origin: (left, top),
            width,
            height,
        })
    }

    fn window(id: u32, pid: Option<u32>) -> Result<Self, String> {
        let (conn, idx) = x11rb::connect(None).map_err(xerr)?;
        if process(&conn, id) != pid {
            return Err("The selected window has been replaced.".into());
        }
        let attr = conn
            .get_window_attributes(id)
            .map_err(xerr)?
            .reply()
            .map_err(xerr)?;
        let geo = conn.get_geometry(id).map_err(xerr)?.reply().map_err(xerr)?;
        check_pixel_format(&conn, idx, attr.visual, geo.depth)?;
        composite::query_version(&conn, 0, 4)
            .map_err(xerr)?
            .reply()
            .map_err(xerr)?;
        conn.change_window_attributes(
            id,
            &xproto::ChangeWindowAttributesAux::new()
                .event_mask(xproto::EventMask::STRUCTURE_NOTIFY),
        )
        .map_err(xerr)?
        .check()
        .map_err(xerr)?;
        composite::redirect_window(&conn, id, Redirect::AUTOMATIC)
            .map_err(xerr)?
            .check()
            .map_err(xerr)?;
        let pixmap = conn.generate_id().map_err(xerr)?;
        composite::name_window_pixmap(&conn, id, pixmap)
            .map_err(xerr)?
            .check()
            .map_err(xerr)?;
        let size = conn
            .get_geometry(pixmap)
            .map_err(xerr)?
            .reply()
            .map_err(xerr)?;
        let shm = shared_memory(&conn, size.width, size.height);
        Ok(Self {
            shm,
            conn,
            invalid: Mutex::default(),
            scope: Scope::Window {
                geometry: (geo.width, geo.height, geo.border_width),
            },
            id: pixmap,
            origin: (0, 0),
            width: size.width,
            height: size.height,
        })
    }

    fn check_selection(&self) -> Result<(), String> {
        // The stream and a one-shot preview share this named pixmap and event
        // queue. Either reader must permanently invalidate it for both.
        let mut invalid = self.invalid.lock().unwrap();
        while invalid.is_none() {
            let Some(event) = self.conn.poll_for_event().map_err(xerr)? else {
                break;
            };
            *invalid = match (&self.scope, event) {
                (
                    Scope::Displays { .. },
                    Event::RandrScreenChangeNotify(_) | Event::RandrNotify(_),
                ) => Some("The display layout changed. Select the display again."),
                (Scope::Window { .. }, Event::DestroyNotify(_) | Event::UnmapNotify(_)) => {
                    Some("The selected window closed or became hidden.")
                }
                (Scope::Window { geometry }, Event::ConfigureNotify(c))
                    if (c.width, c.height, c.border_width) != *geometry =>
                {
                    Some("The window size changed. Select it again.")
                }
                _ => None,
            };
        }
        invalid.map_or(Ok(()), |reason| Err(reason.to_owned()))
    }

    pub(super) fn grab(&self) -> Result<Vec<u8>, String> {
        let len = usize::from(self.width) * usize::from(self.height) * 4;
        // A stream and a preview can grab concurrently; the segment holds one frame.
        let shared = self.shm.as_ref().map(|s| s.lock().unwrap());
        let image = match &shared {
            Some(s) => Image::Shared(
                self.conn
                    .shm_get_image(
                        self.id,
                        self.origin.0,
                        self.origin.1,
                        self.width,
                        self.height,
                        u32::MAX,
                        xproto::ImageFormat::Z_PIXMAP.into(),
                        s.seg,
                        0,
                    )
                    .map_err(xerr)?,
            ),
            None => Image::Socket(
                self.conn
                    .get_image(
                        xproto::ImageFormat::Z_PIXMAP,
                        self.id,
                        self.origin.0,
                        self.origin.1,
                        self.width,
                        self.height,
                        u32::MAX,
                    )
                    .map_err(xerr)?,
            ),
        };
        let cursor = if matches!(self.scope, Scope::Displays { cursor: true, .. }) {
            xfixes::get_cursor_image(&self.conn).ok()
        } else {
            None
        };
        // Xorg may change the panning viewport without sending a layout event.
        // Pipeline its stamp with GetImage: the normal frame round trip covers both.
        let panning = match &self.scope {
            Scope::Displays { panning, .. } => panning.as_slice(),
            Scope::Window { .. } => &[],
        };
        let request = |&(crtc, stamp): &(u32, u32)| {
            randr::get_panning(&self.conn, crtc)
                .map(|cookie| (cookie, stamp))
                .map_err(xerr)
        };
        let first = panning.first().map(request).transpose()?;
        let others = panning
            .iter()
            .skip(1)
            .map(request)
            .collect::<Result<Vec<_>, _>>()?;
        let mut pixels = match image {
            Image::Shared(cookie) => {
                if cookie.reply().map_err(xerr)?.size as usize != len {
                    return Err("Unexpected X11 frame length.".into());
                }
                read_shm_frame(&shared.as_ref().unwrap().file, len)?
            }
            Image::Socket(cookie) => cookie.reply().map_err(xerr)?.data,
        };
        drop(shared);
        let cursor = cursor.and_then(|c| c.reply().ok());
        for (cookie, stamp) in first.into_iter().chain(others) {
            let p = cookie.reply().map_err(xerr)?;
            if p.status != randr::SetConfig::SUCCESS
                || p.timestamp != stamp
                || p.width != 0
                || p.height != 0
            {
                *self.invalid.lock().unwrap() =
                    Some("The display layout changed. Select the display again.");
            }
        }
        // The replies order any layout invalidation ahead of this frame,
        // including changes between a preview request and its actual capture.
        self.check_selection()?;
        if pixels.len() != len {
            return Err("Unexpected X11 frame length.".into());
        }
        if let Some(c) = cursor {
            self.draw_cursor(&mut pixels, &c);
        }
        if let Scope::Displays { gaps, .. } = &self.scope {
            for (rows, bytes) in gaps {
                for y in rows.clone() {
                    let row = y * usize::from(self.width) * 4;
                    pixels[row + bytes.start..row + bytes.end].fill(0);
                }
            }
        }
        Ok(pixels)
    }

    fn draw_cursor(&self, pixels: &mut [u8], cursor: &xfixes::GetCursorImageReply) {
        let x = i32::from(cursor.x) - i32::from(self.origin.0);
        let y = i32::from(cursor.y) - i32::from(self.origin.1);
        let (w, h) = (i32::from(self.width), i32::from(self.height));
        if x < 0 || x >= w || y < 0 || y >= h {
            return;
        }
        let (left, top) = (x - i32::from(cursor.xhot), y - i32::from(cursor.yhot));
        for cy in 0.max(-top)..i32::from(cursor.height).min(h - top) {
            for cx in 0.max(-left)..i32::from(cursor.width).min(w - left) {
                let argb =
                    cursor.cursor_image[cy as usize * usize::from(cursor.width) + cx as usize];
                let [b, g, r, a] = argb.to_le_bytes(); // XFixes returns premultiplied ARGB.
                let offset =
                    (((top + cy) as usize * self.width as usize) + (left + cx) as usize) * 4;
                for (color, dst) in [b, g, r].into_iter().zip(&mut pixels[offset..offset + 3]) {
                    *dst = (u16::from(color) + u16::from(*dst) * u16::from(255 - a) / 255).min(255)
                        as u8;
                }
            }
        }
    }
}

// A root framebuffer can contain windows in the gaps between outputs. Build
// a mask once per selection; a rectangular arrangement has no per-frame clears.
fn framebuffer_gaps(
    monitors: &[Monitor],
    left: i16,
    top: i16,
    width: u16,
) -> Vec<(std::ops::Range<usize>, std::ops::Range<usize>)> {
    if monitors.len() == 1 {
        return Vec::new();
    }
    let mut edges = Vec::new();
    for m in monitors {
        let y = usize::from((m.y - top) as u16);
        edges.extend([y, y + usize::from(m.height)]);
    }
    edges.sort_unstable();
    edges.dedup();
    let mut gaps = Vec::new();
    for band in edges.windows(2) {
        let start = band[0];
        let mut spans: Vec<_> = monitors
            .iter()
            .filter_map(|m| {
                let y = usize::from((m.y - top) as u16);
                (y <= start && start < y + usize::from(m.height)).then(|| {
                    let x = usize::from((m.x - left) as u16);
                    (x, x + usize::from(m.width))
                })
            })
            .collect();
        spans.sort_unstable();
        let mut x = 0;
        for (from, to) in spans
            .into_iter()
            .chain(std::iter::once((width.into(), width.into())))
        {
            if x < from {
                gaps.push((start..band[1], x * 4..from * 4));
            }
            x = x.max(to);
        }
    }
    gaps
}

#[cfg(test)]
mod tests {
    use super::*;
    use x11rb::{COPY_DEPTH_FROM_PARENT, COPY_FROM_PARENT};

    #[tokio::test]
    #[ignore = "requires a disposable Wayland compositor, a real ScreenCast portal and a changing scene"]
    async fn damage_driven_portal_frames_reach_the_encoder() {
        use crate::capture::{Config, Stream};
        use std::time::Duration;
        assert!(std::env::var_os("WAYLAND_DISPLAY").is_some());
        let source = sources()
            .await
            .unwrap()
            .into_iter()
            .find(|s| s.kind() == SourceKind::Display)
            .expect("portal must expose its supported display type")
            .select()
            .await
            .unwrap();
        assert_eq!(source.kind(), SourceKind::Display);
        let config = Config {
            codec: crate::video_codec::VideoCodec::H264,
            limit: Some(Dimensions {
                width: 803,
                height: 603,
            }),
            fps: 60,
            bitrate_bps: 2_000_000,
        };
        tokio::time::timeout(Duration::from_secs(12), async {
            let mut stream = Stream::start(source, config).await.unwrap();
            let (width, height) = stream.dimensions();
            assert!(width <= 803 && height <= 603 && width % 2 == 0 && height % 2 == 0);
            for _ in 0..4 {
                assert!(!stream.next_frame().await.unwrap().annex_b.is_empty());
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    #[ignore = "requires a disposable Wayland compositor with an active ScreenCast portal"]
    async fn preview_uses_the_already_selected_wayland_node() {
        assert!(std::env::var_os("WAYLAND_DISPLAY").is_some());
        let source = portal(SourceKind::Display, false).await.unwrap();
        let image = tokio::task::spawn_blocking(move || crate::capture::thumbnail(&source))
            .await
            .unwrap()
            .expect("a single frame from this portal session");
        assert_eq!(
            image.dimensions(),
            (crate::preview::WIDTH, crate::preview::HEIGHT)
        );
        assert!(image.pixels().any(|pixel| pixel != image.get_pixel(0, 0)));
    }

    fn solid_window(conn: &RustConnection, root: u32, size: (u16, u16), color: u32) -> u32 {
        let id = conn.generate_id().unwrap();
        conn.create_window(
            COPY_DEPTH_FROM_PARENT,
            id,
            root,
            20,
            20,
            size.0,
            size.1,
            0,
            xproto::WindowClass::INPUT_OUTPUT,
            COPY_FROM_PARENT,
            &xproto::CreateWindowAux::new().background_pixel(color),
        )
        .unwrap()
        .check()
        .unwrap();
        conn.map_window(id).unwrap().check().unwrap();
        id
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "requires isolated Xorg with 800x600 outputs at (0,0) and (800,100)"]
    async fn entire_screen_captures_both_outputs_masks_gaps_and_embeds_the_pointer() {
        use crate::capture::{Config, Stream};
        let (conn, idx) = x11rb::connect(None).unwrap();
        let root = conn.setup().roots[idx].root;
        let (monitors, complete) = monitors(&conn, root).unwrap();
        assert!(complete);
        assert_eq!(monitors.len(), 2);
        // The magenta window deliberately covers both inaccessible regions of
        // the root. Neither the stream input nor its thumbnail may show it.
        for (size, x, y, color) in [
            ((1600, 700), 0, 0, 0xff00ff),
            ((800, 600), 0, 0, 0xff0000),
            ((800, 600), 800, 100, 0x203050),
        ] {
            let id = solid_window(&conn, root, size, color);
            conn.configure_window(id, &xproto::ConfigureWindowAux::new().x(x).y(y))
                .unwrap()
                .check()
                .unwrap();
        }
        conn.warp_pointer(x11rb::NONE, root, 0, 0, 0, 0, 900, 150)
            .unwrap()
            .check()
            .unwrap();
        let source = x_sources()
            .unwrap()
            .into_iter()
            .find(|s| s.label() == "Entire Screen")
            .unwrap()
            .select()
            .await
            .unwrap();
        let Item::Drawable(d) = &source.item else {
            panic!("expected selected X11 desktop")
        };
        let raw = d.grab().unwrap();
        assert_eq!((d.width, d.height), (1600, 700));
        let pixel = |x: usize, y: usize| &raw[(y * 1600 + x) * 4..][..3];
        assert_eq!(pixel(10, 10), [0, 0, 255]);
        assert_eq!(pixel(1500, 600), [0x50, 0x30, 0x20]);
        assert_eq!(pixel(1550, 50), [0, 0, 0]);
        assert_eq!(pixel(100, 650), [0, 0, 0]);
        assert!((120..180).any(|y| (870..930).any(|x| pixel(x, y) != [0x50, 0x30, 0x20])));
        let thumb = tokio::task::block_in_place(|| crate::capture::thumbnail(&source)).unwrap();
        assert_eq!(thumb.dimensions(), (256, 112));
        for (x, y, color) in [
            (10, 10, [255, 0, 0]),
            (240, 100, [0x20, 0x30, 0x50]),
            (245, 5, [0; 3]),
            (10, 106, [0; 3]),
        ] {
            assert_eq!(thumb.get_pixel(x, y).0, color);
        }
        let mut stream = Stream::start(
            source,
            Config {
                codec: crate::video_codec::VideoCodec::H264,
                limit: Some(Dimensions::HD),
                fps: 30,
                bitrate_bps: 4_000_000,
            },
        )
        .await
        .unwrap();
        assert_eq!(stream.dimensions(), (1280, 560));
        let mut decoder = openh264::decoder::Decoder::new().unwrap();
        let mut rgb = vec![0; 1280 * 560 * 3];
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let packet = stream.next_frame().await.unwrap();
                if let Some(frame) = decoder.decode(&packet.annex_b).unwrap() {
                    frame.write_rgb8(&mut rgb);
                    break;
                }
            }
        })
        .await
        .unwrap();
        for (x, y, color) in [
            (40, 40, [255, 0, 0]),
            (1100, 500, [0x20, 0x30, 0x50]),
            (1130, 30, [0; 3]),
            (50, 535, [0; 3]),
        ] {
            let p = &rgb[(y * 1280 + x) * 3..][..3];
            assert!(
                p.iter().zip(color).all(|(&a, b)| a.abs_diff(b) < 12),
                "encoded pixel {x},{y}: {p:?}"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "requires an isolated Xorg dummy server with DUMMY0 and DUMMY1 side by side"]
    async fn randr_capture_crops_one_output_and_invalidates_after_reconfiguration() {
        use crate::capture::{Config, Stream};
        let (conn, idx) = x11rb::connect(None).unwrap();
        let root = conn.setup().roots[idx].root;
        let (tiles, complete) = monitors(&conn, root).unwrap();
        assert!(complete);
        assert_eq!(tiles.len(), 2);
        assert_eq!(tiles[0].name, "DUMMY0");
        let right = tiles.into_iter().find(|m| m.name == "DUMMY1").unwrap();
        assert_eq!(
            (right.x, right.y, right.width, right.height),
            (800, 0, 800, 600)
        );
        for (x, color) in [(0, 0xff0000), (800, 0x203050)] {
            let id = solid_window(&conn, root, (800, 600), color);
            conn.configure_window(id, &xproto::ConfigureWindowAux::new().x(x).y(0))
                .unwrap()
                .check()
                .unwrap();
        }
        conn.warp_pointer(x11rb::NONE, root, 0, 0, 0, 0, 10, 10)
            .unwrap()
            .check()
            .unwrap();
        let source = x_sources()
            .unwrap()
            .into_iter()
            .find(|s| matches!(&s.item, Item::Monitor(m) if *m == right))
            .unwrap()
            .select()
            .await
            .unwrap();
        let Item::Drawable(d) = &source.item else {
            panic!("expected a selected monitor");
        };
        let pixels = d.grab().unwrap();
        assert_eq!(pixels.len(), 800 * 600 * 4);
        assert!(
            pixels
                .as_chunks::<4>()
                .0
                .iter()
                .all(|p| p[..3] == [0x50, 0x30, 0x20])
        );
        conn.warp_pointer(x11rb::NONE, root, 0, 0, 0, 0, right.x + 50, 50)
            .unwrap()
            .check()
            .unwrap();
        let visible_cursor = d.grab().unwrap();
        assert!(
            visible_cursor
                .as_chunks::<4>()
                .0
                .iter()
                .any(|p| p[..3] != [0x50, 0x30, 0x20])
        );
        conn.warp_pointer(x11rb::NONE, root, 0, 0, 0, 0, 10, 10)
            .unwrap()
            .check()
            .unwrap();
        let thumb = tokio::task::block_in_place(|| crate::capture::thumbnail(&source)).unwrap();
        assert_eq!(thumb.dimensions(), (192, 144));
        assert!(thumb.pixels().all(|p| p.0 == [0x20, 0x30, 0x50]));
        let mut stream = Stream::start(
            source.clone(),
            Config {
                codec: crate::video_codec::VideoCodec::H264,
                limit: Some(Dimensions::HD),
                fps: 30,
                bitrate_bps: 2_000_000,
            },
        )
        .await
        .unwrap();
        assert_eq!(stream.dimensions(), (800, 600));
        assert!(!stream.next_frame().await.unwrap().annex_b.is_empty());
        let resources = randr::get_screen_resources_current(&conn, root)
            .unwrap()
            .reply()
            .unwrap();
        let before = randr::get_crtc_info(&conn, right.crtc, resources.config_timestamp)
            .unwrap()
            .reply()
            .unwrap();
        // Moving the selected output onto the other display keeps its original crop
        // readable: only the RandR notification can prevent disclosure here.
        let changed = randr::set_crtc_config(
            &conn,
            right.crtc,
            0,
            resources.config_timestamp,
            0,
            0,
            before.mode,
            before.rotation,
            &before.outputs,
        )
        .unwrap()
        .reply()
        .unwrap();
        assert_eq!(changed.status, randr::SetConfig::SUCCESS);
        let restored = randr::set_crtc_config(
            &conn,
            right.crtc,
            0,
            resources.config_timestamp,
            before.x,
            before.y,
            before.mode,
            before.rotation,
            &before.outputs,
        )
        .unwrap()
        .reply()
        .unwrap();
        assert_eq!(restored.status, randr::SetConfig::SUCCESS);
        assert!(d.grab().is_err());
        assert!(crate::capture::thumbnail(&source).is_none());
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while stream.next_frame().await.is_ok() {}
        })
        .await
        .unwrap();
        assert!(d.grab().is_err());

        let fresh = monitors(&conn, root)
            .unwrap()
            .0
            .into_iter()
            .find(|m| m.crtc == right.crtc)
            .unwrap();
        conn.warp_pointer(x11rb::NONE, root, 0, 0, 0, 0, right.x + 100, 100)
            .unwrap()
            .check()
            .unwrap();
        let capture = Drawable::displays(&[fresh], false).unwrap();
        assert!(capture.grab().is_ok());
        // SetPanning alone need not emit a CRTC event. Restore the original
        // topology before the next read so stale region reuse would succeed.
        for (left, width, height) in [(0, 1600, 600), (0, 0, 0)] {
            let p = randr::set_panning(
                &conn, right.crtc, 0, left, 0, width, height, 0, 0, 0, 0, 0, 0, 0, 0,
            )
            .unwrap()
            .reply()
            .unwrap();
            assert_eq!(p.status, randr::SetConfig::SUCCESS);
        }
        assert!(capture.grab().is_err());
    }

    #[test]
    fn shared_memory_reads_from_start_and_rejects_truncated_pixels() {
        use std::io::Write;
        let mut file = tempfile::tempfile().unwrap();
        let pixels = [0x9a, 0x67, 0x25, 0, 0x12, 0x34, 0x56, 0];
        file.write_all(&pixels).unwrap();
        assert_eq!(read_shm_frame(&file, pixels.len()).unwrap(), pixels);
        assert_eq!(read_shm_frame(&file, 4).unwrap(), &pixels[..4]);
        file.set_len(4).unwrap();
        assert!(read_shm_frame(&file, pixels.len()).is_err());
    }

    #[test]
    #[ignore = "requires local Xvfb with MIT-SHM 1.2 and XComposite"]
    fn shared_memory_and_socket_copy_the_same_window_pixels() {
        let (conn, idx) = x11rb::connect(None).unwrap();
        let window = solid_window(&conn, conn.setup().roots[idx].root, (63, 47), 0x25679a);
        let mut capture = Drawable::window(window, None).unwrap();
        assert!(capture.shm.is_some());
        conn.clear_area(false, window, 0, 0, 0, 0)
            .unwrap()
            .check()
            .unwrap();
        let shared = capture.grab().unwrap();
        assert_eq!(&shared[..3], &[0x9a, 0x67, 0x25]);
        capture.shm = None;
        assert_eq!(capture.grab().unwrap(), shared);
    }

    #[test]
    #[ignore = "run against a disposable X server under xvfb-run -a"]
    fn occluding_and_destroying_a_window_cannot_expose_the_desktop() {
        let (conn, idx) = x11rb::connect(None).unwrap();
        let screen = &conn.setup().roots[idx];
        let selected = solid_window(&conn, screen.root, (64, 48), 0xff0000);
        let capture = Drawable::window(selected, None).unwrap();
        conn.clear_area(false, selected, 0, 0, 0, 0)
            .unwrap()
            .check()
            .unwrap();
        let _occluder = solid_window(&conn, screen.root, (64, 48), 0x00ff00);
        let desktop = conn
            .get_image(
                xproto::ImageFormat::Z_PIXMAP,
                screen.root,
                25,
                25,
                1,
                1,
                u32::MAX,
            )
            .unwrap()
            .reply()
            .unwrap()
            .data;
        assert_eq!(&desktop[..3], &[0, 255, 0]);
        assert_eq!(&capture.grab().unwrap()[..3], &[0, 0, 255]);
        conn.destroy_window(selected).unwrap().check().unwrap();
        assert!(capture.grab().is_err());
        assert!(
            capture.grab().is_err(),
            "a later reader saw pixels from an invalidated selection"
        );
    }
    #[tokio::test]
    #[ignore = "run under xvfb-run -a with XComposite and GStreamer base plug-ins"]
    async fn preview_reads_only_the_named_pixmap_and_expires_with_it() {
        use crate::{
            direct::{self, DirectHost, HostIdentity, Identity},
            preview::SourcePreview,
        };
        let (conn, idx) = x11rb::connect(None).unwrap();
        let root = conn.setup().roots[idx].root;
        let selected = solid_window(&conn, root, (180, 320), 0x25679a);
        let source = Source {
            label: "private test window".into(),
            item: Item::Drawable(Arc::new(Drawable::window(selected, None).unwrap())),
        };
        conn.clear_area(false, selected, 0, 0, 0, 0)
            .unwrap()
            .check()
            .unwrap();
        let _occluder = solid_window(&conn, root, (180, 320), 0xff0000);
        let dir = tempfile::tempdir().unwrap();
        let identity = Identity {
            name: "Preview QA".into(),
        };
        let provider = Arc::new(SourcePreview::new(
            Some(source.clone()),
            crate::preview::DEFAULT_MINUTES,
        ));
        let identity_store =
            HostIdentity::load(dir.path(), identity.clone(), Some(provider)).unwrap();
        let host = DirectHost::listen(
            "127.0.0.1:0".parse().unwrap(),
            "offer".into(),
            Some(identity_store),
        )
        .await
        .unwrap();
        let address = host.local_addr();
        assert!(
            direct::legacy_preview(address, host.pairing_code())
                .await
                .is_err()
        );
        let request = uuid::Uuid::new_v4();
        assert!(
            direct::pair(address, host.pairing_code(), request, &identity)
                .await
                .unwrap()
                .is_none()
        );
        host.approve_request(address.ip(), host.requests()[0].id)
            .unwrap();
        let paired = direct::pair(address, host.pairing_code(), request, &identity)
            .await
            .unwrap()
            .unwrap();
        let png = direct::legacy_preview(address, &paired.credential)
            .await
            .unwrap()
            .expect("authorized window preview");
        let image = image::load_from_memory_with_format(&png, image::ImageFormat::Png)
            .unwrap()
            .into_rgb8();
        assert_eq!(image.dimensions(), (81, 144)); // exercises padded RGB rows
        assert_eq!(image.get_pixel(40, 72).0, [0x25, 0x67, 0x9a]);
        assert_eq!(image.get_pixel(80, 143).0, [0x25, 0x67, 0x9a]);
        conn.destroy_window(selected).unwrap().check().unwrap();
        assert!(crate::capture::thumbnail(&source).is_none());
        host.stop().await;
        assert!(
            direct::legacy_preview(address, &paired.credential)
                .await
                .is_err()
        );
    }
}
