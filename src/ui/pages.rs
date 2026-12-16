use super::*;
use crate::{input::ControlStatus, port_mapping::MappingStatus};
use cards::CardAction;
use eframe::egui::{
    Align, Align2, ComboBox, DragValue, Frame, Layout, Rect, RichText, ScrollArea, Sense,
    StrokeKind, UiBuilder, Vec2, pos2, vec2,
};
use style::*;

fn margin(content: &Ui) -> egui::Margin {
    egui::Margin::symmetric(
        if content.available_width() < 650. {
            18
        } else {
            32
        },
        24,
    )
}
fn host_control_button(ui: &mut Ui, s: &HostSnapshot) -> egui::Response {
    let reason = match s.phase {
        _ if s.control => None,
        HostPhase::Connected => s.control_status.reason(),
        HostPhase::Waiting => Some("Waiting for a client to connect."),
        _ => ControlStatus::WaitingForFrame.reason(),
    };
    let label = if s.control {
        "Revoke control"
    } else {
        "Grant control"
    };
    let button = ui
        .add_enabled_ui(reason.is_none(), |ui| action(ui, label, false))
        .inner;
    if let Some(reason) = reason {
        secondary(ui, reason);
    }
    button
}
fn settings_group(ui: &mut Ui, name: &str, body: impl FnOnce(&mut Ui)) {
    section(ui, name);
    ui.add_space(3.);
    Frame::new()
        .fill(SURFACE)
        .corner_radius(8)
        .stroke((1., BORDER))
        .inner_margin(16)
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            body(ui);
        });
    ui.add_space(11.);
}
fn host_metrics(ui: &mut Ui, s: &serde_json::Value) {
    egui::Grid::new("host-stats")
        .spacing([34., 7.])
        .num_columns(2)
        .show(ui, |ui| {
            for (label, value) in crate::metrics::display_rows(s, true) {
                ui.label(RichText::new(label).color(SECONDARY));
                ui.label(RichText::new(value).monospace().color(TEXT));
                ui.end_row();
            }
        });
}
fn log_link(ui: &mut Ui, path: &std::path::Path) {
    let text = path.to_string_lossy();
    ui.horizontal_wrapped(|ui| {
        secondary(ui, "Saved log");
        ui.add(egui::Label::new(RichText::new(text.as_ref()).size(12.).color(TEXT)).wrap());
        if icon_button(ui, Icon::Copy, "Copy log path", false).clicked() {
            ui.ctx().copy_text(text.into_owned());
        }
    });
}
impl Launcher {
    pub(super) fn client_page(&mut self, ui: &mut Ui) {
        self.gallery.update(ui.ctx(), |key| {
            self.clients
                .get(key)
                .is_some_and(|client| client.session.inspect(|s| !s.finished))
        });
        let m = margin(ui);
        Frame::new().inner_margin(m).show(ui, |ui| {
            title(ui, "Computers");
            ui.add_space(14.);
            ScrollArea::vertical()
                .id_salt("computers")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    let (cols, w) = cards::grid(ui.available_width());
                    let mut hit = None;
                    let mut add = false;
                    ui.spacing_mut().item_spacing = vec2(14., 14.);
                    for row in (0..=self.computers.len()).step_by(cols) {
                        ui.horizontal_top(|ui| {
                            for n in row..(row + cols).min(self.computers.len() + 1) {
                                if let Some(pc) = self.computers.get(n) {
                                    if let Some(action) = ui
                                        .push_id(pc.address, |ui| {
                                            cards::computer(
                                                ui,
                                                w,
                                                pc,
                                                self.gallery.texture(pc.address),
                                                self.gallery.online(pc.address),
                                                self.client(pc).map(ClientSession::card),
                                            )
                                        })
                                        .inner
                                    {
                                        hit = Some((action, pc.clone()));
                                    }
                                } else if ui
                                    .add_enabled_ui(
                                        self.book.is_none() && self.preferences.is_none(),
                                        |ui| cards::add(ui, w),
                                    )
                                    .inner
                                    .clicked()
                                {
                                    add = true;
                                }
                            }
                        });
                    }
                    let ctx = ui.ctx();
                    if let Some((action, pc)) = hit {
                        match action {
                            CardAction::Connect => self.connect(ctx, pc),
                            CardAction::Disconnect => {
                                if let Some(client) = self.client_mut(&pc) {
                                    client.disconnect();
                                }
                            }
                            CardAction::Record => {
                                if let Some(client) = self.client_mut(&pc) {
                                    client.toggle_recording(ctx);
                                }
                            }
                            CardAction::Forget => self.open_dialog(ctx, Dialog::Forget(pc)),
                        }
                    } else if add {
                        self.open_add(ctx);
                    }
                });
        });
    }
    pub(super) fn host_page(&mut self, ui: &mut Ui) {
        if let Some(s) = self.host.as_ref().map(Host::snapshot) {
            self.host_active(ui, &s);
            return;
        }
        let backdrop = self
            .backdrop
            .get_or_insert_with(|| style::idle_background(ui.ctx()));
        let area = ui.available_rect_before_wrap();
        paint_texture(ui, backdrop, area);
        let size = vec2((area.width() - 48.).clamp(280., 440.), 238.);
        let r = Rect::from_center_size(area.center(), size);
        let p = ui.painter().clone();
        p.add(
            egui::epaint::Shadow {
                offset: [0, 8],
                blur: 24,
                spread: 0,
                color: Color32::from_black_alpha(102),
            }
            .as_shape(r, 12),
        );
        p.rect(
            r,
            12,
            Color32::from_rgba_unmultiplied(27, 34, 42, 202),
            (1., BORDER),
            StrokeKind::Inside,
        );
        let cx = r.center().x;
        let symbol = pos2(cx, r.top() + 38.);
        p.circle_filled(symbol, 18., SUBTLE);
        glyph(&p, symbol, 20., Icon::Server, ACCENT);
        p.text(
            pos2(cx, r.top() + 81.),
            Align2::CENTER_CENTER,
            "Make Host?",
            bold(28.),
            TEXT,
        );
        let mut switch = ui.new_child(UiBuilder::new().max_rect(Rect::from_min_size(
            pos2(cx - 56., r.top() + 108.),
            vec2(112., 38.),
        )));
        if toggle(&mut switch, false).clicked() {
            self.open_source(ui.ctx());
        }
        p.hline(
            (r.left() + 18.)..=(r.right() - 18.),
            r.bottom() - 62.,
            (1., LINE),
        );
        let mut modes = ui.new_child(
            UiBuilder::new()
                .max_rect(Rect::from_min_max(
                    pos2(r.left() + 14., r.bottom() - 55.),
                    r.max - vec2(15., 6.),
                ))
                .layout(Layout::right_to_left(Align::Center)),
        );
        ComboBox::from_id_salt("host-mode")
            .width(151.)
            .selected_text(self.mode.label())
            .show_ui(&mut modes, |ui| {
                ui.selectable_value(&mut self.mode, Mode::Demonstration, "Demonstration");
                ui.selectable_value(&mut self.mode, Mode::Remote, "Remote Access");
            });
        modes.label(RichText::new("Mode").size(13.).color(SECONDARY));
        if let Some(path) = &self.last_log {
            let mut note = ui.new_child(UiBuilder::new().max_rect(Rect::from_min_max(
                pos2(
                    area.left() + 20.,
                    (r.bottom() + 15.).min(area.bottom() - 62.),
                ),
                area.max - vec2(18., 4.),
            )));
            log_link(&mut note, path);
        }
    }
    fn host_active(&mut self, ui: &mut Ui, s: &HostSnapshot) {
        let key_font = egui::FontId::monospace(13.);
        let key_width = ui.fonts_mut(|fonts| fonts.glyph_width(&key_font, '0')) * 43.;
        let key_controls = key_width + 168.;
        let stacked = ui.available_width() < key_controls + 305.;
        egui::TopBottomPanel::bottom("host-control-tray")
            .exact_height(if stacked { 143. } else { 101. })
            .frame(
                Frame::new()
                    .fill(BAR)
                    .stroke((1., LINE))
                    .inner_margin(egui::Margin::symmetric(if stacked { 14 } else { 26 }, 8)),
            )
            .show_inside(ui, |ui| {
                let full_row = vec2(ui.available_width(), 34.);
                let (row, _) = ui.allocate_exact_size(full_row, Sense::hover());
                let split = row.right() - key_controls;
                let mut address_rect = row;
                let key_rect = if stacked {
                    ui.allocate_exact_size(full_row, Sense::hover()).0
                } else {
                    address_rect.set_right(split - 14.);
                    Rect::from_min_max(pos2(split, row.top()), row.max)
                };
                let mut address_ui = ui.new_child(
                    UiBuilder::new()
                        .id_salt("host-address")
                        .max_rect(address_rect)
                        .layout(Layout::left_to_right(Align::Center)),
                );
                self.host_addresses(&mut address_ui, s);
                let mut key_ui = ui.new_child(
                    UiBuilder::new()
                        .id_salt("host-key")
                        .max_rect(key_rect)
                        .layout(Layout::right_to_left(Align::Center)),
                );
                self.host_key(&mut key_ui, s, key_width);
                ui.vertical_centered(|ui| {
                    if toggle(ui, self.hosting.is_some()).clicked() && self.hosting.is_some() {
                        self.stop_host();
                    }
                });
            });
        self.regions.retain_pending(&s.requests);
        self.trust_checked
            .retain(|id| s.requests.iter().any(|r| r.id == *id));
        let m = margin(ui);
        Frame::new().inner_margin(m).show(ui, |ui| {
            ScrollArea::vertical().id_salt("requests").show(ui, |ui| {
                let live = matches!(
                    s.phase,
                    HostPhase::Waiting | HostPhase::Connected | HostPhase::Connecting
                );
                ui.horizontal_wrapped(|ui| {
                    title(ui, "Connection requests");
                    if live {
                        ui.add_space(5.);
                        ui.colored_label(ONLINE, "●");
                        secondary(ui, self.mode.label());
                    }
                });
                ui.add_space(8.);
                if !s.message.is_empty() {
                    secondary(ui, &s.message);
                } else if s.phase == HostPhase::Preparing {
                    secondary(ui, "Preparing the host…");
                }
                let connected = s.phase == HostPhase::Connected;
                let show_control = self.mode == Mode::Remote && live;
                if show_control || connected || s.recording {
                    ui.add_space(8.);
                    rule(ui);
                    ui.horizontal_wrapped(|ui| {
                        if show_control
                            && host_control_button(ui, s).clicked()
                            && let Some(h) = &self.host
                        {
                            h.set_control(!s.control);
                        }
                        if (connected || s.recording)
                            && action(
                                ui,
                                if s.recording {
                                    "Stop and save"
                                } else {
                                    "Record statistics"
                                },
                                false,
                            )
                            .clicked()
                            && let Some(h) = &self.host
                        {
                            match downloads().and_then(|dir| {
                                std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
                                Ok(dir)
                            }) {
                                Ok(dir) => h.record(dir),
                                Err(e) => self.error = Some(e),
                            }
                        }
                    });
                }
                if !s.requests.is_empty() {
                    let (cols, w) = cards::grid(ui.available_width());
                    for batch in s.requests.chunks(cols) {
                        ui.horizontal_top(|ui| {
                            ui.spacing_mut().item_spacing.x = 14.;
                            for req in batch {
                                let place = self.regions.label(
                                    ui.ctx(),
                                    req.ip,
                                    self.settings.lookup_region,
                                );
                                let existed = self.trust_checked.contains(&req.id);
                                let mut trust = existed;
                                let decision = ui
                                    .push_id(req.id, |ui| {
                                        cards::request(ui, w, req, &place, &mut trust)
                                    })
                                    .inner;
                                if trust && !existed {
                                    self.trust_checked.insert(req.id);
                                } else if !trust && existed {
                                    self.trust_checked.remove(&req.id);
                                }
                                if let Some(accept) = decision
                                    && let Some(h) = &self.host
                                {
                                    if accept {
                                        h.approve_with_trust(req.ip, req.id, trust);
                                    } else {
                                        h.reject(req.ip, req.id);
                                    }
                                }
                            }
                        });
                    }
                }
                if connected || s.recording {
                    egui::CollapsingHeader::new("Session statistics")
                        .show(ui, |ui| host_metrics(ui, &s.stats));
                }
                if let Some(path) = s.saved_log.as_ref().or(self.last_log.as_ref()) {
                    log_link(ui, path);
                }
            })
        });
    }
    fn host_addresses(&mut self, ui: &mut Ui, s: &HostSnapshot) {
        ui.spacing_mut().item_spacing.x = 7.;
        let public = match &s.mapping {
            Some(MappingStatus::Active { address }) => Some(SocketAddr::V4(*address)),
            _ => None,
        };
        let selected = self
            .preferred_address
            .filter(|a| Some(*a) == public || s.addresses.contains(a))
            .or(public)
            .or_else(|| s.addresses.first().copied());
        let status = match &s.mapping {
            Some(MappingStatus::Active { .. }) => "The router is forwarding TCP and UDP.",
            Some(MappingStatus::Searching) => "Requesting TCP and UDP port forwarding…",
            Some(MappingStatus::Failed { message }) => message.as_str(),
            None => "Host address",
        };
        let (r, hint) = ui.allocate_exact_size(Vec2::splat(17.), Sense::hover());
        glyph(ui.painter(), r.center(), 17., Icon::Link, MUTED);
        hint.on_hover_text(status);
        let Some(addr) = selected else {
            secondary(ui, "Starting…");
            return;
        };
        let text = addr.to_string();
        let font = egui::FontId::monospace(14.);
        let width = ui.fonts_mut(|fonts| fonts.glyph_width(&font, '0')) * text.len() as f32;
        let available = (ui.available_width() - 42.).max(30.);
        let label = RichText::new(&text).font(font).color(TEXT);
        let alternatives = public
            .into_iter()
            .chain(s.addresses.iter().copied().filter(|a| Some(*a) != public));
        if alternatives.clone().nth(1).is_some() {
            ComboBox::from_id_salt("host-endpoints")
                .selected_text(label)
                .width((width + 38.).min(available))
                .truncate()
                .show_ui(ui, |ui| {
                    for choice in alternatives {
                        let title = if Some(choice) == public {
                            format!("{choice} · Internet")
                        } else {
                            choice.to_string()
                        };
                        if ui.selectable_label(choice == addr, title).clicked() {
                            self.preferred_address = Some(choice);
                        }
                    }
                })
                .response
                .on_hover_text(format!("{addr}\n{status}"));
        } else {
            ui.allocate_ui_with_layout(
                vec2(width.min(available), 34.),
                Layout::left_to_right(Align::Center),
                |ui| {
                    ui.add(egui::Label::new(label).truncate())
                        .on_hover_text(format!("{addr}\n{status}"))
                },
            );
        }
        if icon_button(ui, Icon::Copy, "Copy host address", false).clicked() {
            ui.ctx().copy_text(text);
        }
    }
    fn host_key(&mut self, ui: &mut Ui, s: &HostSnapshot, text_width: f32) {
        ui.spacing_mut().item_spacing.x = 7.;
        let compact = ui.available_width() < text_width + 157.;
        if s.key.is_empty() {
            ui.disable();
        }
        let copied = self
            .copied
            .is_some_and(|i| i.elapsed() < Duration::from_secs(2));
        let (r, button) =
            ui.allocate_exact_size(vec2(if compact { 34. } else { 78. }, 32.), Sense::click());
        button.widget_info(|| {
            egui::WidgetInfo::labeled(egui::WidgetType::Button, ui.is_enabled(), "Copy host key")
        });
        ui.painter().rect(
            r,
            6,
            if button.hovered() { HOVER } else { RAISED },
            (1., BORDER),
            StrokeKind::Inside,
        );
        let icon_at = if compact {
            r.center()
        } else {
            pos2(r.left() + 15., r.center().y)
        };
        glyph(
            ui.painter(),
            icon_at,
            15.,
            if copied { Icon::Check } else { Icon::Copy },
            if copied { ONLINE } else { SECONDARY },
        );
        if !compact {
            ui.painter().text(
                pos2(r.left() + 28., r.center().y),
                Align2::LEFT_CENTER,
                if copied { "Copied" } else { "Copy" },
                bold(12.),
                TEXT,
            );
        }
        focus(ui, &button, 6);
        if button
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text("Copy host key")
            .clicked()
        {
            ui.ctx().copy_text(s.key.clone());
            self.copied = Some(Instant::now());
        }
        if icon_button(
            ui,
            if self.show_key {
                Icon::EyeOff
            } else {
                Icon::Eye
            },
            if self.show_key {
                "Hide host key"
            } else {
                "Show host key"
            },
            false,
        )
        .clicked()
        {
            self.show_key = !self.show_key;
        }
        if self.show_key {
            let font = egui::FontId::monospace(13.);
            let room = (ui.available_width() - 32.).max(1.);
            if room >= text_width {
                ui.add(egui::Label::new(RichText::new(&s.key).font(font).color(TEXT)).extend());
            } else {
                // At extreme zoom the read-only field can scroll sideways without moving the tray.
                let mut key = s.key.as_str();
                ui.add(
                    egui::TextEdit::singleline(&mut key)
                        .font(font)
                        .frame(false)
                        .margin(0)
                        .desired_width(room),
                );
            }
        } else {
            ui.label(RichText::new("********").monospace().color(MUTED));
        }
        ui.label(RichText::new("Key").color(SECONDARY).size(13.));
    }
    pub(super) fn settings_page(&mut self, ui: &mut Ui) {
        Frame::new().inner_margin(margin(ui)).show(ui, |ui| {
            ui.horizontal(|ui| {
                title(ui, "Settings");
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let changed = self.draft != self.settings && self.preferences.is_none();
                    if ui
                        .add_enabled_ui(changed, |ui| action(ui, "Save settings", true))
                        .inner
                        .clicked()
                    {
                        self.error = None;
                        self.preferences = Some(Job::start(ui.ctx(), self.draft.clone().save()));
                        self.settings_saved = true;
                    }
                    if self.settings_saved
                        && self.preferences.is_none()
                        && self.draft == self.settings
                    {
                        ui.colored_label(ONLINE, "Saved");
                    }
                });
            });
            ui.add_space(8.);
            settings_scroll(ui, |ui| {
                ui.add_enabled_ui(self.preferences.is_none(), |ui| {
                    self.draft.client_form(ui);
                    self.draft.host_form(ui, self.host.is_some());
                    self.trusted_devices_form(ui);
                    self.draft.video_form(ui, &self.display_modes);
                });
            });
        });
    }
    fn trusted_devices_form(&mut self, ui: &mut Ui) {
        settings_group(ui, "Trusted devices", |ui| {
            if self.trusted.is_empty() {
                secondary(
                    ui,
                    if self.trust_list.is_some() {
                        "Loading devices…"
                    } else {
                        "No trusted devices"
                    },
                );
            }
            for device in &self.trusted {
                ui.push_id(device.id, |ui| {
                    ui.allocate_ui_with_layout(
                        vec2(ui.available_width(), 35.),
                        Layout::right_to_left(Align::Center),
                        |ui| {
                            let remove = ui
                                .add_enabled_ui(self.trust_list.is_none(), |ui| {
                                    action(ui, "Revoke pairing", false).on_hover_text(
                                        "Disconnect this device and invalidate its pairing key.",
                                    )
                                })
                                .inner;
                            if remove.clicked() {
                                self.trust_list =
                                    Some(Job::start(ui.ctx(), direct::forget_trusted(device.id)));
                            }
                            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                                ui.add(
                                    egui::Label::new(RichText::new(&device.name).font(bold(14.)))
                                        .truncate(),
                                )
                                .on_hover_text(format!("{}\n{}", device.name, device.id));
                            });
                        },
                    );
                });
            }
        });
    }
}

