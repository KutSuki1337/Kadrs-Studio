use super::*;
use kadrs::projection_settings::{ProjectionDirection, ProjectionEase, TransitionProjection};

pub(super) const FLAT: [TransitionKind; 4] = [
    TransitionKind::Dissolve,
    TransitionKind::DipToBlack,
    TransitionKind::WipeLeft,
    TransitionKind::SlideLeft,
];

pub(super) const PROJECTIVE: [TransitionKind; 3] = [
    TransitionKind::PerspectiveFlip,
    TransitionKind::PerspectiveSwing,
    TransitionKind::PerspectivePush,
];

pub(super) fn short_label(kind: TransitionKind) -> &'static str {
    match kind {
        TransitionKind::PerspectiveFlip => "3D FLIP",
        TransitionKind::PerspectiveSwing => "3D SWING",
        TransitionKind::PerspectivePush => "3D PUSH",
        TransitionKind::Dissolve => "DISSOLVE",
        TransitionKind::DipToBlack => "DIP",
        TransitionKind::WipeLeft => "WIPE",
        TransitionKind::SlideLeft => "SLIDE",
        TransitionKind::Graph => "LAB",
    }
}

pub(super) fn form(
    ui: &mut egui::Ui,
    clip_id: u64,
    kind: &mut TransitionKind,
    projection: &mut TransitionProjection,
) {
    egui::ComboBox::from_id_salt(("transition", clip_id))
        .selected_text(transition_name(*kind))
        .width(ui.available_width())
        .show_ui(ui, |ui| {
            section(ui, "STANDARD", SOFT);
            for v in FLAT {
                ui.selectable_value(kind, v, transition_name(v));
            }
            ui.separator();
            section(ui, "PERSPECTIVE / CPU", AQUA);
            for v in PROJECTIVE {
                ui.selectable_value(kind, v, transition_name(v));
            }
        });
    egui::CollapsingHeader::new("Perspective presets")
        .id_salt(("perspective", clip_id))
        .default_open(kind.is_projective())
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                let w =
                    ((ui.available_width() - 2.0 * ui.spacing().item_spacing.x) / 3.0).max(46.0);
                for v in PROJECTIVE {
                    let is_selected = *kind == v;
                    let response = ui.vertical(|ui| {
                        diagram(ui, w, v, is_selected);
                        let response = ui.add_sized(
                            [w, 22.0],
                            egui::Button::new(match v {
                                TransitionKind::PerspectiveFlip => "Flip",
                                TransitionKind::PerspectiveSwing => "Swing",
                                _ => "Push",
                            })
                            .selected(is_selected),
                        );
                        if response.clicked() {
                            *kind = v;
                        }
                        response
                    });
                    response.inner.on_hover_text(match v {
                        TransitionKind::PerspectiveFlip => "A card turns around its vertical axis.",
                        TransitionKind::PerspectiveSwing => {
                            "Two planes swing across at different depths."
                        }
                        _ => "The layers pass through a moving field of view.",
                    });
                }
            });
        });
    if !kind.is_projective() {
        return;
    }
    ui.horizontal_wrapped(|ui| {
        ui.label("Direction");
        ui.selectable_value(&mut projection.direction, ProjectionDirection::Left, "Left");
        ui.selectable_value(
            &mut projection.direction,
            ProjectionDirection::Right,
            "Right",
        );
    });
    ui.horizontal_wrapped(|ui| {
        ui.label("Motion");
        ui.selectable_value(&mut projection.ease, ProjectionEase::Linear, "Linear");
        ui.selectable_value(&mut projection.ease, ProjectionEase::Smooth, "Smooth");
    });
    ui.add(
        egui::Slider::new(&mut projection.strength, 25..=100)
            .suffix("%")
            .text("Depth"),
    );
    ui.label(
        Rich::new("Full-size render  ·  linear audio crossfade")
            .small()
            .color(SOFT),
    );
}

fn diagram(ui: &mut egui::Ui, width: f32, kind: TransitionKind, active: bool) {
    let (r, _) = ui.allocate_exact_size(egui::vec2(width, 39.0), Sense::hover());
    let p = ui.painter_at(r);
    p.rect_filled(r, 4.0, MON);
    p.rect_stroke(
        r,
        4.0,
        Stroke::new(1.0_f32, if active { AQUA } else { BORDER }),
        egui::StrokeKind::Inside,
    );
    let at = |x: f32, y: f32| egui::pos2(r.left() + x * r.width(), r.top() + y * r.height());
    let plane = |points: &[(f32, f32)], color: C| {
        p.add(egui::Shape::convex_polygon(
            points.iter().map(|(x, y)| at(*x, *y)).collect(),
            color.gamma_multiply(0.23),
            Stroke::new(1.2_f32, color),
        ));
    };
    match kind {
        TransitionKind::PerspectiveFlip => {
            plane(
                &[(0.20, 0.27), (0.52, 0.12), (0.52, 0.89), (0.20, 0.73)],
                BLUE,
            );
            plane(
                &[(0.52, 0.12), (0.80, 0.34), (0.80, 0.66), (0.52, 0.89)],
                AQUA,
            );
        }
        TransitionKind::PerspectiveSwing => {
            plane(
                &[(0.49, 0.18), (0.89, 0.25), (0.84, 0.71), (0.42, 0.83)],
                AQUA,
            );
            plane(
                &[(0.11, 0.23), (0.52, 0.13), (0.56, 0.78), (0.08, 0.86)],
                VIOLET,
            );
        }
        _ => {
            plane(
                &[(0.29, 0.35), (0.72, 0.30), (0.70, 0.68), (0.26, 0.64)],
                AQUA,
            );
            plane(
                &[(0.10, 0.25), (0.86, 0.11), (0.88, 0.88), (0.12, 0.78)],
                BLUE,
            );
        }
    }
}
