use super::*;
use crate::direct;
use eframe::egui::{Align, Layout, Modal, ScrollArea};
use style::{action, field, secondary, section};

pub(super) fn cancel_request(a: &AddPc) {
    if let Some((endpoint, id)) = a.request.as_ref()
        && a.approved.is_none()
    {
        let mut endpoint = endpoint.clone();
        let id = *id;
        let key = a.key.trim().to_owned();
        tokio::spawn(async move {
            // If the dialog closed during authentication the pairing job is
            // aborted. Only a verified, selected port can ever receive Cancel.
            let address = endpoint
                .wait_for(Option::is_some)
                .await
                .ok()
                .and_then(|v| *v);
            if let Some(address) = address {
                let _ = direct::cancel_pair(address, &key, id).await;
            }
        });
    }
}
fn pair(ctx: &Context, a: &mut AddPc, identity: direct::Identity) -> Result<(), String> {
    let candidates = address_book::pairing_endpoints(&a.address)?;
    let key = a.key.trim().to_owned();
    if key.is_empty() {
        return Err("Enter the key shown on the host.".into());
    }
    let id = Uuid::new_v4();
    let (selected, endpoint) = tokio::sync::watch::channel(None);
    a.request = Some((endpoint, id));
    a.pairing = Some(Job::start(ctx, async move {
        let connection = direct::Authenticated::for_pair(&candidates, &key).await?;
        let address = connection.address;
        selected.send_replace(Some(address));
        let wait = async {
            let mut paired = connection.pair(id, &identity).await?;
            loop {
                if let Some(pc) = paired {
                    return Ok(Computer {
                        name: pc.name,
                        credential: Some(pc.credential),
                        address,
                    });
                }
                tokio::time::sleep(Duration::from_millis(850)).await;
                paired = direct::pair(address, &key, id, &identity).await?;
            }
        };
        let result = tokio::time::timeout(Duration::from_secs(120), wait)
            .await
            .unwrap_or_else(|_| Err("The host did not accept the request in time.".into()));
        if result.is_err() {
            let _ = tokio::time::timeout(
                Duration::from_secs(1),
                direct::cancel_pair(address, &key, id),
            )
            .await;
        }
        result
    }));
    Ok(())
}
fn footer(ui: &mut Ui, ok: &str, enabled: bool, cancel: bool) -> (bool, bool) {
    ui.add_space(9.);
    ui.allocate_ui_with_layout(
        egui::vec2(ui.available_width(), 36.0),
        Layout::right_to_left(Align::Center),
        |ui| {
            let go = ui
                .add_enabled_ui(enabled, |ui| action(ui, ok, true))
                .inner
                .clicked();
            let back = ui
                .add_enabled_ui(cancel, |ui| action(ui, "Cancel", false))
                .inner
                .clicked();
            (go, back)
        },
    )
    .inner
}
fn list_sources(
    ctx: &Context,
    kind: capture::SourceKind,
    refresh: bool,
) -> Job<Vec<capture::Source>> {
    match (kind, refresh) {
        (capture::SourceKind::Device, _) => Job::start(ctx, capture::devices()),
        #[cfg(target_os = "macos")]
        (_, true) => Job::start(ctx, capture::request_screen_sources()),
        _ => Job::start(ctx, capture::sources()),
    }
}

