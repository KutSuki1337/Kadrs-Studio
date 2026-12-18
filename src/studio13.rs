use super::*;
use kadrs::export_settings::{ExportSettings, VideoRate};

const DIALOG_ID: &str = "kadrs.export.settings.v13";

const SIZES: [(u32, u32, &str); 8] = [
    (640, 360, "360p"),
    (854, 480, "480p"),
    (1280, 720, "720p"),
    (1920, 1080, "1080p"),
    (2560, 1440, "1440p"),
    (3840, 2160, "2160p"),
    (1080, 1920, "9:16"),
    (1080, 1080, "1:1"),
];
const FRAME_RATES: [u32; 9] = [24, 25, 30, 48, 50, 60, 90, 100, 120];

#[derive(Default)]
pub(super) struct ExportUi {
    open: bool,
    draft: Option<Draft>,
}

impl ExportUi {
    pub(super) fn is_open(&self) -> bool {
        self.open
    }
}

struct Draft {
    settings: ExportSettings,
    preset: Preset,
    crf: u8,
    target_kbps: u32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Preset {
    Project,
    Master,
    Youtube,
    Manual,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RateMode {
    Quality,
    Target,
}

#[derive(Clone, Copy)]
enum Action {
    Close,
    Picker,
    #[cfg(debug_assertions)]
    PreparedPath,
}

impl Draft {
    fn new(settings: ExportSettings) -> Self {
        let mut draft = Self {
            settings,
            preset: Preset::Project,
            crf: 18,
            target_kbps: 24_000,
        };
        draft.remember_rate();
        draft
    }

    fn set_preset(&mut self, settings: ExportSettings, preset: Preset) {
        self.settings = settings;
        self.preset = preset;
        self.remember_rate();
    }

    fn remember_rate(&mut self) {
        match self.settings.video_rate {
            VideoRate::Crf(crf) => self.crf = crf,
            VideoRate::TargetKbps(kbps) => self.target_kbps = kbps,
        }
    }

    fn rate_mode(&self) -> RateMode {
        match self.settings.video_rate {
            VideoRate::Crf(_) => RateMode::Quality,
            VideoRate::TargetKbps(_) => RateMode::Target,
        }
    }

    fn set_rate_mode(&mut self, mode: RateMode) {
        if self.rate_mode() != mode {
            self.remember_rate();
            self.settings.video_rate = match mode {
                RateMode::Quality => VideoRate::Crf(self.crf),
                RateMode::Target => VideoRate::TargetKbps(self.target_kbps),
            };
            self.preset = Preset::Manual;
        }
    }

    fn set_size(&mut self, width: u32, height: u32) {
        if (width, height) != (self.settings.width, self.settings.height) {
            (self.settings.width, self.settings.height) = (width, height);
            self.preset = Preset::Manual;
        }
    }

    fn set_fps(&mut self, fps: u32) {
        if self.settings.fps != fps {
            self.settings.fps = fps;
            self.preset = Preset::Manual;
        }
    }
}

impl Studio {
    pub(super) fn export_dialog_open(&mut self, ctx: &egui::Context) {
        if self.len() == 0 || self.progress.is_some() {
            return;
        }
        let current = ExportSettings::from_timeline(&self.cut);
        let draft = self
            .export13
            .draft
            .get_or_insert_with(|| Draft::new(current));
        if draft.preset == Preset::Project {
            draft.set_preset(current, Preset::Project);
        }
        if self.cut.native_v1.is_some() {
            draft.set_fps(current.fps);
        }
        self.export13.open = true;
        ctx.request_repaint();
    }

    pub(super) fn export_dialog(&mut self, ctx: &egui::Context) {
        if !self.export13.open {
            return;
        }
        if self.len() == 0 || self.progress.is_some() {
            self.export13.open = false;
            return;
        }
        let from_timeline = ExportSettings::from_timeline(&self.cut);
        let locked_fps = self.cut.native_v1.is_some().then_some(from_timeline.fps);
        let has_motion_match = self.cut.has_motion_transitions();
        let Some(draft) = self.export13.draft.as_mut() else {
            self.export13.open = false;
            return;
        };
        #[cfg(debug_assertions)]
        let prepared = self.qa.is_some();
        #[cfg(not(debug_assertions))]
        let prepared = false;
        let screen = ctx.screen_rect();
        let width = (screen.width() - 52.0).clamp(280.0, 536.0);
        let body_height = (screen.height() - 176.0).clamp(160.0, 620.0);
        let frame = egui::Frame::popup(&ctx.style())
            .fill(design::PANEL)
            .stroke(egui::Stroke::new(1.0_f32, design::LINE))
            .corner_radius(6_u8)
            .inner_margin(16);
        let response = egui::Modal::new(egui::Id::new(DIALOG_ID))
            .frame(frame)
            .backdrop_color(C::from_black_alpha(158))
            .show(ctx, |ui| {
                ui.set_width(width);
                show_settings(
                    ui,
                    draft,
                    &from_timeline,
                    body_height,
                    prepared,
                    locked_fps,
                    has_motion_match,
                )
            });
        let action = response
            .inner
            .or_else(|| response.should_close().then_some(Action::Close));
        if let Some(action) = action {
            self.export13.open = false;
            match action {
                Action::Close => {}
                Action::Picker => {
                    let settings = draft.settings;
                    match settings.validate() {
                        Ok(()) => self.export_configured_picker(ctx, settings),
                        Err(error) => self.err(format!("Не удалось настроить экспорт: {error:#}")),
                    }
                }
                #[cfg(debug_assertions)]
                Action::PreparedPath => {
                    let settings = draft.settings;
                    if let Some(dir) = self.qa.as_ref() {
                        self.export_configured(ctx, dir.join("gui-v13-custom.mp4"), settings);
                    }
                }
            }
        }
    }
}

fn show_settings(
    ui: &mut egui::Ui,
    draft: &mut Draft,
    timeline: &ExportSettings,
    body_height: f32,
    _prepared: bool,
    locked_fps: Option<u32>,
    has_motion_match: bool,
) -> Option<Action> {
    let mut action = None;
    ui.horizontal(|ui| {
        ui.heading(Rich::new("Экспорт видео").strong().size(21.0));
        ui.label(Rich::new("MP4").monospace().small().color(design::MINT));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui
                .button("×")
                .on_hover_text("Закрыть настройки экспорта")
                .clicked()
            {
                action = Some(Action::Close);
            }
        });
    });
    ui.label(
        Rich::new(format!(
            "Холст проекта: {}×{} / {} кадр/с. Настройки ниже относятся только к файлу.",
            timeline.width, timeline.height, timeline.fps,
        ))
        .color(design::MUTED),
    );
    ui.add_space(design::SPACE);
    ui.separator();
    egui::ScrollArea::vertical()
        .id_salt("kadrs.export.options")
        .max_height(body_height)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            ui.add_space(design::SPACE);
            presets(ui, draft, timeline, locked_fps);
            ui.add_space(design::SPACE);
            ui.separator();
            picture(ui, draft, locked_fps);
            if has_motion_match && draft.settings.fps != timeline.fps {
                ui.colored_label(
                    design::MINT,
                    "При другой частоте согласование движения не применяется: экспорт использует обычный граф стыка. Настройки проекта не изменятся.",
                );
            }
            ui.add_space(design::SPACE);
            ui.separator();
            compression(ui, draft);
        });
    ui.add_space(design::SPACE);
    ui.separator();
    let validation = draft.settings.validate();
    if let Err(error) = &validation {
        let wrong_size = draft.settings.width % 2 != 0 || draft.settings.height % 2 != 0;
        let message = if wrong_size {
            format!(
                "Нечётный размер {}×{}: задайте чётную ширину и высоту.",
                draft.settings.width, draft.settings.height
            )
        } else {
            format!("Проверьте параметры: {error:#}")
        };
        ui.label(Rich::new(message).color(C::LIGHT_RED))
            .on_hover_text(format!("{error:#}"));
    } else {
        ui.label(
            Rich::new(summary(&draft.settings))
                .small()
                .monospace()
                .color(design::MINT),
        );
    }
    ui.horizontal_wrapped(|ui| {
        if ui.button("Отмена").clicked() {
            action = Some(Action::Close);
        }
        #[cfg(debug_assertions)]
        if _prepared
            && ui
                .add_enabled(
                    validation.is_ok(),
                    egui::Button::new("Экспорт QA по настройкам"),
                )
                .on_hover_text("Пишет gui-v13-custom.mp4 в тестовой папке тем же экспортом")
                .clicked()
        {
            action = Some(Action::PreparedPath);
        }
        let button = if validation.is_ok() {
            egui::Button::new(
                Rich::new("Выбрать файл…")
                    .strong()
                    .color(design::BACKGROUND),
            )
            .fill(design::MINT)
            .stroke(egui::Stroke::new(1.0_f32, design::MINT))
        } else {
            egui::Button::new("Выбрать файл…")
        };
        if ui.add_enabled(validation.is_ok(), button).clicked() {
            action = Some(Action::Picker);
        }
    });
    action
}

