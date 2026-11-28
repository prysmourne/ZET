use super::{clients::SessionCard, style::*};
use crate::{
    address_book::Computer,
    direct::{Request, RequestKind},
};
use eframe::egui::{
    self, Align, Align2, Color32, FontId, Layout, Rect, Response, Sense, StrokeKind, TextureHandle,
    Ui, UiBuilder, WidgetInfo, WidgetType, pos2, vec2,
};

pub(super) fn grid(width: f32) -> (usize, f32) {
    let n = (((width + 14.) / (185. + 14.)).floor() as usize).max(1);
    (
        n,
        ((width - 14. * (n - 1) as f32) / n as f32)
            .floor()
            .min(224.),
    )
}
fn card_size(width: f32) -> egui::Vec2 {
    vec2(width, (width * 1.22).round())
}

pub(super) enum CardAction {
    Connect,
    Disconnect,
    Record,
    Forget,
}
pub(super) fn computer(
    ui: &mut Ui,
    w: f32,
    pc: &Computer,
    preview: Option<&TextureHandle>,
    online: Option<bool>,
    session: Option<SessionCard>,
) -> Option<CardAction> {
    let can_connect = session.as_ref().is_none_or(SessionCard::can_connect);
    let (r, resp) = ui.allocate_exact_size(card_size(w), Sense::click());
    resp.widget_info(|| {
        let action = if can_connect {
            "Connect to"
        } else {
            "Session actions for"
        };
        WidgetInfo::labeled(WidgetType::Button, true, format!("{action} {}", pc.name))
    });
    let p = ui.painter();
    let hot = resp.hovered() || resp.has_focus();
    p.rect(
        r,
        8,
        if hot { RAISED } else { SURFACE },
        (1., if hot { STRONG } else { BORDER }),
        StrokeKind::Inside,
    );
    let top = Rect::from_min_max(r.min + vec2(8., 8.), pos2(r.right() - 8., r.bottom() - 92.));
    p.rect_filled(top, 5, BAR);
    if let Some(texture) = preview {
        let native = texture.size_vec2();
        let scale = (top.width() / native.x).min(top.height() / native.y);
        egui::Image::from_texture(texture)
            .corner_radius(4)
            .paint_at(ui, Rect::from_center_size(top.center(), native * scale));
    } else {
        glyph(
            p,
            top.center(),
            43.,
            Icon::Computer,
            if hot { SECONDARY } else { OFFLINE },
        );
    }
    let x = r.left() + 14.;
    let y = top.bottom() + 12.;
    clipped_text(ui, pos2(x, y), w - 28., &pc.name, bold(16.), TEXT);
    clipped_text(
        ui,
        pos2(x, y + 24.),
        w - 28.,
        &pc.address.to_string(),
        FontId::monospace(12.),
        MUTED,
    );
    let mut hit = None;
    let mut label_right = r.right() - 10.;
    if let Some(s) = &session
        && !can_connect
    {
        let (text, enabled) = if s.finished {
            (if s.writing { "Saving…" } else { "Retry save" }, !s.writing)
        } else {
            (
                if s.phase == "connected" {
                    "Disconnect"
                } else {
                    "Cancel"
                },
                !s.stopping,
            )
        };
        let mut footer = ui.new_child(
            UiBuilder::new()
                .max_rect(Rect::from_min_max(
                    pos2(x, r.bottom() - 39.),
                    pos2(r.right() - 7., r.bottom() - 4.),
                ))
                .layout(Layout::right_to_left(Align::Center)),
        );
        let button = footer
            .add_enabled_ui(enabled, |ui| {
                if s.phase == "connected" && !s.finished {
                    ui.spacing_mut().button_padding = vec2(9., 4.);
                    ui.spacing_mut().interact_size.y = 27.;
                }
                action(ui, text, false)
            })
            .inner;
        label_right = button.rect.left() - 4.;
        if button.clicked() {
            hit = Some(if s.finished {
                CardAction::Record
            } else {
                CardAction::Disconnect
            });
        }
    }

    let (text, color) = match &session {
        Some(s) if s.write_error.is_some() || s.finished && s.recording => ("Save failed", DANGER),
        Some(s) if s.phase == "failed" => ("Connection failed", DANGER),
        Some(s) if s.finished && s.saved_log.is_some() => ("Log saved", SECONDARY),
        Some(s) if !s.finished && s.stopping => ("Closing", MUTED),
        Some(s) if s.recording => ("Recording", ACCENT),
        Some(s) if s.phase == "connected" => ("Connected", ONLINE),
        Some(s) if s.phase == "waiting" => ("Waiting", ACCENT),
        Some(s) if !s.finished => ("Connecting", ACCENT),
        _ => match (pc.credential.is_some(), online) {
            (false, _) => ("Pair to connect", MUTED),
            (_, Some(true)) => ("Online", ONLINE),
            (_, Some(false)) => ("Unavailable", OFFLINE),
            (_, None) => ("Saved", SECONDARY),
        },
    };
    let p = ui.painter();
    p.circle_filled(pos2(x + 3., r.bottom() - 19.), 3., color);
    clipped_text(
        ui,
        pos2(x + 13., r.bottom() - 26.),
        (label_right - x - 13.).max(0.),
        text,
        FontId::proportional(12.),
        color,
    );
    focus(ui, &resp, 8);
    if can_connect {
        let del = Rect::from_min_size(pos2(r.right() - 37., r.top() + 9.), vec2(28., 28.));
        let forget = ui.interact(del, resp.id.with("forget"), Sense::click());
        forget.widget_info(|| {
            WidgetInfo::labeled(WidgetType::Button, true, format!("Forget {}", pc.name))
        });
        if hot || forget.hovered() || forget.has_focus() {
            p.rect_filled(del, 5, if forget.hovered() { DANGER_BG } else { RAISED });
            glyph(
                p,
                del.center(),
                15.,
                Icon::Trash,
                if forget.hovered() { DANGER } else { SECONDARY },
            );
        }
        focus(ui, &forget, 5);
        if forget.on_hover_text("Forget computer").clicked() {
            hit = Some(CardAction::Forget);
        }
    }

    if let Some(action) = card_menu(&resp, session.as_ref(), can_connect) {
        hit = Some(action);
    }
    let clicked = resp
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_ui(|ui| {
            ui.label(&pc.name);
            if let Some((note, color)) = session.as_ref().and_then(card_message) {
                ui.colored_label(color, note);
            }
            if !can_connect {
                ui.label("Click the card for session actions");
            }
        })
        .clicked();
    hit.or_else(|| (can_connect && clicked).then_some(CardAction::Connect))
}
fn card_message(s: &SessionCard) -> Option<(&str, Color32)> {
    if let Some(error) = &s.write_error {
        Some((error, DANGER))
    } else if s.phase == "failed" || s.finished && s.recording {
        Some((&s.message, DANGER))
    } else if !s.finished && s.phase != "connected" {
        Some((&s.message, SECONDARY))
    } else {
        None
    }
}