impl Settings {
    fn client_form(&mut self, ui: &mut Ui) {
        settings_group(ui, "Client", |ui| {
            field(
                ui,
                "Computer name",
                &mut self.name,
                "Name shown to the host",
                false,
            );
            field(
                ui,
                "Client FPS limit",
                &mut self.client_fps,
                "Follow the host · 30–240 FPS",
                false,
            );
            ui.checkbox(&mut self.show_debug_info, "Show debug info");
            ui.checkbox(&mut self.vsync, "V-Sync")
                .on_hover_text("Turn off to reduce display latency. You may see screen tearing.");
        });
    }
    fn host_form(&mut self, ui: &mut Ui, hosting: bool) {
        settings_group(ui, "Host", |ui| {
            if hosting {
                secondary(
                    ui,
                    "Turn hosting off to change preview sharing, the listening address or port forwarding.",
                );
            }
            ui.add_enabled(
                !hosting,
                egui::Checkbox::new(
                    &mut self.share_previews,
                    "Share previews of the selected source with paired computers",
                ),
            );
            ui.horizontal_wrapped(|ui| {
                glyph_space(ui, Icon::Clock, 15., SECONDARY);
                let label = ui.label("Refresh previews every");
                ui.add(
                    DragValue::new(&mut self.host_preview_minutes)
                        .range(1..=u16::MAX)
                        .suffix(" min"),
                )
                .labelled_by(label.id);
            });
            ui.checkbox(
                &mut self.lookup_region,
                "Locate incoming requests by public IP",
            );
            secondary(
                ui,
                "Zet looks up public addresses through ipapi.is. Private addresses stay local.",
            );
            ui.add_enabled_ui(!hosting, |ui| {
                ui.checkbox(&mut self.port_mapping, "UPnP port forwarding");
                field(ui, "Listen on interface", &mut self.bind, "0.0.0.0", false);
                secondary(ui, "0.0.0.0 listens on all IPv4 interfaces. Enter a local IP to use just that address.");
            });
        });
    }
    fn video_form(&mut self, ui: &mut Ui, displays: &SharedModes) {
        use crate::video_codec::VideoCodec;
        settings_group(ui, "Streaming", |ui| {
            ui.horizontal_wrapped(|ui| {
                let label = ui.label("Transport");
                ComboBox::from_id_salt("stream-transport")
                    .selected_text(if self.prefer_z1 {
                        "Z1 (default)"
                    } else {
                        "WebRTC"
                    })
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut self.prefer_z1, true, "Z1 (default)");
                        ui.selectable_value(&mut self.prefer_z1, false, "WebRTC");
                    })
                    .response
                    .labelled_by(label.id);
                if self.prefer_z1 {
                    secondary(ui, "Automatically falls back to WebRTC");
                }
            });
            ui.horizontal_wrapped(|ui| {
                let label = ui.label("Video codec");
                ComboBox::from_id_salt("video-codec")
                    .selected_text(self.video_codec.label())
                    .show_ui(ui, |ui| {
                        for codec in [VideoCodec::H264, VideoCodec::H265] {
                            ui.selectable_value(&mut self.video_codec, codec, codec.label());
                        }
                    })
                    .response
                    .labelled_by(label.id);
                secondary(ui, "Applies to the next connection");
            });
            #[cfg(target_os = "macos")]
            {
                let supported = crate::player::Player::metalfx_supported();
                let interpolation = crate::player::Player::frame_generation_supported();
                ui.horizontal_wrapped(|ui| {
                    ui.add_enabled(
                        supported,
                        egui::Checkbox::new(&mut self.metalfx, "MetalFX Spatial"),
                    );
                    ui.add_enabled(
                        interpolation,
                        egui::Checkbox::new(&mut self.frame_generation, "Frame Generation"),
                    );
                    ui.add_enabled_ui(supported && self.metalfx, |ui| {
                        let label = ui.label("Render scale");
                        ComboBox::from_id_salt("metalfx-scale")
                            .selected_text(format!("{}%", self.metalfx_scale))
                            .show_ui(ui, |ui| {
                                for scale in [50, 67, 75, 100] {
                                    ui.selectable_value(
                                        &mut self.metalfx_scale,
                                        scale,
                                        format!("{scale}%"),
                                    );
                                }
                            })
                            .response
                            .labelled_by(label.id);
                    });
                });
                secondary(
                    ui,
                    if supported {
                        "Upscale when the video is smaller than the playback window"
                    } else {
                        "MetalFX Spatial is unavailable on this Mac"
                    },
                );
                secondary(
                    ui,
                    if interpolation {
                        "Frame Generation smooths low FPS video but adds latency. Try 30 FPS on a 60 Hz display."
                    } else {
                        "Frame Generation requires macOS 26 or later and a supported Mac."
                    },
                );
            }
            ui.horizontal_wrapped(|ui| {
                let label = ui.label("Resolution");
                let picker = ComboBox::from_id_salt("stream-resolution")
                    .height(320.)
                    .selected_text(self.resolution.to_string())
                    .show_ui(ui, |ui| {
                        for choice in [Resolution::Client, Resolution::Host] {
                            ui.selectable_value(&mut self.resolution, choice, choice.to_string());
                        }
                        let modes = displays.borrow();
                        if !modes.sizes.is_empty() {
                            ui.separator();
                        }
                        for &size in &modes.sizes {
                            ui.selectable_value(
                                &mut self.resolution,
                                Resolution::Fixed(size),
                                size.to_string(),
                            );
                        }
                    });
                if picker.response.labelled_by(label.id).clicked() && picker.inner.is_some() {
                    displays.borrow_mut().request(ui.ctx(), false);
                }
                match self.resolution {
                    Resolution::Client => {
                        if let Some(size) = display_modes::game_display(displays, ui.ctx()) {
                            secondary(ui, format!("Client display · {size}"));
                        } else {
                            secondary(ui, "Client display size unavailable");
                        }
                    }
                    Resolution::Host => secondary(ui, "Use the size of the shared source"),
                    Resolution::Fixed(_) => secondary(ui, "Keep the source aspect ratio"),
                }
            });
            ui.horizontal_wrapped(|ui| {
                ui.label("Profile");
                ui.selectable_value(&mut self.game, true, "Gaming");
                ui.selectable_value(&mut self.game, false, "Desktop");
            });
            ui.horizontal_wrapped(|ui| {
                ui.label("Host FPS");
                ui.add(DragValue::new(&mut self.host_fps).range(30..=240));
                ui.add_space(8.);
                let label = ui.label("Bitrate");
                let rate = self
                    .bitrate
                    .map_or_else(|| "Auto".into(), |n| format!("{n} Mbit/s"));
                ComboBox::from_id_salt("bitrate")
                    .height(360.)
                    .selected_text(rate)
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut self.bitrate, None, "Auto");
                        for &n in crate::host::BITRATE_PRESETS {
                            ui.selectable_value(&mut self.bitrate, Some(n), format!("{n} Mbit/s"));
                        }
                    })
                    .response
                    .labelled_by(label.id);
            });
        });
    }
}

