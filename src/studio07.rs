use super::*;
use kadrs::motion_blur::{BlurQuality, MotionBlur};

const QUALITY_HEADING: &str = "Качество";
const QUALITY_OPTIONS: [(BlurQuality, &str); 3] = [
    (BlurQuality::Fast, "Быстро"),
    (BlurQuality::Balanced, "Баланс"),
    (BlurQuality::High, "Высокое"),
];

fn can_group_quality_row(width: f32, options: f32, full: f32, pixels_per_point: f32) -> bool {
    pixels_per_point.is_finite()
        && pixels_per_point > 0.0
        && width.is_finite()
        && options.is_finite()
        && options > 0.0
        && full.is_finite()
        && full > options
        && width >= options + 2.0 / pixels_per_point
        && width < full
}

fn separate_quality_row(ui: &egui::Ui) -> bool {
    if ui.layout().main_dir != egui::Direction::LeftToRight {
        return false;
    }
    let gap = ui.spacing().item_spacing.x;
    let padding = ui.spacing().button_padding.x;
    if !gap.is_finite() || gap < 0.0 || !padding.is_finite() || padding < 0.0 {
        return false;
    }
    let text_width = |text, style| {
        egui::WidgetText::from(text)
            .into_galley(ui, Some(egui::TextWrapMode::Extend), f32::INFINITY, style)
            .size()
            .x
    };
    let options = QUALITY_OPTIONS
        .iter()
        .map(|&(_, label)| text_width(label, egui::TextStyle::Button) + 2.0 * padding)
        .sum::<f32>()
        + 2.0 * gap;
    let full = options + text_width(QUALITY_HEADING, egui::TextStyle::Body) + gap;
    can_group_quality_row(ui.available_width(), options, full, ui.pixels_per_point())
}

#[derive(Default)]
pub(super) struct BlurEditor {
    staged: MotionBlur,
    applied: MotionBlur,
}

pub(super) enum BlurAction {
    Apply(MotionBlur),
    Clear,
}

impl BlurEditor {
    pub(super) fn read(&mut self, cut: &Timeline, selection: Option<Selection>) {
        self.applied = match selection {
            Some(Selection::Video(id)) => cut.motion_blur(id).copied().unwrap_or_default(),
            _ => MotionBlur::default(),
        };
        self.staged = self.applied;
    }

    pub(super) fn form(
        &mut self,
        ui: &mut egui::Ui,
        id: u64,
        fps: u32,
        route_here: bool,
    ) -> Option<BlurAction> {
        let mut action = None;
        let response = egui::CollapsingHeader::new("Размытие в движении")
            .id_salt(("vector-blur", id))
            .default_open(true)
            .open(route_here.then_some(true))
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    let mut enabled = self.applied.is_active();
                    if ui.checkbox(&mut enabled, "Включено").changed() {
                        if enabled {
                            if !self.staged.is_active() {
                                self.staged.amount = 70;
                            }
                            action = Some(BlurAction::Apply(self.staged));
                        } else {
                            action = Some(BlurAction::Clear);
                        }
                    }
                    ui.label(Rich::new("ВЕКТОРНОЕ • CPU").small().color(design::MINT));
                });
                ui.add(egui::Slider::new(&mut self.staged.amount, 0..=100)
                    .suffix("%").text("Сила"));
                ui.add(egui::Slider::new(&mut self.staged.shutter_degrees, 1..=360)
                    .suffix("°").text("Затвор"));
                ui.label(Rich::new(format!(
                    "Выдержка {:.1} мс при {fps} кадр/с",
                    1000.0 * f64::from(self.staged.shutter_degrees) / (360.0 * f64::from(fps.max(1))),
                )).small().color(SOFT));
                ui.horizontal_wrapped(|ui| {
                    let separate_heading = separate_quality_row(ui);
                    ui.label(QUALITY_HEADING);
                    // Keep the existing selectable widgets together on the second row.
                    if separate_heading {
                        ui.end_row();
                    }
                    for (quality, label) in QUALITY_OPTIONS {
                        ui.selectable_value(&mut self.staged.quality, quality, label);
                    }
                });
                if ui.add_enabled(
                    self.staged != self.applied && (self.staged.is_active() || self.applied.is_active()),
                    egui::Button::new("Применить размытие"),
                ).clicked() {
                    action = Some(BlurAction::Apply(self.staged));
                }
                ui.weak("Сдвиг оценивается по участкам кадра. Области с ненадёжной оценкой могут остаться резкими.");
            });
        if route_here {
            response
                .header_response
                .scroll_to_me(Some(egui::Align::Min));
        }
        action
    }
}

#[cfg(test)]
mod tests {
    use super::can_group_quality_row;

    #[test]
    fn grouping_requires_a_complete_row_with_two_device_pixels_to_spare() {
        for ppp in [1.0, 1.25, 1.5, 2.0] {
            let start = 195.875 + 2.0 / ppp;
            assert!(!can_group_quality_row(start - 0.01, 195.875, 255.156, ppp));
            assert!(can_group_quality_row(start, 195.875, 255.156, ppp));
            assert!(can_group_quality_row(255.146, 195.875, 255.156, ppp));
            assert!(!can_group_quality_row(255.156, 195.875, 255.156, ppp));
        }
    }

    #[test]
    fn grouping_refuses_invalid_measurements() {
        for bad in [f32::NAN, f32::NEG_INFINITY, f32::INFINITY, -1.0, 0.0] {
            assert!(!can_group_quality_row(bad, 195.875, 255.156, 1.0));
            assert!(!can_group_quality_row(215.0, bad, 255.156, 1.0));
            assert!(!can_group_quality_row(215.0, 195.875, bad, 1.0));
            assert!(!can_group_quality_row(215.0, 195.875, 255.156, bad));
        }
        assert!(!can_group_quality_row(215.0, 195.875, 195.875, 1.0));
        assert!(!can_group_quality_row(215.0, 195.875, 195.0, 1.0));
    }
}
