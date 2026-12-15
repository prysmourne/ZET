mod cards;
mod clients;
mod dialogs;
mod pages;
mod region;
mod settings;
mod style;

use crate::{
    address_book::{self, Computer, Edit},
    capture, direct,
    direct_sdp::ClientVideo,
    display_modes::{self, SharedModes},
    host::{Host, HostOptions, HostPhase, HostSnapshot},
    preview::{Gallery, SourcePreview},
    resolution::{Dimensions, Resolution},
    session::Session,
};
use eframe::egui::{self, Color32, Context, TextureHandle, Ui};
#[cfg(not(target_os = "macos"))]
pub(crate) use style::font_definitions as player_fonts;

use clients::ClientSession;
use settings::Settings;
use std::{
    collections::{HashMap, HashSet},
    future::Future,
    net::SocketAddr,
    path::PathBuf,
    sync::{Arc, mpsc},
    time::{Duration, Instant},
};
use uuid::Uuid;

struct Job<T> {
    result: mpsc::Receiver<Result<T, String>>,
    task: tokio::task::JoinHandle<()>,
}
impl<T: Send + 'static> Job<T> {
    fn start(
        ctx: &Context,
        work: impl Future<Output = Result<T, String>> + Send + 'static,
    ) -> Self {
        let (tx, result) = mpsc::channel();
        let repaint = ctx.clone();
        let task = tokio::spawn(async move {
            let _ = tx.send(work.await);
            repaint.request_repaint();
        });
        Self { result, task }
    }
}
impl<T> Drop for Job<T> {
    fn drop(&mut self) {
        self.task.abort();
    }
}
fn finished<T>(job: &mut Option<Job<T>>) -> Option<Result<T, String>> {
    match job.as_ref()?.result.try_recv() {
        Ok(v) => {
            job.take();
            Some(v)
        }
        Err(mpsc::TryRecvError::Empty) => None,
        Err(mpsc::TryRecvError::Disconnected) => {
            job.take();
            Some(Err("The operation was interrupted.".into()))
        }
    }
}
fn repaint_on_completion(ctx: &Context, mut end: tokio::sync::watch::Receiver<bool>) {
    let repaint = ctx.clone();
    tokio::spawn(async move {
        let _ = end.wait_for(|done| *done).await;
        repaint.request_repaint();
    });
}
async fn edit_book(edit: Edit) -> Result<Vec<Computer>, String> {
    tokio::task::spawn_blocking(move || {
        address_book::update(&address_book::directory()?, edit).map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}
fn downloads() -> Result<PathBuf, String> {
    let d = directories::UserDirs::new().ok_or("Could not locate the Downloads directory.")?;
    Ok(d.download_dir()
        .map_or_else(|| d.home_dir().join("Downloads"), PathBuf::from))
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Client,
    Host,
    Settings,
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum ExitState {
    Running,
    Stopping,
    Unsaved,
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Demonstration,
    Remote,
}
impl Mode {
    fn label(self) -> &'static str {
        match self {
            Self::Demonstration => "Demonstration",
            Self::Remote => "Remote Access",
        }
    }
}
#[derive(Clone)]
struct HostLaunch {
    source: capture::Source,
    options: HostOptions,
    identity: direct::Identity,
    mode: Mode,
    previews: Arc<SourcePreview>,
}
impl HostLaunch {
    fn start(&self, ctx: &Context) -> Result<Host, String> {
        let host = Host::start_named(
            self.source.clone(),
            self.options.clone(),
            self.identity.clone(),
            self.mode == Mode::Remote,
            self.previews.clone(),
        )?;
        repaint_on_completion(ctx, host.completion());
        Ok(host)
    }
}
#[derive(Default)]
struct AddPc {
    address: String,
    key: String,
    request: Option<(tokio::sync::watch::Receiver<Option<SocketAddr>>, Uuid)>,
    pairing: Option<Job<Computer>>,
    approved: Option<Computer>,
    saving: Option<Job<Vec<Computer>>>,
    error: Option<String>,
    focus_field: bool,
}
struct SourcePicker {
    category: capture::SourceKind,
    system_audio: [bool; 3],
    items: Vec<capture::Source>,
    selected: Option<usize>,
    listing: Option<Job<Vec<capture::Source>>>,
    selecting: Option<Job<capture::Source>>,
    error: Option<String>,
}
impl SourcePicker {
    fn progress(&self) -> &'static str {
        if self.selecting.is_none() {
            return "Finding sources…";
        }
        #[cfg(windows)]
        if self
            .selected
            .and_then(|i| self.items.get(i))
            .is_some_and(capture::Source::is_make_virtual)
        {
            return "Creating virtual display… Approve the Windows prompt. If Windows duplicates this monitor, choose Extend in Display settings.";
        }
        "Opening the selected source…"
    }

    fn share_audio(&mut self) -> &mut bool {
        let tab = match self.category {
            capture::SourceKind::Display => 0,
            capture::SourceKind::Window => 1,
            capture::SourceKind::Device => 2,
        };
        &mut self.system_audio[tab]
    }
}
enum Dialog {
    Add(AddPc),
    Source(SourcePicker),
    Forget(Computer),
}
pub struct Launcher {
    display_modes: SharedModes,
    page: Page,
    return_page: Page,
    mode: Mode,
    settings: Settings,
    draft: Settings,
    preferences: Option<Job<Settings>>,
    settings_saved: bool,
    computers: Vec<Computer>,
    book: Option<Job<Vec<Computer>>>,
    gallery: Gallery,
    regions: region::Regions,
    clients: HashMap<String, ClientSession>,
    host: Option<Host>,
    hosting: Option<HostLaunch>,
    trust_checked: HashSet<Uuid>,
    trusted: Vec<direct::TrustedDevice>,
    trust_list: Option<Job<Vec<direct::TrustedDevice>>>,
    preferred_address: Option<SocketAddr>,
    last_log: Option<PathBuf>,
    error: Option<String>,
    exit: ExitState,
    show_key: bool,
    copied: Option<Instant>,
    dialog: Option<Dialog>,
    new_dialog: bool,
    dialog_serial: u64,
    frost: Option<TextureHandle>,
    backdrop: Option<TextureHandle>,
}
impl Launcher {
    pub fn new(ctx: &Context, display_modes: SharedModes) -> Self {
        style::setup(ctx);
        Self {
            display_modes,
            page: Page::Client,
            return_page: Page::Client,
            mode: Mode::Demonstration,
            settings: Settings::default(),
            draft: Settings::default(),
            preferences: Some(Job::start(ctx, Settings::load())),
            settings_saved: false,
            computers: Vec::new(),
            book: Some(Job::start(ctx, edit_book(Edit::List))),
            gallery: Gallery::default(),
            regions: region::Regions::default(),
            clients: HashMap::new(),
            host: None,
            hosting: None,
            trust_checked: HashSet::new(),
            trusted: Vec::new(),
            trust_list: None,
            preferred_address: None,
            last_log: None,
            error: None,
            exit: ExitState::Running,
            show_key: false,
            copied: None,
            dialog: None,
            new_dialog: false,
            dialog_serial: 0,
            frost: None,
            backdrop: None,
        }
    }
    fn switch(&mut self, ctx: &Context, page: Page) {
        if page == Page::Settings && self.page != Page::Settings {
            self.return_page = self.page;
            self.display_modes.borrow_mut().request(ctx, true);
            if self.trust_list.is_none() {
                self.trust_list = Some(Job::start(ctx, direct::trusted_devices()));
            }
        }
        self.page = page;
        self.error = None;
        self.show_key = false;
    }
    fn open_dialog(&mut self, ctx: &Context, dialog: Dialog) {
        self.dialog = Some(dialog);
        self.error = None;
        self.frost = None;
        self.new_dialog = true;
        self.dialog_serial = self.dialog_serial.wrapping_add(1);
        ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(egui::UserData::new(
            self.dialog_serial,
        )));
        ctx.request_repaint();
    }
    fn open_add(&mut self, ctx: &Context) {
        self.open_dialog(
            ctx,
            Dialog::Add(AddPc {
                focus_field: true,
                ..Default::default()
            }),
        );
    }
    fn open_source(&mut self, ctx: &Context) {
        let state = SourcePicker {
            category: capture::SourceKind::Display,
            system_audio: [true, false, false],
            listing: Some(Job::start(ctx, capture::sources())),
            items: Vec::new(),
            selected: None,
            selecting: None,
            error: None,
        };
        self.open_dialog(ctx, Dialog::Source(state));
    }
    fn start_host(
        &mut self,
        ctx: &Context,
        source: capture::Source,
        system_audio: bool,
    ) -> Result<(), String> {
        let s = &self.settings;
        let previews = Arc::new(SourcePreview::new(
            s.share_previews.then(|| source.clone()),
            s.host_preview_minutes,
        ));
        let launch = HostLaunch {
            source,
            options: HostOptions {
                // A pre-0.6.3 viewer cannot request a size. Preserve its known presets.
                limit: Some(if s.resolution == Resolution::Fixed(Dimensions::HD) {
                    Dimensions::HD
                } else {
                    Dimensions::FULL_HD
                }),
                fps: s.host_fps,
                bitrate_mbps: s.bitrate,
                game: s.game,
                system_audio,
                bind: s.endpoint()?,
                port_mapping: s.port_mapping,
            },
            identity: s.identity(),
            mode: self.mode,
            previews,
        };
        self.host = Some(launch.start(ctx)?);
        self.exit = ExitState::Running;
        self.hosting = Some(launch);
        self.preferred_address = None;
        self.trust_checked.clear();
        self.show_key = false;
        self.draft.share_previews = s.share_previews;
        self.last_log = None;
        Ok(())
    }
    fn stop_host(&mut self) {
        self.hosting = None;
        self.trust_checked.clear();
        self.show_key = false;
        if let Some(h) = &self.host {
            h.stop();
        }
    }
    fn poll(&mut self, ctx: &Context) {
        if let Some(result) = finished(&mut self.trust_list) {
            match result {
                Ok(devices) => self.trusted = devices,
                Err(e) => self.error = Some(e),
            }
        }
        if let Some(result) = finished(&mut self.book) {
            match result {
                Ok(pcs) => self.set_computers(pcs),
                Err(e) => self.error = Some(e),
            }
        }
        self.poll_clients(ctx);
        if let Some(result) = finished(&mut self.preferences) {
            match result {
                Ok(p) => {
                    #[cfg(target_os = "macos")]
                    let p = p.with_video_support(
                        crate::player::Player::metalfx_supported,
                        crate::player::Player::frame_generation_supported,
                    );
                    if let Some(host) = &self.hosting {
                        host.previews.set_interval(p.host_preview_minutes);
                    }
                    if self.settings.show_debug_info != p.show_debug_info {
                        for client in self.clients.values() {
                            client.session.set_debug_info(p.show_debug_info);
                        }
                    }
                    if self.settings.vsync != p.vsync {
                        for client in self.clients.values() {
                            client.session.set_vsync(p.vsync);
                        }
                    }
                    #[cfg(target_os = "macos")]
                    if self.settings.metalfx != p.metalfx
                        || self.settings.frame_generation != p.frame_generation
                    {
                        for client in self.clients.values() {
                            client
                                .session
                                .set_video_effects(p.metalfx, p.frame_generation);
                        }
                    }
                    self.draft = p.clone();
                    self.settings = p;
                    if !self.settings.lookup_region {
                        self.regions = Default::default();
                    }
                }
                Err(e) => {
                    self.settings_saved = false;
                    self.error = Some(e);
                }
            }
        }
        if let Some(h) = &self.host
            && *h.completion().borrow()
        {
            let s = h.snapshot();
            if !s.recording {
                self.last_log = s.saved_log.clone().or(self.last_log.take());
                self.host.take();
                if s.phase == HostPhase::Failed {
                    self.error = Some(s.message.clone());
                }
                if let (Some(config), Some(bound)) = (&mut self.hosting, s.bound)
                    && self.exit != ExitState::Stopping
                {
                    // Keep saved clients reachable when the OS selected the port for this host.
                    config.options.bind = bound;
                    match config.start(ctx) {
                        Ok(h) => self.host = Some(h),
                        Err(e) => {
                            self.error = Some(e);
                            self.hosting = None;
                        }
                    }
                } else {
                    self.hosting = None;
                }
                self.show_key = false;
            }
        }
        if self.dialog.is_some() && self.frost.is_none() {
            let frame = ctx.input(|i| {
                i.events.iter().find_map(|event| {
                    if let egui::Event::Screenshot {
                        user_data, image, ..
                    } = event
                        && user_data.data.as_ref()?.downcast_ref::<u64>()
                            == Some(&self.dialog_serial)
                    {
                        Some(image.clone())
                    } else {
                        None
                    }
                })
            });
            if let Some(frame) = frame {
                self.frost = Some(style::blurred(ctx, &frame));
            }
        }
    }
    fn busy(&self) -> bool {
        self.clients.values().any(ClientSession::busy)
            || self
                .host
                .as_ref()
                .is_some_and(|s| !*s.completion().borrow())
    }
    fn stop(&mut self) {
        if let Some(Dialog::Add(a)) = self.dialog.take() {
            dialogs::cancel_request(&a);
        }
        self.stop_host();
        for client in self.clients.values_mut() {
            client.disconnect();
        }
    }
    fn closing_frame(&mut self, ctx: &Context) -> bool {
        let requested = ctx.input(|i| i.viewport().close_requested());
        if !requested && self.exit != ExitState::Stopping {
            return false;
        }
        if requested {
            egui::Popup::close_all(ctx);
        }
        if self.busy() {
            if self.exit != ExitState::Stopping {
                self.exit = ExitState::Stopping;
                self.stop();
            }
            if requested {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            }
            ctx.request_repaint_after(Duration::from_millis(180));
            return true;
        }
        let client_log = self
            .clients
            .values()
            .any(|c| c.session.inspect(|s| s.recording));
        let host_log = self.host.as_ref().is_some_and(|h| h.snapshot().recording);
        self.finish_close(ctx, requested, client_log, host_log)
    }

    fn finish_close(
        &mut self,
        ctx: &Context,
        requested: bool,
        client_log: bool,
        host_log: bool,
    ) -> bool {
        if self.exit != ExitState::Unsaved && (client_log || host_log) {
            // The streams have stopped, but a failed autosave still owns the
            // log. Keep Retry save reachable before the user chooses to exit.
            self.stop();
            self.exit = ExitState::Unsaved;
            self.switch(ctx, if host_log { Page::Host } else { Page::Client });
            let retry = match (client_log, host_log) {
                (true, true) => {
                    "Stop and save on Host and Retry save on the affected computer cards"
                }
                (_, true) => "Stop and save on Host",
                _ => "Retry save on the affected computer cards",
            };
            self.error = Some(format!(
                "Statistics could not be saved. Choose {retry}, or close Zet again to discard unsaved logs."
            ));
            if requested {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            }
            return false;
        } else if !requested {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        true
    }

    fn navigation(&mut self, ui: &mut Ui) {
        let small = ui.available_width() < 580.;
        ui.horizontal_centered(|ui| {
            if small {
                ui.spacing_mut().item_spacing.x = 5.;
            }
            ui.label(
                egui::RichText::new("Zet")
                    .font(style::bold(25.))
                    .color(style::TEXT),
            );
            ui.add_space(if small { 0. } else { 9. });
            style::separator(ui);
            ui.add_space(if small { 0. } else { 7. });
            for (page, icon, name) in [
                (Page::Client, style::Icon::Computer, "Client"),
                (Page::Host, style::Icon::Server, "Host"),
            ] {
                if style::tab(ui, icon, name, self.page == page, true).clicked() {
                    self.switch(ui.ctx(), page);
                }
            }
            style::tab(ui, style::Icon::Groups, "Groups", false, false)
                .on_hover_text("Groups are coming later");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let inset = if small { 8. } else { 16. };
                ui.add_space(inset);
                ui.spacing_mut().item_spacing.x = inset;
                if style::icon_button(
                    ui,
                    style::Icon::Settings,
                    "Settings",
                    self.page == Page::Settings,
                )
                .clicked()
                {
                    let next = if self.page == Page::Settings {
                        self.return_page
                    } else {
                        Page::Settings
                    };
                    self.switch(ui.ctx(), next);
                }
                style::separator(ui);
            });
        });
    }
}
impl eframe::App for Launcher {
    fn update(&mut self, ctx: &Context, _frame: &mut eframe::Frame) {
        self.poll(ctx);
        if self.closing_frame(ctx) {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.centered_and_justified(|ui| ui.label("Closing Zet…"));
            });
            return;
        }
        // A handshake may finish while the cards are drawn.
        let connecting = self.clients.values().any(ClientSession::connecting);
        egui::TopBottomPanel::top("navigation")
            .exact_height(64.)
            .frame(
                egui::Frame::new()
                    .fill(style::BAR)
                    .inner_margin(egui::Margin {
                        left: if ctx.content_rect().width() < 580. {
                            12
                        } else {
                            24
                        },
                        ..egui::Margin::ZERO
                    })
                    .stroke((1., style::LINE)),
            )
            .show(ctx, |ui| self.navigation(ui));
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(style::BG))
            .show(ctx, |ui| {
                style::gradient(ui.painter(), ui.max_rect());
                if let Some(e) = self.error.clone() {
                    egui::Frame::new()
                        .fill(style::DANGER_BG)
                        .inner_margin(egui::Margin::symmetric(15, 6))
                        .show(ui, |ui| {
                            ui.horizontal_wrapped(|ui| {
                                if style::icon_button(
                                    ui,
                                    style::Icon::Close,
                                    "Dismiss message",
                                    false,
                                )
                                .clicked()
                                {
                                    self.error = None;
                                }
                                ui.colored_label(style::DANGER, e);
                            });
                        });
                }
                match self.page {
                    Page::Client => self.client_page(ui),
                    Page::Host => self.host_page(ui),
                    Page::Settings => self.settings_page(ui),
                }
            });
        if self.new_dialog {
            self.new_dialog = false;
            ctx.request_repaint();
        } else if self.dialog.is_some() {
            if let Some(t) = &self.frost {
                ctx.layer_painter(egui::LayerId::new(
                    egui::Order::Middle,
                    egui::Id::new("dialog-backdrop"),
                ))
                .image(
                    t.id(),
                    ctx.content_rect(),
                    egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1., 1.)),
                    Color32::WHITE,
                );
            }
            self.draw_dialog(ctx);
        }
        // Only the Host tab displays pending requests and live statistics.
        // Completion wakes any tab so the host can immediately accept another client.
        if connecting || self.page == Page::Host && self.host.is_some() {
            ctx.request_repaint_after(Duration::from_millis(180));
        }
    }
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.stop();
    }
}

