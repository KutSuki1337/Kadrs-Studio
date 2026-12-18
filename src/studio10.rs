use super::*;
use kadrs::caption_model::{
    CaptionText, TitleDecoration, TitleFont, TitleStyle, MAX_CAPTION_END_MS, MAX_CAPTION_TEXT_BYTES,
};

pub(super) const CAPTION_COLOR: C = C::from_rgb(130, 212, 230);

#[derive(Default)]
pub(super) struct CaptionUi {
    pub(super) open: bool,
    query: String,
    replace: Option<Replacement>,
}

struct Replacement {
    label: String,
    cues: Vec<CaptionText>,
}

enum Action {
    Import,
    Export,
    Add,
    Toggle(bool),
    Inspect(u64, u64),
}

impl Studio {
    pub(super) fn new_caption(&mut self) {
        let start_ms = self.at.min(MAX_CAPTION_END_MS.saturating_sub(1));
        let input = CaptionText {
            start_ms,
            end_ms: start_ms.saturating_add(1800).min(MAX_CAPTION_END_MS),
            text: "New subtitle".into(),
        };
        if let Some(id) = self.mutate(|t| t.add_caption(input)) {
            self.select(Selection::Caption(id));
            self.caption10.open = false;
            self.note("Subtitle added at the playhead.");
        }
    }

    pub(super) fn import_subtitles(&mut self, path: PathBuf) {
        match kadrs::srt::read(&path) {
            Ok(cues) if cues.is_empty() => self.err("The SRT contains no subtitles."),
            Ok(cues) => {
                let replacement = Replacement {
                    label: name(&path),
                    cues,
                };
                if self.cut.captions.is_empty() {
                    self.install_captions(replacement);
                } else {
                    self.caption10.replace = Some(replacement);
                }
            }
            Err(error) => self.err(format!("Could not import SRT: {error:#}")),
        }
    }

    fn install_captions(&mut self, replacement: Replacement) {
        let count = replacement.cues.len();
        if self
            .mutate(|t| t.replace_captions(replacement.cues))
            .is_some()
        {
            if let Some(cue) = self.cut.captions.first() {
                let (id, at) = (cue.id, cue.start_ms);
                self.seek(at);
                self.select(Selection::Caption(id));
            }
            self.caption10.open = false;
            self.note(format!(
                "Imported {count} subtitles from {}.",
                replacement.label
            ));
        }
    }

    pub(super) fn export_subtitles(&mut self, path: PathBuf) {
        let cues = self
            .cut
            .captions
            .iter()
            .map(|cue| CaptionText {
                start_ms: cue.start_ms,
                end_ms: cue.end_ms,
                text: cue.text.clone(),
            })
            .collect::<Vec<_>>();
        if cues.is_empty() {
            self.err("There are no subtitles to export.");
            return;
        }
        let path = ext(path, "srt");
        match kadrs::srt::write_new(&path, &cues) {
            Ok(()) => self.note(format!("Saved standalone SRT: {}", name(&path))),
            Err(error) => self.err(format!("Could not export SRT: {error:#}")),
        }
    }

