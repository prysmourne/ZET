use eframe::egui::{
    self, Align2, Color32 as C, ColorImage, FontFamily, FontId, Id, Painter, Pos2, Rect, Response,
    RichText, Sense, Shape, Stroke, StrokeKind, TextureHandle, TextureOptions, Ui, Vec2,
    WidgetInfo, WidgetType, pos2, vec2,
};

pub(super) const BG: C = C::from_rgb(16, 20, 25);
pub(super) const BAR: C = C::from_rgb(21, 26, 33);
pub(super) const SURFACE: C = C::from_rgb(27, 34, 42);
pub(super) const RAISED: C = C::from_rgb(36, 45, 54);
pub(super) const HOVER: C = C::from_rgb(43, 54, 64);
pub(super) const BORDER: C = C::from_rgb(48, 59, 70);
pub(super) const STRONG: C = C::from_rgb(100, 119, 135);
pub(super) const LINE: C = C::from_rgb(37, 45, 53);
pub(super) const ACCENT: C = C::from_rgb(45, 212, 191);
const BRIGHT: C = C::from_rgb(94, 234, 212);
const PRESSED: C = C::from_rgb(26, 184, 167);
pub(super) const SUBTLE: C = C::from_rgb(22, 53, 49);
pub(super) const ON_ACCENT: C = C::from_rgb(7, 26, 26);
pub(super) const TEXT: C = C::from_rgb(230, 237, 243);
pub(super) const SECONDARY: C = C::from_rgb(165, 179, 192);
pub(super) const MUTED: C = C::from_rgb(139, 154, 168);
pub(super) const DISABLED: C = C::from_rgb(89, 101, 112);
pub(super) const ONLINE: C = C::from_rgb(97, 217, 139);
pub(super) const OFFLINE: C = C::from_rgb(130, 145, 159);
pub(super) const DANGER: C = C::from_rgb(255, 115, 125);
pub(super) const DANGER_BG: C = C::from_rgb(56, 35, 41);
pub(super) fn bold(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name("Zet semibold".into()))
}
pub(super) fn title(ui: &mut Ui, s: &str) {
    ui.label(RichText::new(s).font(bold(28.)).color(TEXT));
}
pub(super) fn section(ui: &mut Ui, s: &str) {
    ui.label(RichText::new(s).font(bold(17.)).color(TEXT));
}
pub(super) fn secondary(ui: &mut Ui, s: impl Into<String>) {
    ui.label(RichText::new(s).size(13.).color(SECONDARY));
}
pub(super) fn rule(ui: &mut Ui) {
    let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 1.), Sense::hover());
    ui.painter().hline(r.x_range(), r.center().y, (1., LINE));
}
pub(crate) fn font_definitions() -> egui::FontDefinitions {
    let mut fonts = egui::FontDefinitions::default();
    for (name, bytes) in [
        (
            "Liniya Mono",
            include_bytes!("../../assets/fonts/LiniyaMono-Regular.ttf").as_slice(),
        ),
        (
            "Liniya Mono Semibold",
            include_bytes!("../../assets/fonts/LiniyaMono-SemiBold.ttf").as_slice(),
        ),
        (
            "Inter",
            include_bytes!("../../assets/fonts/Inter-Regular.ttf").as_slice(),
        ),
    ] {
        fonts
            .font_data
            .insert(name.into(), egui::FontData::from_static(bytes).into());
    }
    for family in [FontFamily::Proportional, FontFamily::Monospace] {
        let names = fonts.families.get_mut(&family).unwrap();
        names.insert(0, "Liniya Mono".into());
        // Preserve the previous coverage for device names outside Liniya Mono's character set.
        names.push("Inter".into());
    }
    let mut strong = fonts.families[&FontFamily::Proportional].clone();
    strong[0] = "Liniya Mono Semibold".into();
    fonts
        .families
        .insert(FontFamily::Name("Zet semibold".into()), strong);
    fonts
}