#[cfg(all(test, feature = "qa", target_os = "macos"))]
mod tests {
    use super::*;

    fn repaint_delay(app: &mut Launcher, ctx: &Context) -> Duration {
        // Drain egui's immediate layout passes before checking scheduled work.
        for _ in 0..5 {
            let frame = ctx.run(egui::RawInput::default(), |ctx| {
                eframe::App::update(app, ctx, &mut eframe::Frame::_new_kittest());
            });
            let delay = frame.viewport_output[&egui::ViewportId::ROOT].repaint_delay;
            if !delay.is_zero() {
                return delay;
            }
        }
        panic!("the launcher kept requesting immediate redraws")
    }

    async fn waiting(host: &Host) -> HostSnapshot {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let snapshot = host.snapshot();
                assert_ne!(snapshot.phase, HostPhase::Failed, "{}", snapshot.message);
                if snapshot.phase == HostPhase::Waiting {
                    return snapshot;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("host should bind its sockets")
    }

    #[tokio::test]
    #[ignore = "requires ZET_DATA_DIR set to an empty temporary directory for a loopback host"]
    async fn rearmed_host_keeps_the_os_assigned_endpoint_until_switched_off() {
        let profile = std::env::var_os("ZET_DATA_DIR").expect("provide an isolated test profile");
        assert!(std::fs::read_dir(profile).unwrap().next().is_none());
        let ctx = Context::default();
        let mut app = Launcher::new(&ctx, SharedModes::default());
        app.settings.bind = "127.0.0.1".into();
        // Exercise the OS fallback even on an otherwise idle workstation.
        let mut occupied = Vec::new();
        for port in [direct::DEFAULT_PORT, direct::FALLBACK_PORT] {
            match tokio::net::TcpListener::bind(("127.0.0.1", port)).await {
                Ok(listener) => occupied.push(listener),
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::AddrInUse | std::io::ErrorKind::PermissionDenied
                    ) => {}
                Err(e) => panic!("could not reserve test port {port}: {e}"),
            }
        }
        app.start_host(&ctx, capture::Source::synthetic(), false)
            .unwrap();
        let host = app.host.as_ref().unwrap();
        let first = waiting(host).await;
        let saved_address = first.addresses[0];
        assert_ne!(saved_address.port(), 0);
        assert!(![direct::DEFAULT_PORT, direct::FALLBACK_PORT].contains(&saved_address.port()));
        drop(occupied);

        app.switch(&ctx, Page::Host);
        assert!(repaint_delay(&mut app, &ctx) <= Duration::from_millis(180));
        app.switch(&ctx, Page::Client);
        assert_eq!(repaint_delay(&mut app, &ctx), Duration::MAX);
        let wake = Arc::new(tokio::sync::Notify::new());
        let signal = wake.clone();
        ctx.set_request_repaint_callback(move |_| signal.notify_one());
        let host = app.host.as_ref().unwrap();
        let mut done = host.completion();
        host.stop(); // The current session ends while the host toggle is still on.
        done.wait_for(|ended| *ended).await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), wake.notified())
            .await
            .expect("a hidden host must wake the launcher when it finishes");
        app.poll(&ctx);
        let next = waiting(app.host.as_ref().unwrap()).await;
        assert_eq!(next.addresses, first.addresses);
        assert_ne!(next.key, first.key);
        assert!(
            direct::pair(
                saved_address,
                &next.key,
                Uuid::new_v4(),
                &app.settings.identity()
            )
            .await
            .unwrap()
            .is_none()
        );
        app.switch(&ctx, Page::Host);
        assert!(repaint_delay(&mut app, &ctx) <= Duration::from_millis(180));

        let mut done = app.host.as_ref().unwrap().completion();
        app.stop_host();
        done.wait_for(|ended| *ended).await.unwrap();
        app.poll(&ctx);
        assert!(app.host.is_none());
    }
}