fn glyph_space(ui: &mut Ui, kind: Icon, size: f32, color: Color32) {
    let (r, _) = ui.allocate_exact_size(Vec2::splat(size), Sense::hover());
    glyph(ui.painter(), r.center(), size, kind, color);
}

fn settings_scroll(ui: &mut Ui, contents: impl FnOnce(&mut Ui)) {
    // The popup has its own layer. A wheel over the page dismisses it even
    // when the page is already at an edge, while the list can scroll normally.
    if egui::Popup::is_any_open(ui.ctx())
        && ui.rect_contains_pointer(ui.available_rect_before_wrap())
        && ui.input(|i| i.raw_scroll_delta != Vec2::ZERO)
    {
        egui::Popup::close_all(ui.ctx());
    }
    let scroll = ScrollArea::vertical()
        .id_salt("settings")
        .show_viewport(ui, |ui, viewport| {
            contents(ui);
            viewport.min.y
        });
    // Scrollbar drags and inertia also move the anchor without a wheel event.
    if scroll.state.offset.y != scroll.inner && egui::Popup::is_any_open(ui.ctx()) {
        egui::Popup::close_all(ui.ctx());
        ui.ctx().request_repaint();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{CentralPanel, Context, Event, Modifiers, MouseWheelUnit, PointerButton, RawInput};

    #[tokio::test]
    async fn compact_remote_host_keeps_control_and_its_reason_above_pending_requests() {
        let ctx = Context::default();
        ctx.enable_accesskit();
        let mut launcher = Launcher::new(&ctx, SharedModes::default());
        launcher.mode = Mode::Remote;
        let mut snapshot = HostSnapshot {
            phase: HostPhase::Connected,
            control_status: ControlStatus::DisplayUnavailable,
            requests: vec![direct::Request {
                ip: [127, 0, 0, 1].into(),
                id: Uuid::new_v4(),
                identity: direct::Identity {
                    name: "Pending PC".into(),
                },
                kind: direct::RequestKind::Pair,
                can_trust: true,
                device: None,
                name_taken: false,
            }],
            ..Default::default()
        };
        let mut render = |snapshot: &HostSnapshot| {
            let output = ctx.run(
                RawInput {
                    screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(500., 470.))),
                    ..Default::default()
                },
                |ctx| {
                    egui::TopBottomPanel::top("navigation")
                        .exact_height(64.)
                        .show(ctx, |_| {});
                    CentralPanel::default().show(ctx, |ui| launcher.host_active(ui, snapshot));
                },
            );
            let control_enabled = output
                .platform_output
                .accesskit_update
                .unwrap()
                .nodes
                .iter()
                .find(|(_, node)| matches!(node.label(), Some("Grant control" | "Revoke control")))
                .is_some_and(|(_, node)| !node.is_disabled());
            let labels = output
                .shapes
                .into_iter()
                .filter_map(|shape| {
                    if let egui::Shape::Text(text) = shape.shape
                        && shape
                            .clip_rect
                            .contains(text.visual_bounding_rect().center())
                    {
                        Some((text.galley.text().to_owned(), text.pos.y))
                    } else {
                        None
                    }
                })
                .collect::<std::collections::HashMap<_, _>>();
            (labels, control_enabled)
        };
        let (labels, enabled) = render(&snapshot);
        assert!(!enabled);
        assert!(labels["Grant control"] < labels["Pending PC"]);
        assert!(labels.contains_key(snapshot.control_status.reason().unwrap()));
        snapshot.control_status = ControlStatus::Ready;
        let (labels, enabled) = render(&snapshot);
        assert!(enabled && labels.contains_key("Grant control"));
        snapshot.control = true;
        let (labels, enabled) = render(&snapshot);
        assert!(enabled && labels.contains_key("Revoke control"));
    }

    #[tokio::test]
    async fn shutdown_with_unsaved_logs_returns_to_the_retry_action_once() {
        let ctx = Context::default();
        let mut app = Launcher::new(&ctx, SharedModes::default());
        let close = |app: &mut Launcher, client_log, host_log| {
            let mut closing = false;
            let output = ctx.run(RawInput::default(), |ctx| {
                closing = app.finish_close(ctx, true, client_log, host_log);
            });
            let cancelled = output.viewport_output[&egui::ViewportId::ROOT]
                .commands
                .iter()
                .any(|cmd| matches!(cmd, egui::ViewportCommand::CancelClose));
            (closing, cancelled)
        };
        for (client, host, page) in [
            (true, false, Page::Client),
            (false, true, Page::Host),
            (true, true, Page::Host),
        ] {
            app.page = Page::Settings;
            app.exit = ExitState::Stopping;
            assert_eq!(close(&mut app, client, host), (false, true));
            assert!(app.page == page && app.exit == ExitState::Unsaved);
            let message = app.error.as_ref().unwrap();
            assert_eq!(message.contains("Retry save"), client);
            assert_eq!(message.contains("Stop and save"), host);
            assert_eq!(close(&mut app, client, host), (true, false));
        }
    }

    #[test]
    fn settings_combo_scrolls_its_list_and_closes_when_the_page_moves() {
        let ctx = Context::default();
        let draw = |events| {
            let mut button = None;
            let _ = ctx.run(
                RawInput {
                    screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(500., 320.))),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    CentralPanel::default().show(ctx, |ui| {
                        settings_scroll(ui, |ui| {
                            let combo = ComboBox::from_id_salt("options")
                                .height(100.)
                                .selected_text("Options")
                                .show_ui(ui, |ui| {
                                    for i in 0..30 {
                                        ui.label(i.to_string());
                                    }
                                });
                            button = Some(combo.response);
                            ui.add_space(800.);
                        });
                    });
                },
            );
            button.unwrap()
        };
        let anchor = draw(vec![]);
        let pos = anchor.rect.center();
        let click = |pressed| Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        };
        draw(vec![Event::PointerMoved(pos), click(true)]);
        draw(vec![click(false)]);
        draw(vec![]);
        assert!(ComboBox::is_open(&ctx, anchor.id));
        let wheel = || Event::MouseWheel {
            unit: MouseWheelUnit::Point,
            delta: vec2(0., -18.),
            modifiers: Modifiers::NONE,
        };
        draw(vec![Event::PointerMoved(pos + vec2(0., 30.)), wheel()]);
        assert!(ComboBox::is_open(&ctx, anchor.id), "scroll inside the list");
        draw(vec![Event::PointerMoved(egui::pos2(450., 230.)), wheel()]);
        assert!(
            !ComboBox::is_open(&ctx, anchor.id),
            "scroll the settings page"
        );
    }
}