fn card_menu(
    resp: &Response,
    session: Option<&SessionCard>,
    can_connect: bool,
) -> Option<CardAction> {
    // A connected card opens its actions on keyboard activation or either
    // mouse button. Only the explicit footer button disconnects the stream.
    let menu = if can_connect {
        egui::Popup::context_menu(resp)
    } else {
        let menu = egui::Popup::menu(resp);
        if resp.secondary_clicked() {
            menu.open_memory(Some(true.into()))
        } else {
            menu
        }
    };
    let mut hit = None;
    menu.show(|ui| {
        ui.set_max_width(310.);
        if let Some(s) = session {
            if let Some((note, color)) = card_message(s) {
                ui.colored_label(color, note);
            }
            if s.phase == "connected" || s.recording {
                let record = if s.recording {
                    "Stop and save"
                } else {
                    "Record statistics"
                };
                if ui
                    .add_enabled(s.can_record(), egui::Button::new(record))
                    .clicked()
                {
                    hit = Some(CardAction::Record);
                    ui.close();
                }
            }
            if let Some(path) = &s.saved_log {
                ui.label(path.to_string_lossy().as_ref());
                if ui.button("Copy log path").clicked() {
                    ui.ctx().copy_text(path.to_string_lossy().into_owned());
                    ui.close();
                }
            }
        }
        if can_connect && ui.button("Forget computer").clicked() {
            hit = Some(CardAction::Forget);
            ui.close();
        }
    });
    hit
}