fn presets(
    ui: &mut egui::Ui,
    draft: &mut Draft,
    timeline: &ExportSettings,
    locked_fps: Option<u32>,
) {
    section(ui, "ПРОФИЛЬ", design::MINT);
    let youtube = draft.settings.youtube_sdr().and_then(|settings| {
        if locked_fps.is_some_and(|fps| fps != settings.fps) {
            anyhow::bail!("Профиль сменил бы точную частоту проекта.");
        }
        Ok(settings)
    });
    ui.horizontal_wrapped(|ui| {
        if ui
            .selectable_label(draft.preset == Preset::Project, "Из проекта")
            .on_hover_text("Размер и частота холста, прежнее кодирование по умолчанию")
            .clicked()
        {
            draft.set_preset(*timeline, Preset::Project);
        }
        if ui
            .selectable_label(draft.preset == Preset::Master, "Локальный мастер")
            .on_hover_text("Качественный локальный файл; размер и частота сохраняются")
            .clicked()
        {
            draft.set_preset(draft.settings.local_master(), Preset::Master);
        }
        let button = egui::Button::new("YouTube SDR").selected(draft.preset == Preset::Youtube);
        let response = ui
            .add_enabled(youtube.is_ok(), button)
            .on_hover_text("Рекомендуемые параметры загрузки для выбранного размера и частоты");
        match youtube {
            Ok(settings) if response.clicked() => draft.set_preset(settings, Preset::Youtube),
            Err(error) => {
                response.on_disabled_hover_text(format!(
                    "Профиль недоступен для текущего размера или частоты. {error:#}",
                ));
            }
            _ => {}
        }
    });
    ui.weak(match draft.preset {
        Preset::Project => "Как раньше: CRF 17 и AAC 192 кбит/с. Холст берётся из проекта.",
        Preset::Master => "CRF 12 и AAC 320 кбит/с. Это не экспорт без потерь.",
        Preset::Youtube => "Подбирает битрейты файла для загрузки. Не преобразует цвет в BT.709 и не гарантирует качество или частоту на YouTube.",
        Preset::Manual => "Настройки вручную. Проект и предпросмотр не изменятся.",
    });
}

