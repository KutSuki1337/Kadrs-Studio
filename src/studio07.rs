use super::*;
use kadrs::motion_blur::{BlurQuality, MotionBlur};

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
                    ui.label("Качество");
                    for (quality, label) in [
                        (BlurQuality::Fast, "Быстро"),
                        (BlurQuality::Balanced, "Баланс"),
                        (BlurQuality::High, "Высокое"),
                    ] {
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