impl Launcher {
    pub(super) fn draw_dialog(&mut self, ctx: &Context) {
        let mut dialog = self.dialog.take().unwrap();
        let modal = Modal::new(style::modal_id())
            .frame(style::glass())
            .backdrop_color(Color32::from_black_alpha(128));
        let result = modal.show(ctx, |ui| {
            ui.set_width((ctx.content_rect().width() - 76.).clamp(220., 390.));
            match &mut dialog {
                Dialog::Add(form) => self.add_form(ui, form),
                Dialog::Source(form) => self.source_form(ui, form),
                Dialog::Forget(pc) => {
                    section(ui, "Forget computer?");
                    secondary(
                        ui,
                        format!("To add {} again, you will need a new host key.", pc.name),
                    );
                    let (go, cancel) = footer(
                        ui,
                        "Forget computer",
                        self.book.is_none() && self.can_forget(pc),
                        true,
                    );
                    if go {
                        self.book = Some(Job::start(ctx, edit_book(Edit::Remove(pc.address))));
                    }
                    go || cancel
                }
            }
        });
        let saving = matches!(&dialog, Dialog::Add(a) if a.saving.is_some());
        let mut close = result.inner || !saving && result.should_close();
        // A tab change, refresh or dismissal in this frame wins over a completed picker.
        if !close
            && let Dialog::Source(form) = &mut dialog
            && let Some(result) = finished(&mut form.selecting)
        {
            match result.and_then(|source| {
                if source.kind() != form.category {
                    return Err("The system returned a different type of source.".into());
                }
                self.start_host(ctx, source, *form.share_audio())
            }) {
                Ok(()) => close = true,
                Err(e) => form.error = Some(e),
            }
        }
        if close {
            if let Dialog::Add(form) = &dialog {
                cancel_request(form);
            }
            self.frost = None;
            ctx.request_repaint();
        } else {
            self.dialog = Some(dialog);
        }
    }

    fn save_pairing(&self, ctx: &Context, pc: &Computer) -> Result<Job<Vec<Computer>>, String> {
        if self.computers.iter().any(|old| {
            old.address == pc.address && old.credential != pc.credential && !self.can_forget(old)
        }) {
            return Err(
                "Disconnect this computer and save any recording before pairing it again.".into(),
            );
        }
        Ok(Job::start(ctx, edit_book(Edit::Save(pc.clone()))))
    }