fn picture(ui: &mut egui::Ui, draft: &mut Draft, locked_fps: Option<u32>) {
    section(ui, "РАЗМЕР И ЧАСТОТА", design::MINT);
    let mut width = draft.settings.width;
    let mut height = draft.settings.height;
    let mut fps = draft.settings.fps;
    ui.horizontal_wrapped(|ui| {
        let size_label = SIZES
            .iter()
            .find(|(w, h, _)| (*w, *h) == (width, height))
            .map_or_else(
                || format!("{width}×{height}"),
                |(_, _, label)| (*label).into(),
            );
        ui.label("Размер");
        egui::ComboBox::from_id_salt("kadrs.export.size")
            .width(88.0)
            .selected_text(size_label)
            .show_ui(ui, |ui| {
                for (w, h, label) in SIZES {
                    if ui
                        .selectable_label((width, height) == (w, h), format!("{label} • {w}×{h}"))
                        .clicked()
                    {
                        (width, height) = (w, h);
                    }
                }
            });
        ui.add(egui::DragValue::new(&mut width).speed(2.0).prefix("Ш "));
        ui.label("×");
        ui.add(egui::DragValue::new(&mut height).speed(2.0).prefix("В "));
    });
    ui.horizontal_wrapped(|ui| {
        ui.label("Частота");
        if let Some(native) = locked_fps {
            fps = native;
            ui.label(format!("{native} кадр/с · точно по проекту"))
                .on_hover_text(
                    "Проект с точными координатами V1 экспортируется на своей кадровой частоте.",
                );
        } else {
            egui::ComboBox::from_id_salt("kadrs.export.fps")
                .width(88.0)
                .selected_text(format!("{fps} кадр/с"))
                .show_ui(ui, |ui| {
                    for rate in FRAME_RATES {
                        ui.selectable_value(&mut fps, rate, format!("{rate} кадр/с"));
                    }
                });
            ui.add(egui::DragValue::new(&mut fps).speed(1.0).prefix("Кадр/с "));
        }
        if locked_fps.is_none_or(|native| native == 120)
            && ui
                .small_button("1440p / 120")
                .on_hover_text("2560×1440, 120 кадр/с. Битрейты не меняются.")
                .clicked()
        {
            (width, height, fps) = (2560, 1440, 120);
        }
    });
    draft.set_size(width, height);
    draft.set_fps(fps);
    ui.weak("Ширина и высота должны быть чётными.");
    if locked_fps.is_some() {
        ui.weak("Точная частота V1 фиксирована; размер и параметры сжатия меняются независимо.");
    } else {
        ui.weak("Если у исходника меньше кадров, часть повторится. Интерполяции нет.");
    }
}

