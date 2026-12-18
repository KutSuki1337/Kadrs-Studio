use super::*;
use kadrs::{grade::ColorGrade, retime::Retime};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Forward,
    Reverse,
    Freeze,
}

pub(super) struct MotionControls {
    mode: Mode,
    speed: f32,
    freeze_source_ms: u64,
    freeze_duration_ms: u64,
    pub(super) grade: ColorGrade,
}
impl Default for MotionControls {
    fn default() -> Self {
        Self {
            mode: Mode::Forward,
            speed: 1.0,
            freeze_source_ms: 0,
            freeze_duration_ms: 1200,
            grade: ColorGrade::default(),
        }
    }
}
impl MotionControls {
    pub(super) fn read(&mut self, cut: &Timeline, selection: Option<Selection>) {
        *self = Self::default();
        let Some(sel) = selection else {
            return;
        };
        let id = match sel {
            Selection::Video(id) | Selection::Overlay(id) => id,
            _ => return,
        };
        self.grade = cut.color_grades.get(&id).copied().unwrap_or_default();
        if matches!(sel, Selection::Video(_)) {
            self.freeze_source_ms = cut
                .base
                .clips
                .iter()
                .find(|c| c.id == id)
                .map_or(0, |c| c.in_ms);
            match cut.primary_retime(id) {
                Retime::Forward { speed } => self.speed = speed,
                Retime::Reverse { speed } => {
                    self.mode = Mode::Reverse;
                    self.speed = speed;
                }
                Retime::Freeze {
                    source_ms,
                    duration_ms,
                } => {
                    self.mode = Mode::Freeze;
                    self.freeze_source_ms = source_ms;
                    self.freeze_duration_ms = duration_ms;
                }
            }
        }
    }

    pub(super) fn retime(&self) -> Retime {
        match self.mode {
            Mode::Forward => Retime::Forward { speed: self.speed },
            Mode::Reverse => Retime::Reverse { speed: self.speed },
            Mode::Freeze => Retime::Freeze {
                source_ms: self.freeze_source_ms,
                duration_ms: self.freeze_duration_ms,
            },
        }
    }

    pub(super) fn speed_form(
        &mut self,
        ui: &mut egui::Ui,
        clip: &Clip,
        source_at_playhead: Option<u64>,
    ) -> bool {
        let mut apply = false;
        egui::CollapsingHeader::new("Воспроизведение")
            .id_salt(("retime",clip.id)).default_open(true).show(ui,|ui|{
            ui.horizontal_wrapped(|ui|{
                ui.selectable_value(&mut self.mode,Mode::Forward,"Вперёд");
                ui.selectable_value(&mut self.mode,Mode::Reverse,"Назад");
                ui.selectable_value(&mut self.mode,Mode::Freeze,"Стоп-кадр");
            });
            match self.mode{
                Mode::Forward|Mode::Reverse=>{
                    ui.add(egui::Slider::new(&mut self.speed,0.25..=4.0).logarithmic(true).suffix("×").text("Скорость"));
                    ui.horizontal_wrapped(|ui|{
                        for (label,speed) in [("0.5×",0.5),("1×",1.0),("2×",2.0),("4×",4.0)]{
                            if ui.small_button(label).clicked(){self.speed=speed;}
                        }
                    });
                    if self.mode==Mode::Forward {
                        ui.weak("Меняет темп оригинального звука, сохраняя его высоту.");
                    } else {
                        ui.weak("Разворачивает видео и оригинальный звук. Доступно для коротких фрагментов.");
                    }
                }
                Mode::Freeze=>{
                    if ui.add_enabled(source_at_playhead.is_some(),egui::Button::new("Кадр под курсором")).clicked(){
                        if let Some(at)=source_at_playhead{self.freeze_source_ms=at;}
                    }
                    let max=clip.out_ms.saturating_sub(1).max(clip.in_ms);
                    number(ui,"Время в исходнике, мс",&mut self.freeze_source_ms,clip.in_ms,max);
                    number(ui,"Длительность, мс",&mut self.freeze_duration_ms,1,60_000);
                    ui.weak("Удерживает выбранный кадр и выключает только исходный звук этого клипа.");
                }
            }
            ui.label(Rich::new(format!("Длительность V1  {}",time(self.retime().duration_ms(clip.duration_ms())))).monospace().color(BLUE));
            ui.weak("Следующие клипы V1 сдвинутся. Позиции слоёв, титров и отдельного звука не изменятся.");
            if ui.button("Применить скорость").clicked(){apply=true;}
        });
        apply
    }