pub(super) fn add(ui: &mut Ui, w: f32) -> Response {
    let (r, res) = ui.allocate_exact_size(card_size(w), Sense::click());
    res.widget_info(|| WidgetInfo::labeled(WidgetType::Button, ui.is_enabled(), "Add computer"));
    let p = ui.painter();
    let hot = res.hovered() || res.has_focus();
    p.rect(
        r,
        8,
        if hot {
            SUBTLE
        } else {
            Color32::from_rgba_unmultiplied(27, 34, 42, 155)
        },
        (1., if hot { ACCENT } else { BORDER }),
        StrokeKind::Inside,
    );
    let center = r.center() - vec2(0., 12.);
    p.circle_filled(center, 23., if hot { RAISED } else { SUBTLE });
    glyph(p, center, 25., Icon::Plus, ACCENT);
    p.text(
        r.center() + vec2(0., 30.),
        Align2::CENTER_CENTER,
        "Add computer",
        bold(14.),
        if hot { TEXT } else { SECONDARY },
    );
    focus(ui, &res, 8);
    res.on_hover_cursor(egui::CursorIcon::PointingHand)
}
pub(super) fn request(
    ui: &mut Ui,
    w: f32,
    req: &Request,
    location: &str,
    trust: &mut bool,
) -> Option<bool> {
    // Room for the device ID row and a warning that may wrap on narrow cards.
    let extra = if req.device.is_some() { 24. } else { 0. } + if req.name_taken { 40. } else { 0. };
    let (r, _) = ui.allocate_exact_size(vec2(w, card_size(w).y.max(251.) + extra), Sense::hover());
    ui.painter()
        .rect(r, 8, SURFACE, (1., BORDER), StrokeKind::Inside);
    let mut panel = ui.new_child(
        UiBuilder::new()
            .max_rect(r.shrink2(vec2(12., 10.)))
            .layout(Layout::top_down(Align::Center)),
    );
    panel
        .add(
            egui::Label::new(
                egui::RichText::new(&req.identity.name)
                    .font(bold(16.))
                    .color(TEXT),
            )
            .truncate(),
        )
        .on_hover_text(&req.identity.name);
    // The name is chosen by the peer; the device ID is not.
    if let Some(fingerprint) = req.fingerprint() {
        panel.label(
            egui::RichText::new(format!("ID {fingerprint}"))
                .size(12.)
                .color(SECONDARY),
        );
    }
    if req.name_taken {
        panel.label(
            egui::RichText::new("Name already used by another device")
                .size(12.)
                .color(DANGER),
        );
    }
    panel.label(
        egui::RichText::new(match req.kind {
            RequestKind::Pair => "Add this computer",
            RequestKind::View => "View the screen",
        })
        .size(12.)
        .color(ACCENT),
    );
    panel.add_space(2.);
    rule(&mut panel);
    panel.with_layout(Layout::top_down(Align::Min), |ui| {
        mini(ui, Icon::Computer, &req.ip.to_string(), SECONDARY);
        mini(ui, Icon::Pin, location, SECONDARY);
    });
    if req.can_trust {
        panel.add_space((r.bottom() - 94. - panel.next_widget_position().y).max(0.));
        panel
            .checkbox(trust, "Trust this device")
            .on_hover_text("Allow future connections from this device. Remote Access also allows control of the shared display.");
    }
    let mut actions = ui.new_child(
        UiBuilder::new()
            .max_rect(Rect::from_min_max(
                pos2(r.left() + 8., r.bottom() - 48.),
                pos2(r.right() - 8., r.bottom() - 11.),
            ))
            .layout(Layout::top_down(Align::Min)),
    );
    actions.spacing_mut().item_spacing.x = 8.;
    actions.columns_const(|[left, right]| {
        let accept = left
            .with_layout(Layout::right_to_left(Align::Center), |ui| {
                action(ui, "Accept", true)
            })
            .inner;
        let reject = right
            .with_layout(Layout::left_to_right(Align::Center), |ui| {
                ui.add(
                    egui::Button::new(egui::RichText::new("Reject").font(bold(13.)).color(DANGER))
                        .stroke((1., BORDER))
                        .fill(DANGER_BG)
                        .min_size(vec2(0., 35.)),
                )
            })
            .inner;
        if accept.clicked() {
            Some(true)
        } else if reject.clicked() {
            Some(false)
        } else {
            None
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{CentralPanel, Context, Event, Modifiers, PointerButton, Pos2, RawInput, Shape};

    #[test]
    fn two_connected_cards_keep_record_and_disconnect_on_the_selected_computer() {
        let ctx = Context::default();
        super::super::style::setup(&ctx);
        let computers = ["Studio", "Office"].map(|name| Computer {
            name: name.into(),
            address: "127.0.0.1:1337".parse().unwrap(),
            credential: Some(name.into()),
        });
        let draw = |events| {
            let mut hit = None;
            let out = ctx.run(
                RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(700., 600.))),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    CentralPanel::default().show(ctx, |ui| {
                        ui.horizontal_top(|ui| {
                            for (i, pc) in computers.iter().enumerate() {
                                let card = SessionCard {
                                    phase: "connected",
                                    message: "Game window connected.".into(),
                                    finished: false,
                                    recording: i == 0,
                                    stopping: false,
                                    writing: false,
                                    write_error: None,
                                    saved_log: None,
                                };
                                if let Some(action) = ui
                                    .push_id(&pc.name, |ui| {
                                        computer(ui, 185., pc, None, None, Some(card))
                                    })
                                    .inner
                                {
                                    hit = Some((i, action));
                                }
                            }
                            add(ui, 185.);
                        });
                    });
                },
            );
            let labels = out
                .shapes
                .into_iter()
                .filter_map(|shape| {
                    if let Shape::Text(text) = shape.shape {
                        Some((
                            text.galley.text().to_owned(),
                            text.visual_bounding_rect().center(),
                        ))
                    } else {
                        None
                    }
                })
                .collect::<Vec<_>>();
            (labels, hit)
        };
        let click = |pos: Pos2| {
            let event = |pressed| Event::PointerButton {
                pos,
                button: PointerButton::Primary,
                pressed,
                modifiers: Modifiers::NONE,
            };
            draw(vec![Event::PointerMoved(pos), event(true)]);
            draw(vec![event(false)]).1
        };
        let (labels, _) = draw(Vec::new());
        assert!(labels.iter().any(|(s, _)| s == "Add computer"));
        let buttons: Vec<_> = labels.iter().filter(|(s, _)| s == "Disconnect").collect();
        assert_eq!(buttons.len(), 2);
        assert!(matches!(
            click(buttons[1].1),
            Some((1, CardAction::Disconnect))
        ));
        let first = labels.iter().find(|(s, _)| s == "Studio").unwrap().1;
        assert!(click(first).is_none(), "the card opens its own actions");
        let (menu, _) = draw(Vec::new());
        let stop = menu.iter().find(|(s, _)| s == "Stop and save").unwrap().1;
        assert!(!menu.iter().any(|(s, _)| s == "Forget computer"));
        assert!(matches!(click(stop), Some((0, CardAction::Record))));
    }

    #[test]
    fn narrow_request_card_fits_the_device_id_and_a_reused_name() {
        let ctx = Context::default();
        super::super::style::setup(&ctx);
        let req = Request {
            ip: [203, 0, 113, 9].into(),
            id: uuid::Uuid::new_v4(),
            identity: crate::direct::Identity {
                name: "Office".into(),
            },
            kind: RequestKind::View,
            can_trust: true,
            device: Some(uuid::Uuid::from_u128(0x1a2b3c4d_u128 << 96)),
            name_taken: true,
        };
        let out = ctx.run(
            RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(400., 400.))),
                ..Default::default()
            },
            |ctx| {
                CentralPanel::default().show(ctx, |ui| {
                    request(ui, 185., &req, "Almaty, Kazakhstan", &mut false);
                });
            },
        );
        let texts: Vec<_> = out
            .shapes
            .into_iter()
            .filter_map(|shape| match shape.shape {
                Shape::Text(text) => {
                    Some((text.galley.text().to_owned(), text.visual_bounding_rect()))
                }
                _ => None,
            })
            .collect();
        let find = |s: &str| texts.iter().find(|(t, _)| t == s).unwrap().1;
        let id = find("ID 1A2B-3C4D");
        let warning = find("Name already used by another device");
        let location = find("Almaty, Kazakhstan");
        let trust = find("Trust this device");
        assert!(find("Office").bottom() <= id.top() && id.bottom() <= warning.top());
        assert!(location.bottom() <= trust.top() && trust.bottom() <= find("Accept").top());
    }
}