fn compression(ui: &mut egui::Ui, draft: &mut Draft) {
    section(ui, "КОДИРОВАНИЕ", design::MINT);
    ui.horizontal_wrapped(|ui| {
        if ui
            .selectable_label(draft.rate_mode() == RateMode::Quality, "Качество (CRF)")
            .clicked()
        {
            draft.set_rate_mode(RateMode::Quality);
        }
        if ui
            .selectable_label(draft.rate_mode() == RateMode::Target, "Целевой битрейт")
            .clicked()
        {
            draft.set_rate_mode(RateMode::Target);
        }
    });
    match &mut draft.settings.video_rate {
        VideoRate::Crf(value) => {
            ui.horizontal_wrapped(|ui| {
                ui.label("CRF");
                if ui.add(egui::DragValue::new(value).speed(1.0)).changed() {
                    draft.crf = *value;
                    draft.preset = Preset::Manual;
                }
                ui.weak("Меньше CRF — выше качество и обычно больше файл.");
            });
        }
        VideoRate::TargetKbps(value) => {
            ui.horizontal_wrapped(|ui| {
                ui.label("Видео");
                if ui
                    .add(egui::DragValue::new(value).speed(100.0).suffix(" кбит/с"))
                    .changed()
                {
                    draft.target_kbps = *value;
                    draft.preset = Preset::Manual;
                }
                ui.weak("Цель с ограничением резких пиков. Фактический битрейт не фиксирован.");
            });
        }
    }
    ui.horizontal_wrapped(|ui| {
        ui.label("Аудио AAC");
        if ui
            .add(
                egui::DragValue::new(&mut draft.settings.audio_kbps)
                    .speed(8.0)
                    .suffix(" кбит/с"),
            )
            .changed()
        {
            draft.preset = Preset::Manual;
        }
        ui.weak("H.264 + AAC • локальная обработка на CPU");
    });
}

fn summary(settings: &ExportSettings) -> String {
    let rate = match settings.video_rate {
        VideoRate::Crf(value) => format!("CRF {value}"),
        VideoRate::TargetKbps(value) => format!("видео {value} кбит/с (цель)"),
    };
    format!(
        "{}×{} / {} кадр/с  ·  {rate}  ·  AAC {} кбит/с",
        settings.width, settings.height, settings.fps, settings.audio_kbps
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changing_rate_modes_keeps_both_typed_rate_values_and_independent_geometry() {
        let mut draft = Draft::new(ExportSettings::from_timeline(&Timeline::default()));
        draft.settings.video_rate = VideoRate::Crf(17);
        draft.set_size(2560, 1440);
        draft.set_fps(120);
        draft.set_rate_mode(RateMode::Target);
        draft.settings.video_rate = VideoRate::TargetKbps(35_000);
        draft.set_rate_mode(RateMode::Quality);
        assert!(matches!(draft.settings.video_rate, VideoRate::Crf(17)));
        draft.set_rate_mode(RateMode::Target);
        assert!(matches!(
            draft.settings.video_rate,
            VideoRate::TargetKbps(35_000)
        ));
        assert_eq!(
            (
                draft.settings.width,
                draft.settings.height,
                draft.settings.fps
            ),
            (2560, 1440, 120)
        );
        assert!(draft.settings.validate().is_ok());
    }

    #[test]
    fn resetting_export_draft_uses_timeline_dimensions_without_mutating_the_project() {
        let timeline = Timeline::default();
        let base = ExportSettings::from_timeline(&timeline);
        let mut draft = Draft::new(base);
        draft.set_size(2562, 1442);
        draft.set_fps(120);
        assert_eq!(
            (timeline.base.width, timeline.base.height, timeline.base.fps),
            (base.width, base.height, base.fps)
        );
        draft.set_preset(base, Preset::Project);
        assert_eq!(
            (timeline.base.width, timeline.base.height, timeline.base.fps),
            (
                draft.settings.width,
                draft.settings.height,
                draft.settings.fps
            )
        );
    }
}