    pub(super) fn grade_form(&mut self, ui: &mut egui::Ui, id: u64) -> bool {
        self.grade_form_with_presentation(ui, id, false)
    }

    pub(super) fn ordinary_grade_form(&mut self, ui: &mut egui::Ui, id: u64) -> bool {
        self.grade_form_with_presentation(ui, id, true)
    }

    fn grade_form_with_presentation(&mut self, ui: &mut egui::Ui, id: u64, refined: bool) -> bool {
        let mut apply = false;
        egui::CollapsingHeader::new("Цветокоррекция")
            .id_salt(("grade", id))
            .show(ui, |ui| {
                let spacing = ui.spacing().item_spacing;
                if refined {
                    ui.spacing_mut().item_spacing = egui::vec2(4.0, 2.0);
                    // The single-word saturation role must not be broken just
                    // to fit beside a number. Keep the same stock rail and
                    // numeric editor with one fixed visual order at all widths.
                    ordinary_grade_slider(ui, &mut self.grade.brightness, -0.35..=0.35, "Яркость");
                    ordinary_grade_slider(ui, &mut self.grade.contrast, 0.5..=1.5, "Контраст");
                    ordinary_grade_slider(ui, &mut self.grade.saturation, 0.0..=2.0, "Насыщенность");
                    ordinary_grade_slider(ui, &mut self.grade.gamma, 0.5..=2.0, "Гамма");
                    ui.add_space(3.0);
                } else {
                    ui.add(egui::Slider::new(&mut self.grade.brightness, -0.35..=0.35).text("Яркость"));
                    ui.add(egui::Slider::new(&mut self.grade.contrast, 0.5..=1.5).text("Контраст"));
                    ui.add(
                        egui::Slider::new(&mut self.grade.saturation, 0.0..=2.0).text("Насыщенность"),
                    );
                    ui.add(egui::Slider::new(&mut self.grade.gamma, 0.5..=2.0).text("Гамма"));
                }
                let actions = |ui: &mut egui::Ui| {
                    if ui.button("Применить цвет").clicked() {
                        apply = true;
                    }
                    if ui.small_button("Сбросить цвет").clicked() {
                        self.grade = ColorGrade::default();
                        apply = true;
                    }
                };
                if refined {
                    ui.horizontal_wrapped(actions);
                    ui.spacing_mut().item_spacing = spacing;
                } else {
                    ui.horizontal(actions);
                }
                let grade_note =
                    "Цвет меняется до переходов и масок в этом клипе. Исходный файл не изменяется.";
                if refined {
                    ui.label(Rich::new(grade_note).color(design::MUTED));
                } else {
                    ui.weak(grade_note);
                }
            });
        apply
    }
}

fn ordinary_grade_slider(
    ui: &mut egui::Ui,
    value: &mut f32,
    range: std::ops::RangeInclusive<f32>,
    caption: &str,
) {
    let caption = ui.add(
        egui::Label::new(Rich::new(caption).size(11.0))
            .extend()
            .selectable(false),
    );
    ui.add(egui::Slider::new(value, range)).labelled_by(caption.id);
}

pub(super) fn speed_label(r: Retime) -> Option<String> {
    match r {
        Retime::Forward { speed } if speed == 1.0 => None,
        Retime::Forward { speed } => Some(format!("{speed:.2}x")),
        Retime::Reverse { speed } => Some(format!("REV {speed:.2}x")),
        Retime::Freeze { .. } => Some("FREEZE".into()),
    }
}