pub(super) fn setup(ctx: &egui::Context) {
    ctx.set_fonts(font_definitions());
    ctx.set_theme(egui::Theme::Dark);
    let mut v = egui::Visuals::dark();
    v.panel_fill = BG;
    v.window_fill = RAISED;
    v.extreme_bg_color = BAR;
    v.faint_bg_color = SURFACE;
    v.window_stroke = Stroke::new(1_f32, BORDER);
    v.window_corner_radius = 12.into();
    v.override_text_color = Some(TEXT);
    v.weak_text_color = Some(MUTED);
    v.selection.bg_fill = SUBTLE;
    v.selection.stroke = Stroke::new(1_f32, ACCENT);
    for (w, fill, border, text) in [
        (&mut v.widgets.noninteractive, SURFACE, LINE, SECONDARY),
        (&mut v.widgets.inactive, RAISED, BORDER, TEXT),
        (&mut v.widgets.hovered, HOVER, STRONG, TEXT),
        (&mut v.widgets.active, SUBTLE, ACCENT, BRIGHT),
        (&mut v.widgets.open, SUBTLE, ACCENT, ACCENT),
    ] {
        w.bg_fill = fill;
        w.weak_bg_fill = fill;
        w.bg_stroke = Stroke::new(1_f32, border);
        w.fg_stroke = Stroke::new(1.5_f32, text);
        w.corner_radius = 6.into();
        w.expansion = 0.;
    }
    ctx.set_visuals(v);
    ctx.style_mut(|s| {
        s.spacing.item_spacing = vec2(10., 9.);
        s.spacing.interact_size.y = 34.;
        s.spacing.button_padding = vec2(13., 7.);
        s.animation_time = 0.15;
        s.interaction.selectable_labels = false;
        s.text_styles
            .insert(egui::TextStyle::Body, FontId::proportional(14.));
        s.text_styles.insert(egui::TextStyle::Button, bold(13.));
    });
}
#[derive(Clone, Copy)]
pub(super) enum Icon {
    Computer,
    Server,
    Groups,
    Settings,
    Plus,
    Clock,
    Eye,
    EyeOff,
    Copy,
    Close,
    Pin,
    Trash,
    Link,
    Check,
    Refresh,
}
pub(super) fn glyph(p: &Painter, center: Pos2, size: f32, kind: Icon, color: C) {
    let at = |x: f32, y: f32| center + vec2((x - 12.) * size / 24., (y - 12.) * size / 24.);
    let stroke = Stroke::new((size / 15.).clamp(1.4, 2.8), color);
    let seg = |a: (f32, f32), b: (f32, f32)| {
        p.line_segment([at(a.0, a.1), at(b.0, b.1)], stroke);
    };
    let path = |v: &[(f32, f32)]| {
        p.add(Shape::line(
            v.iter().map(|(x, y)| at(*x, *y)).collect(),
            stroke,
        ));
    };
    let ring = |x, y, rad| {
        p.circle_stroke(at(x, y), size * rad / 24., stroke);
    };
    let box_ = |x, y, w, h| {
        p.rect_stroke(
            Rect::from_min_max(at(x, y), at(x + w, y + h)),
            (size * 0.09) as u8,
            stroke,
            StrokeKind::Middle,
        );
    };
    match kind {
        Icon::Computer => {
            box_(2., 3., 20., 14.);
            seg((12., 17.), (12., 21.));
            seg((7., 21.), (17., 21.));
        }
        Icon::Server => {
            for y in [3., 13.] {
                box_(2., y, 20., 8.);
                seg((5., y + 4.), (7., y + 4.));
                p.circle_filled(at(18., y + 4.), size / 20., color);
            }
        }
        Icon::Groups => {
            ring(8.5, 7., 3.);
            path(&[
                (2., 20.),
                (2.5, 17.),
                (5., 14.),
                (12., 14.),
                (14.5, 16.5),
                (15., 20.),
            ]);
            path(&[(15., 4.), (18., 4.), (20., 6.), (20., 9.), (18., 11.)]);
            path(&[(17., 14.), (20., 15.), (22., 18.), (22., 20.)]);
        }
        Icon::Settings => {
            let points = (0..32)
                .map(|i| {
                    let a = std::f32::consts::TAU * i as f32 / 32.;
                    let r = if matches!(i % 4, 1 | 2) { 10. } else { 8. };
                    at(12. + a.cos() * r, 12. + a.sin() * r)
                })
                .collect();
            p.add(Shape::closed_line(points, stroke));
            ring(12., 12., 3.);
        }
        Icon::Plus => {
            seg((5., 12.), (19., 12.));
            seg((12., 5.), (12., 19.));
        }
        Icon::Clock => {
            ring(12., 12., 9.);
            path(&[(12., 6.), (12., 12.), (16., 14.)]);
        }
        Icon::Eye | Icon::EyeOff => {
            for y in [3.7, 20.3] {
                p.add(egui::epaint::CubicBezierShape::from_points_stroke(
                    [at(2., 12.), at(7., y), at(17., y), at(22., 12.)],
                    false,
                    C::TRANSPARENT,
                    stroke,
                ));
            }
            ring(12., 12., 2.6);
            if matches!(kind, Icon::EyeOff) {
                seg((4., 4.), (20., 20.));
            }
        }
        Icon::Copy => {
            box_(7., 7., 13., 14.);
            path(&[(4., 16.), (3., 16.), (3., 3.), (15., 3.), (15., 4.)]);
        }
        Icon::Close => {
            seg((6., 6.), (18., 18.));
            seg((6., 18.), (18., 6.));
        }
        Icon::Pin => {
            path(&[
                (12., 22.),
                (5., 13.),
                (5., 8.),
                (7., 4.),
                (12., 2.),
                (17., 4.),
                (19., 8.),
                (19., 13.),
                (12., 22.),
            ]);
            ring(12., 9., 2.);
        }
        Icon::Trash => {
            path(&[(5.5, 7.), (7., 21.), (17., 21.), (18.5, 7.)]);
            seg((3., 6.), (21., 6.));
            path(&[(9., 5.), (9., 3.), (15., 3.), (15., 5.)]);
        }
        Icon::Link => {
            path(&[
                (10., 7.),
                (13., 4.),
                (17., 3.),
                (21., 6.),
                (21., 10.),
                (16., 15.),
            ]);
            path(&[
                (14., 17.),
                (11., 20.),
                (7., 21.),
                (3., 18.),
                (3., 14.),
                (8., 9.),
            ]);
            seg((8., 16.), (16., 8.));
        }
        Icon::Check => path(&[(3., 12.), (9., 18.), (21., 5.)]),
        Icon::Refresh => {
            let center = at(12., 12.);
            let arc = (0..=22)
                .map(|i| {
                    let angle = (-40.0_f32 - 283. * i as f32 / 22.).to_radians();
                    center + Vec2::angled(angle) * (size * 0.36)
                })
                .collect();
            p.add(Shape::line(arc, stroke));
            path(&[(18.7, 2.8), (18.7, 6.5), (14.7, 6.5)]);
        }
    }
}
pub(super) fn focus(ui: &Ui, r: &Response, radius: u8) {
    if r.has_focus() {
        ui.painter().rect_stroke(
            r.rect.expand(2.),
            radius,
            (1.5, ACCENT),
            StrokeKind::Outside,
        );
    }
}
pub(super) fn icon_button(ui: &mut Ui, icon: Icon, name: &str, selected: bool) -> Response {
    let (rect, r) = ui.allocate_exact_size(vec2(34., 34.), Sense::click());
    r.widget_info(|| WidgetInfo::labeled(WidgetType::Button, ui.is_enabled(), name));
    if r.hovered() || selected {
        ui.painter()
            .rect_filled(rect, 6, if selected { SUBTLE } else { HOVER });
    }
    glyph(
        ui.painter(),
        rect.center(),
        if matches!(icon, Icon::Eye | Icon::EyeOff) {
            17.
        } else {
            19.
        },
        icon,
        if selected {
            ACCENT
        } else if matches!(icon, Icon::Eye | Icon::EyeOff) {
            MUTED
        } else {
            SECONDARY
        },
    );
    focus(ui, &r, 6);
    r.on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(name)
}
pub(super) fn tab(ui: &mut Ui, icon: Icon, label: &str, selected: bool, enabled: bool) -> Response {
    let compact = ui.ctx().content_rect().width() < 600.;
    let width = match label {
        "Client" => 91.,
        "Host" => 82.,
        _ => 96.,
    } - if compact { 11. } else { 0. };
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, r) = ui.allocate_exact_size(vec2(width, 36.), sense);
    r.widget_info(|| WidgetInfo::selected(WidgetType::SelectableLabel, enabled, selected, label));
    let p = ui.painter();
    if selected || enabled && r.hovered() {
        p.rect_filled(rect, 6, if selected { SUBTLE } else { HOVER });
    }
    let color = if !enabled {
        DISABLED
    } else if selected {
        ACCENT
    } else {
        SECONDARY
    };
    let inset = if compact { 13. } else { 19. };
    glyph(
        p,
        pos2(rect.left() + inset, rect.center().y),
        18.,
        icon,
        color,
    );
    p.text(
        pos2(rect.left() + inset + 17., rect.center().y),
        Align2::LEFT_CENTER,
        label,
        bold(13.),
        color,
    );
    focus(ui, &r, 6);
    if enabled {
        r.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        r
    }
}
pub(super) fn action(ui: &mut Ui, text: &str, accent: bool) -> Response {
    let r = ui
        .scope(|ui| {
            let vs = &mut ui.visuals_mut().widgets;
            for (v, fill, border) in [
                (
                    &mut vs.inactive,
                    if accent { ACCENT } else { RAISED },
                    if accent { ACCENT } else { BORDER },
                ),
                (
                    &mut vs.hovered,
                    if accent { BRIGHT } else { HOVER },
                    if accent { BRIGHT } else { STRONG },
                ),
                (
                    &mut vs.active,
                    if accent { PRESSED } else { SUBTLE },
                    if accent { PRESSED } else { ACCENT },
                ),
            ] {
                v.weak_bg_fill = fill;
                v.bg_stroke = Stroke::new(1_f32, border);
            }
            let height = ui.spacing().interact_size.y + 1.;
            ui.add(
                egui::Button::new(RichText::new(text).font(bold(13.)).color(if accent {
                    ON_ACCENT
                } else {
                    TEXT
                }))
                .min_size(vec2(0., height)),
            )
        })
        .inner
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    focus(ui, &r, 6);
    r
}
pub(super) fn toggle(ui: &mut Ui, on: bool) -> Response {
    let (r, res) = ui.allocate_exact_size(vec2(112., 38.), Sense::click());
    res.widget_info(|| {
        WidgetInfo::selected(WidgetType::Checkbox, ui.is_enabled(), on, "Host enabled")
    });
    let t = ui.ctx().animate_bool_with_time(res.id, on, 0.15);
    let p = ui.painter();
    p.rect(
        r,
        19,
        if on { SUBTLE } else { BG },
        (1., if on { ACCENT } else { STRONG }),
        StrokeKind::Inside,
    );
    let slider = Rect::from_min_size(pos2(r.left() + 3. + t * 54., r.top() + 3.), vec2(52., 32.));
    p.rect_filled(
        slider,
        16,
        if on {
            if res.is_pointer_button_down_on() {
                PRESSED
            } else {
                ACCENT
            }
        } else {
            HOVER
        },
    );
    p.text(
        pos2(r.left() + 29., r.center().y),
        Align2::CENTER_CENTER,
        "Off",
        bold(13.),
        if on { SECONDARY } else { TEXT },
    );
    p.text(
        pos2(r.right() - 29., r.center().y),
        Align2::CENTER_CENTER,
        "On",
        bold(13.),
        if on { ON_ACCENT } else { MUTED },
    );
    focus(ui, &res, 19);
    res.on_hover_cursor(egui::CursorIcon::PointingHand)
}
pub(super) fn glass() -> egui::Frame {
    egui::Frame::new()
        .fill(C::from_rgba_unmultiplied(36, 45, 54, 230))
        .stroke((1., C::from_white_alpha(27)))
        .corner_radius(12)
        .inner_margin(22)
        .shadow(egui::epaint::Shadow {
            offset: [0, 10],
            blur: 32,
            spread: 1,
            color: C::from_black_alpha(102),
        })
}
pub(super) fn gradient(p: &Painter, rect: Rect) {
    let mut mesh = egui::Mesh::default();
    for (point, color) in [
        (rect.left_top(), BG),
        (rect.right_top(), C::from_rgb(19, 25, 31)),
        (rect.right_bottom(), C::from_rgb(21, 31, 38)),
        (rect.left_bottom(), BG),
    ] {
        mesh.colored_vertex(point, color);
    }
    mesh.add_triangle(0, 1, 2);
    mesh.add_triangle(0, 2, 3);
    p.add(mesh);
}
pub(super) fn idle_background(ctx: &egui::Context) -> TextureHandle {
    // A fixed, pre-blurred backdrop lets an idle host sleep between input events.
    let mut im = image::RgbImage::from_fn(272, 176, |x, y| {
        let (x, y) = (x as f32, y as f32);
        let glow = ((-((x - 137.) / 91.).powi(2) - ((y - 83.) / 58.).powi(2)).exp()) * 0.65;
        let mut c = [16. + 5. * glow, 20. + 17. * glow, 25. + 18. * glow];
        for (cx, cy, w, h) in [
            (20., 98., 68., 45.),
            (136., 65., 82., 49.),
            (252., 99., 65., 44.),
        ] {
            let edge = ((x - cx).abs() - w * 0.5).max((y - cy).abs() - h * 0.5);
            let desk = ((x - cx).abs() - w * 0.23).max((y - cy - h * 0.5 - 6.).abs() - 0.6);
            let a = 0.73 * (-edge.abs() / 1.5).exp() + 0.17 * (-desk.abs() / 1.7).exp();
            c[0] += a * 47.;
            c[1] += a * 126.;
            c[2] += a * 118.;
        }
        image::Rgb(c.map(|v| v as u8))
    });
    im = image::imageops::blur(&im, 5.);
    ctx.load_texture(
        "Host backdrop",
        ColorImage::from_rgb([272, 176], im.as_raw()),
        TextureOptions::LINEAR,
    )
}
pub(super) fn paint_texture(ui: &Ui, t: &TextureHandle, r: Rect) {
    ui.painter().image(
        t.id(),
        r,
        Rect::from_min_max(Pos2::ZERO, pos2(1., 1.)),
        C::WHITE,
    );
}
pub(super) fn blurred(ctx: &egui::Context, source: &ColorImage) -> TextureHandle {
    let [w, h] = source.size;
    let stride = w.max(h).div_ceil(300).max(1);
    let reduced = image::RgbImage::from_fn(
        w.div_ceil(stride) as u32,
        h.div_ceil(stride) as u32,
        |x, y| {
            let c = source.pixels[y as usize * stride * w + x as usize * stride];
            image::Rgb([c.r(), c.g(), c.b()])
        },
    );
    let im = image::imageops::blur(
        &reduced,
        (32. * ctx.pixels_per_point() / stride as f32).max(1.),
    );
    ctx.load_texture(
        "Modal backdrop",
        ColorImage::from_rgb([im.width() as usize, im.height() as usize], im.as_raw()),
        TextureOptions::LINEAR,
    )
}
pub(super) fn mini(ui: &mut Ui, kind: Icon, text: &str, color: C) {
    ui.horizontal(|ui| {
        let (r, _) = ui.allocate_exact_size(Vec2::splat(15.), Sense::hover());
        glyph(ui.painter(), r.center(), 15., kind, color);
        ui.add(egui::Label::new(RichText::new(text).size(12.).color(color)).truncate())
            .on_hover_text(text);
    });
}
pub(super) fn separator(ui: &mut Ui) {
    let (rect, _) = ui.allocate_exact_size(vec2(1., 25.), Sense::hover());
    ui.painter()
        .vline(rect.center().x, rect.y_range(), (1., BORDER));
}
pub(super) fn clipped_text(ui: &Ui, pos: Pos2, width: f32, value: &str, font: FontId, col: C) {
    let mut job = egui::text::LayoutJob::simple_singleline(value.to_owned(), font, col);
    job.wrap.max_width = width;
    job.wrap.max_rows = 1;
    job.wrap.break_anywhere = true;
    let galley = ui.painter().layout_job(job);
    ui.painter().galley(pos, galley, col);
}
pub(super) fn field(
    ui: &mut Ui,
    label: &str,
    value: &mut String,
    hint: &str,
    secret: bool,
) -> Response {
    let l = ui.label(RichText::new(label).font(bold(13.)).color(SECONDARY));
    let r = ui.add(
        egui::TextEdit::singleline(value)
            .hint_text(hint)
            .password(secret)
            .desired_width(f32::INFINITY)
            .margin(egui::Margin::symmetric(10, 8)),
    );
    r.labelled_by(l.id)
}
pub(super) fn modal_id() -> Id {
    Id::new("zet-dialog")
}