    fn add_form(&mut self, ui: &mut Ui, form: &mut AddPc) -> bool {
        if let Some(result) = finished(&mut form.pairing) {
            form.request = None;
            match result {
                Ok(pc) => {
                    form.key.clear();
                    match self.save_pairing(ui.ctx(), &pc) {
                        Ok(job) => {
                            form.saving = Some(job);
                            form.error = None;
                        }
                        Err(e) => form.error = Some(e),
                    }
                    form.approved = Some(pc);
                }
                Err(e) => form.error = Some(e),
            }
        }
        if let Some(result) = finished(&mut form.saving) {
            match result {
                Ok(computers) => {
                    self.set_computers(computers);
                    return true;
                }
                Err(e) => form.error = Some(format!("Could not save this computer: {e}")),
            }
        }
        section(ui, "Add computer");
        ui.add_space(6.);
        let editing = form.pairing.is_none() && form.approved.is_none();
        let enter = ui
            .add_enabled_ui(editing, |ui| {
                let addr = field(ui, "IP address and port", &mut form.address, "", false);
                let key = field(ui, "Host key", &mut form.key, "", true);
                if form.focus_field {
                    addr.request_focus();
                    form.focus_field = false;
                }
                key.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter))
            })
            .inner;
        if form.pairing.is_some() {
            ui.horizontal(|ui| {
                ui.spinner();
                secondary(ui, "Waiting for the host to accept…");
            });
        }
        if let Some(e) = &form.error {
            ui.colored_label(style::DANGER, e);
        }
        let saving = form.saving.is_some();
        let label = if saving {
            "Saving…"
        } else if form.approved.is_some() {
            "Save computer"
        } else {
            "Add computer"
        };
        let (go, cancel) = footer(ui, label, form.pairing.is_none() && !saving, !saving);
        if go || enter {
            form.error = None;
            if let Some(pc) = &form.approved {
                match self.save_pairing(ui.ctx(), pc) {
                    Ok(job) => form.saving = Some(job),
                    Err(e) => form.error = Some(e),
                }
            } else if let Err(e) = pair(ui.ctx(), form, self.settings.identity()) {
                form.error = Some(e);
            }
        }
        cancel
    }

    fn source_form(&self, ui: &mut Ui, form: &mut SourcePicker) -> bool {
        use capture::SourceKind::{Device, Display, Window};
        ui.horizontal(|ui| {
            section(ui, "Choose source");
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if style::icon_button(ui, style::Icon::Refresh, "Refresh sources", false).clicked()
                {
                    form.items.clear();
                    form.selected = None;
                    form.selecting = None;
                    form.error = None;
                    form.listing = Some(list_sources(ui.ctx(), form.category, true));
                }
            });
        });
        if let Some(result) = finished(&mut form.listing) {
            match result {
                Ok(items) => form.items = items,
                Err(e) => {
                    #[cfg(windows)]
                    if form.category == Display {
                        // A headless desktop can fail enumeration before it has its first output.
                        form.items = vec![capture::Source::make_virtual()];
                    }
                    form.error = Some(e);
                }
            }
        }
        ui.add_space(6.);
        ui.horizontal(|ui| {
            for (kind, title) in [
                (Display, "Displays"),
                (Window, "Windows"),
                (Device, "Devices"),
            ] {
                let tab = ui.selectable_label(form.category == kind, title);
                style::focus(ui, &tab, 4);
                if tab.clicked() && form.category != kind {
                    if kind == Device || form.category == Device || form.error.is_some() {
                        form.items.clear();
                        form.listing = Some(list_sources(ui.ctx(), kind, false));
                    }
                    form.error = None;
                    form.category = kind;
                    form.selected = None;
                    form.selecting = None;
                }
            }
        });
        style::rule(ui);
        let height = (ui.ctx().content_rect().height() - 275.).clamp(60., 220.);
        ScrollArea::vertical()
            .id_salt(("sources", form.category))
            .max_height(height)
            .show(ui, |ui| {
                if form.listing.is_some() || form.selecting.is_some() {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
                        secondary(ui, form.progress());
                    });
                } else {
                    let mut count = 0;
                    for (index, source) in form
                        .items
                        .iter()
                        .enumerate()
                        .filter(|(_, source)| source.kind() == form.category)
                    {
                        count += 1;
                        let button =
                            egui::Button::selectable(form.selected == Some(index), source.label())
                                .min_size(egui::vec2(ui.available_width(), 29.))
                                .truncate();
                        let row = ui.add(button).on_hover_text(source.label());
                        style::focus(ui, &row, 4);
                        if row.clicked() {
                            form.selected = Some(index);
                        }
                    }
                    if count == 0 && form.error.is_none() {
                        secondary(
                            ui,
                            match form.category {
                                #[cfg(target_os = "linux")]
                                Display => "No compatible displays found. Check XRandR or enable the desktop ScreenCast portal.",
                                #[cfg(not(target_os = "linux"))]
                                Display => "No displays found.",
                                Window => "No shareable windows found.",
                                Device => "No capture devices available.",
                            },
                        );
                    }
                }
            });
        if let Some(e) = &form.error {
            ui.colored_label(style::DANGER, e);
        }
        ui.add_enabled_ui(form.selecting.is_none(), |ui| {
            ui.checkbox(form.share_audio(), "Share computer audio")
                .on_hover_text(
                    "Share sound playing on the host’s output device, including other apps.",
                );
        });
        let choice = form
            .selected
            .and_then(|i| form.items.get(i))
            .filter(|s| s.kind() == form.category);
        let (go, cancel) = footer(
            ui,
            "Start hosting",
            choice.is_some() && form.selecting.is_none(),
            true,
        );
        if go && let Some(source) = choice {
            form.error = None;
            #[cfg(windows)]
            let selection = {
                // The virtual desktop starts before a client negotiates a stream size.
                let size = match self.settings.resolution {
                    Resolution::Fixed(size) => size,
                    Resolution::Client | Resolution::Host => Dimensions::FULL_HD,
                };
                source.clone().select_for_host(size, self.settings.host_fps)
            };
            #[cfg(not(windows))]
            let selection = source.clone().select();
            form.selecting = Some(Job::start(ui.ctx(), selection));
        }
        cancel
    }
}

#[cfg(test)]
mod source_tests {
    use super::*;