    pub(super) fn caption_window(&mut self, ctx: &egui::Context) {
        let mut open = self.caption10.open;
        let mut action = None;
        if open {
            egui::Window::new("Subtitles")
                .open(&mut open)
                .default_width(420.0)
                .resizable(true)
                .show(ctx, |ui| {
                    let count = self.cut.captions.len();
                    ui.horizontal(|ui| {
                        section(ui, "CAPTION TRACK", CAPTION_COLOR);
                        ui.label(
                            Rich::new(format!("{count} cues"))
                                .small()
                                .monospace()
                                .color(SOFT),
                        );
                    });
                    ui.horizontal_wrapped(|ui| {
                        if ui.button("Import SRT").clicked() {
                            action = Some(Action::Import);
                        }
                        if ui
                            .add_enabled(count > 0, egui::Button::new("Export SRT"))
                            .clicked()
                        {
                            action = Some(Action::Export);
                        }
                        if ui.button("+ Cue").clicked() {
                            action = Some(Action::Add);
                        }
                    });
                    let mut visible = self.cut.captions_visible;
                    if ui
                        .checkbox(&mut visible, "Burn subtitles into video")
                        .changed()
                    {
                        action = Some(Action::Toggle(visible));
                    }
                    ui.weak(
                        "Burn appears in preview and MP4. Export SRT saves a separate text file.",
                    );
                    if count == 0 {
                        ui.separator();
                        ui.weak("Import local captions or add a cue at the playhead.");
                    } else {
                        ui.separator();
                        ui.add(
                            egui::TextEdit::singleline(&mut self.caption10.query)
                                .hint_text("Find subtitle text…")
                                .desired_width(f32::INFINITY),
                        );
                        let query = self.caption10.query.to_lowercase();
                        egui::ScrollArea::vertical()
                            .id_salt("caption-index")
                            .max_height(280.0)
                            .show(ui, |ui| {
                                for cue in &self.cut.captions {
                                    if !query.is_empty()
                                        && !cue.text.to_lowercase().contains(&query)
                                    {
                                        continue;
                                    }
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            Rich::new(time(cue.start_ms))
                                                .monospace()
                                                .small()
                                                .color(CAPTION_COLOR),
                                        );
                                        let first = cue.text.lines().next().unwrap_or("");
                                        if ui
                                            .add(
                                                egui::Label::new(first)
                                                    .truncate()
                                                    .sense(Sense::click()),
                                            )
                                            .on_hover_text("Select and edit this cue")
                                            .clicked()
                                        {
                                            action = Some(Action::Inspect(cue.id, cue.start_ms));
                                        }
                                    });
                                }
                            });
                    }
                });
        }
        self.caption10.open = open;
        match action {
            Some(Action::Import) => {
                self.stop();
                if let Some(path) = rfd::FileDialog::new()
                    .set_title("Import local subtitle file")
                    .add_filter("SubRip subtitles", &["srt"])
                    .pick_file()
                {
                    self.import_subtitles(path);
                }
            }
            Some(Action::Export) => {
                let suggested = self
                    .file
                    .as_deref()
                    .and_then(Path::file_stem)
                    .and_then(|stem| stem.to_str())
                    .unwrap_or("captions");
                if let Some(path) = rfd::FileDialog::new()
                    .set_title("Export standalone SRT")
                    .set_file_name(format!("{suggested}.srt"))
                    .add_filter("SubRip subtitles", &["srt"])
                    .save_file()
                {
                    self.export_subtitles(path);
                }
            }
            Some(Action::Add) => self.new_caption(),
            Some(Action::Toggle(visible)) => {
                if self
                    .mutate(|t| {
                        t.captions_visible = visible;
                        Ok(())
                    })
                    .is_some()
                {
                    self.note(if visible {
                        "Subtitles will be burned into video."
                    } else {
                        "Subtitles hidden from preview and MP4. SRT export is unchanged."
                    });
                }
            }
            Some(Action::Inspect(id, at)) => {
                self.seek(at);
                self.select(Selection::Caption(id));
                self.caption10.open = false;
            }
            None => {}
        }

        if let Some(pending) = &self.caption10.replace {
            let mut replace = None;
            egui::Window::new("Replace subtitles?")
                .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
                .collapsible(false)
                .resizable(false)
                .show(ctx, |ui| {
                    ui.label(format!(
                        "Replace {} existing cues with {} from {}?",
                        self.cut.captions.len(),
                        pending.cues.len(),
                        pending.label
                    ));
                    ui.weak("This edits only the caption track. You can Undo it.");
                    ui.horizontal(|ui| {
                        if ui.button("Replace subtitle track").clicked() {
                            replace = Some(true);
                        }
                        if ui.button("Cancel").clicked() {
                            replace = Some(false);
                        }
                    });
                });
            if let Some(commit) = replace {
                let replacement = self.caption10.replace.take();
                if let Some(replacement) = replacement.filter(|_| commit) {
                    self.install_captions(replacement);
                }
            }
        }
    }
}

pub(super) fn cue_form(ui: &mut egui::Ui, cue: &mut kadrs::caption_model::CaptionCue) -> bool {
    section(ui, "CC / SUBTITLE CUE", CAPTION_COLOR);
    ui.add(
        egui::TextEdit::multiline(&mut cue.text)
            .desired_rows(5)
            .desired_width(f32::INFINITY)
            .hint_text("Subtitle text")
            .char_limit(MAX_CAPTION_TEXT_BYTES),
    );
    let bytes = cue.text.len();
    ui.label(
        Rich::new(format!("{bytes} / {MAX_CAPTION_TEXT_BYTES} UTF-8 bytes"))
            .small()
            .color(if bytes > MAX_CAPTION_TEXT_BYTES {
                C::LIGHT_RED
            } else {
                SOFT
            }),
    );
    number(ui, "Start (ms)", &mut cue.start_ms, 0, MAX_CAPTION_END_MS);
    number(ui, "End (ms)", &mut cue.end_ms, 1, MAX_CAPTION_END_MS);
    ui.label(
        Rich::new(format!("{} → {}", time(cue.start_ms), time(cue.end_ms)))
            .small()
            .monospace()
            .color(CAPTION_COLOR),
    );
    ui.weak("This cue belongs to the subtitle track, not to the underlying video clip.");
    ui.button("Apply subtitle").clicked()
}

pub(super) fn title_style_form(ui: &mut egui::Ui, id: u64, style: &mut TitleStyle) {
    egui::ComboBox::from_id_salt(("title-font", id))
        .selected_text(match style.font {
            TitleFont::Sans => "Ubuntu Sans (Light)",
            TitleFont::Mono => "Hack Mono",
        })
        .show_ui(ui, |ui| {
            ui.selectable_value(&mut style.font, TitleFont::Sans, "Ubuntu Sans (Light)");
            ui.selectable_value(&mut style.font, TitleFont::Mono, "Hack Mono");
        });
    ui.horizontal_wrapped(|ui| {
        ui.selectable_value(&mut style.decoration, TitleDecoration::None, "Default");
        ui.selectable_value(&mut style.decoration, TitleDecoration::Box, "Background");
        ui.selectable_value(&mut style.decoration, TitleDecoration::Outline, "Outline");
    });
    if style.decoration != TitleDecoration::None {
        ui.horizontal(|ui| {
            ui.label(if style.decoration == TitleDecoration::Box {
                "Background color"
            } else {
                "Outline color"
            });
            ui.color_edit_button_srgb(&mut style.decoration_color);
        });
    }
}