    #[tokio::test]
    async fn picker_handles_failed_enumeration_and_cancels_pending_creation_on_escape() {
        let ctx = Context::default();
        let mut app = Launcher::new(&ctx, SharedModes::default());
        app.book = None;
        app.preferences = None;
        let mut listing = Job::start(&ctx, async { Err("Enumeration failed".into()) });
        (&mut listing.task).await.unwrap();
        app.dialog = Some(Dialog::Source(SourcePicker {
            category: capture::SourceKind::Display,
            system_audio: [true, false, false],
            items: Vec::new(),
            selected: None,
            listing: Some(listing),
            selecting: None,
            error: None,
        }));
        let _ = ctx.run(Default::default(), |ctx| app.draw_dialog(ctx));
        let Some(Dialog::Source(form)) = &mut app.dialog else {
            panic!("source chooser closed on enumeration error");
        };
        assert_eq!(form.error.as_deref(), Some("Enumeration failed"));
        #[cfg(windows)]
        {
            assert_eq!(form.items.len(), 1);
            assert!(form.items[0].is_make_virtual());
            assert_eq!(form.items[0].label(), "Make Virtual");
            form.selected = Some(0);
        }

        let (mut ready, preparing) = tokio::sync::oneshot::channel();
        form.selecting = Some(Job::start(&ctx, async { preparing.await.unwrap() }));
        let escape = egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        let _ = ctx.run(
            egui::RawInput {
                events: vec![escape],
                ..Default::default()
            },
            |ctx| app.draw_dialog(ctx),
        );
        assert!(app.dialog.is_none() && app.hosting.is_none());
        tokio::time::timeout(Duration::from_secs(2), ready.closed())
            .await
            .expect("dismissal should abort the pending capture selection");
    }
}

#[cfg(test)]
mod port_tests {
    use super::*;
    use crate::{direct::HostIdentity, direct_sdp::Invitation, ip_access::Binding};

    async fn until<T>(mut condition: impl FnMut() -> Option<T>) -> T {
        tokio::time::timeout(Duration::from_secs(12), async {
            loop {
                if let Some(result) = condition() {
                    return result;
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .expect("loopback operation did not finish")
    }

    async fn host(port: u16, folder: &std::path::Path) -> Binding {
        let identity = direct::Identity {
            name: "Test workstation".into(),
        };
        let offer = Invitation::new(
            Uuid::new_v4(),
            "offer",
            "v=0\r\na=ice-ufrag:test\r\na=ice-pwd:0123456789012345678901\r\n".into(),
            Default::default(),
        );
        Binding::listen(
            ([127, 0, 0, 1], port).into(),
            offer,
            Some(HostIdentity::load(folder, identity, None).unwrap()),
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    #[ignore = "requires free loopback ports 1337 and 31337 and ZET_DATA_DIR set to an empty temporary profile"]
    async fn loopback_discovery_cancels_on_the_verified_port_and_moves_the_saved_card_on_connect() {
        let dir = std::path::PathBuf::from(
            std::env::var_os("ZET_DATA_DIR").expect("set an isolated test profile"),
        );
        assert!(std::fs::read_dir(&dir).unwrap().next().is_none());
        let original = tempfile::tempdir().unwrap();
        let unrelated = tempfile::tempdir().unwrap();
        let primary = host(1337, unrelated.path()).await;
        let secondary = host(31337, original.path()).await;
        let ctx = Context::default();
        let mut app = Launcher::new(&ctx, Default::default());
        until(|| {
            app.poll(&ctx);
            (app.book.is_none() && app.preferences.is_none()).then_some(())
        })
        .await;
        app.settings.resolution = Resolution::Fixed(Dimensions::HD);
        let add = || {
            let mut form = AddPc {
                address: "127.0.0.1".into(),
                key: secondary.signaling.pairing_code().into(),
                ..Default::default()
            };
            pair(
                &ctx,
                &mut form,
                direct::Identity {
                    name: "My laptop".into(),
                },
            )
            .unwrap();
            form
        };
        let first = add();
        until(|| secondary.signaling.requests().pop()).await;
        cancel_request(&first);
        drop(first);
        until(|| secondary.signaling.requests().is_empty().then_some(())).await;
        assert!(primary.signaling.requests().is_empty());
        let mut second = add();
        let card = until(|| secondary.signaling.requests().pop()).await;
        secondary
            .signaling
            .approve_request(card.ip, card.id)
            .unwrap();
        let paired = until(|| finished(&mut second.pairing)).await.unwrap();
        assert_eq!(paired.address, secondary.signaling.local_addr());
        // Simulate a previous saved endpoint now used by a different Zet host.
        let old = host(0, unrelated.path()).await;
        let mut saved = paired.clone();
        saved.address = old.signaling.local_addr();
        app.set_computers(edit_book(Edit::Save(saved.clone())).await.unwrap());
        app.connect(&ctx, saved);
        until(|| {
            app.poll(&ctx);
            (app.computers == std::slice::from_ref(&paired)
                && !secondary.signaling.requests().is_empty())
            .then_some(())
        })
        .await;
        assert_eq!(
            address_book::update(&dir, Edit::List).unwrap(),
            std::slice::from_ref(&paired)
        );
        assert!(primary.signaling.requests().is_empty() && old.signaling.requests().is_empty());

        // A different host can now occupy the first computer's former address.
        // Even identical display names must not share a session or a Disconnect.
        let other_addr = old.signaling.local_addr();
        let other_id = Uuid::new_v4();
        let identity = app.settings.identity();
        let key = old.signaling.pairing_code();
        assert!(
            direct::pair(other_addr, key, other_id, &identity)
                .await
                .unwrap()
                .is_none()
        );
        let request = old.signaling.requests().pop().unwrap();
        old.signaling
            .approve_request(request.ip, request.id)
            .unwrap();
        let reply = direct::pair(other_addr, key, other_id, &identity)
            .await
            .unwrap()
            .unwrap();
        let other = Computer {
            name: reply.name,
            credential: Some(reply.credential),
            address: other_addr,
        };
        assert_eq!(paired.name, other.name);
        app.set_computers(edit_book(Edit::Save(other.clone())).await.unwrap());
        app.connect(&ctx, other.clone());
        until(|| (!old.signaling.requests().is_empty()).then_some(())).await;
        let first = app.client(&paired).unwrap().session.clone();
        app.connect(&ctx, paired.clone());
        assert_eq!(app.clients.len(), 2);
        assert!(Arc::ptr_eq(&first, &app.client(&paired).unwrap().session));
        assert!(!app.can_forget(&paired) && !app.can_forget(&other));
        assert!(
            app.save_pairing(
                &ctx,
                &Computer {
                    address: paired.address,
                    ..other.clone()
                }
            )
            .is_err()
        );

        app.client_mut(&paired).unwrap().disconnect();
        until(|| {
            (first.inspect(|s| s.finished) && secondary.signaling.requests().is_empty())
                .then_some(())
        })
        .await;
        assert!(app.can_forget(&paired) && !app.can_forget(&other));
        assert_eq!(old.signaling.requests().len(), 1);
        let mut close = egui::RawInput::default();
        close
            .viewports
            .get_mut(&egui::ViewportId::ROOT)
            .unwrap()
            .events
            .push(egui::ViewportEvent::Close);
        let output = ctx.run(close, |ctx| {
            eframe::App::update(&mut app, ctx, &mut eframe::Frame::_new_kittest());
        });
        assert!(
            output.viewport_output[&egui::ViewportId::ROOT]
                .commands
                .iter()
                .any(|cmd| matches!(cmd, egui::ViewportCommand::CancelClose))
        );
        assert!(app.exit == ExitState::Stopping);
        let labels = output
            .shapes
            .iter()
            .filter_map(|shape| {
                if let egui::Shape::Text(text) = &shape.shape {
                    Some(text.galley.text())
                } else {
                    None
                }
            })
            .collect::<Vec<_>>();
        assert!(labels.contains(&"Closing Zet…") && !labels.contains(&"Add computer"));
        until(|| old.signaling.requests().is_empty().then_some(())).await;
        tokio::join!(primary.close(), secondary.close(), old.close());
    }
}
