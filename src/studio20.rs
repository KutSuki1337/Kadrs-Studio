//! Real J/L editing for the default embedded source audio. The project keeps
//! an ordinary audio clip and a model-owned link, not a copied media file.
use super::*;
use kadrs::timeline::Track;
use std::time::SystemTime;

const MODAL: &str = "kadrs.linked-audio.v20";
const TIME_LIMIT: i64 = 86_400_000;

#[derive(Default)]
pub(super) struct LinkedAudioUi {
    view: Option<View>,
    probe: Option<Probe>,
    notice: Option<(String, bool)>,
}
impl LinkedAudioUi {
    pub(super) fn is_open(&self) -> bool {
        self.view.is_some()
    }
    fn message(&mut self, text: impl Into<String>, warning: bool) {
        self.notice = Some((text.into(), warning));
    }
    fn close(&mut self) {
        self.view = None;
        self.notice = None;
    }
}

#[derive(Clone, Copy)]
pub(super) enum LinkOpen {
    Video(u64),
    Audio(u64),
    Picture(u64),
}

enum View {
    Detach(DetachDraft),
    Edit(EditDraft),
}

type StreamCheck = (u32, Stamp);
struct Probe {
    video_id: u64,
    result: mpsc::Receiver<Result<StreamCheck>>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
struct Stamp {
    len: u64,
    modified: Option<SystemTime>,
}
fn source_stamp(path: &Path) -> Result<Stamp> {
    let meta = std::fs::metadata(path).context("Исходный видеофайл недоступен")?;
    anyhow::ensure!(meta.is_file(), "Исходник не является обычным файлом");
    Ok(Stamp {
        len: meta.len(),
        modified: meta.modified().ok(),
    })
}
struct DetachDraft {
    clip: Clip,
    rev: u64,
    track: Option<u8>,
    source: Option<StreamCheck>,
}

#[derive(Clone, Copy)]
struct Anchor {
    left: u64,
    right: u64,
    in_ms: u64,
    video_id: u64,
    stream: u32,
}
#[derive(Clone, Copy, PartialEq)]
struct Fields {
    /// Signed audio program edges relative to picture.
    j: i64,
    l: i64,
    /// Difference of source-to-program offsets; positive delays sound.
    delay: i64,
    gain: f32,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Ranges {
    begin: u64,
    end: u64,
    source_in: u64,
    source_out: u64,
}
impl Anchor {
    fn fields(self, audio: &AudioClip) -> Fields {
        Fields {
            j: bounded_signed(i128::from(audio.start_ms) - i128::from(self.left)),
            l: bounded_signed(i128::from(audio.end_ms()) - i128::from(self.right)),
            delay: bounded_signed(
                (i128::from(audio.start_ms) - i128::from(audio.in_ms))
                    - (i128::from(self.left) - i128::from(self.in_ms)),
            ),
            gain: audio.gain,
        }
    }

    fn ranges(self, fields: Fields, source_end: u64, picture_end: u64) -> Result<Ranges> {
        let start = i128::from(self.left) + i128::from(fields.j);
        let end = i128::from(self.right) + i128::from(fields.l);
        anyhow::ensure!(start >= 0, "Край J выходит за начало таймлайна.");
        anyhow::ensure!(end > start, "Конец звука должен быть позже начала.");
        anyhow::ensure!(
            end <= i128::from(picture_end),
            "Край L выходит за конец дорожки V1."
        );
        let origin = i128::from(self.left) - i128::from(self.in_ms) + i128::from(fields.delay);
        let source_in = start - origin;
        let source_out = end - origin;
        anyhow::ensure!(
            source_in >= 0 && source_out <= i128::from(source_end),
            "В исходнике не хватает звука для этих краёв или смещения."
        );
        Ok(Ranges {
            begin: start as u64,
            end: end as u64,
            source_in: source_in as u64,
            source_out: source_out as u64,
        })
    }
}
fn bounded_signed(value: i128) -> i64 {
    value.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
}
fn signed(value: i64) -> String {
    if value > 0 {
        format!("+{value}")
    } else {
        value.to_string()
    }
}

struct EditDraft {
    audio: AudioClip,
    anchor: Anchor,
    original: Fields,
    current: Fields,
    rev: u64,
    confirm_restore: bool,
}
impl EditDraft {
    fn new(cut: &Timeline, id: u64, rev: u64) -> Option<Self> {
        let audio = cut.audio.iter().find(|audio| audio.id == id)?.clone();
        let anchor = anchor(cut, id)?;
        let original = anchor.fields(&audio);
        Some(Self {
            audio,
            anchor,
            original,
            current: original,
            rev,
            confirm_restore: false,
        })
    }
}
fn anchor(cut: &Timeline, audio_id: u64) -> Option<Anchor> {
    let link = cut.detached_audio.get(&audio_id)?;
    let video = cut
        .base
        .clips
        .iter()
        .find(|clip| clip.id == link.video_id)?;
    Some(Anchor {
        left: link.anchor_start_ms,
        right: link.anchor_end_ms,
        in_ms: video.in_ms,
        video_id: link.video_id,
        stream: link.stream_index,
    })
}

#[derive(Clone, Copy)]
enum Action {
    Close,
    Detach,
    Apply,
    Reset,
    AskRestore,
    CancelRestore,
    Restore,
}

impl Studio {
    pub(super) fn linked_audio_open(&mut self, ctx: &egui::Context, target: LinkOpen) {
        if self.linked20.is_open() {
            return;
        }
        match target {
            LinkOpen::Picture(id) => self.select(Selection::Video(id)),
            LinkOpen::Audio(id) => {
                if let Some(draft) = EditDraft::new(&self.cut, id, self.rev) {
                    self.stop();
                    self.linked20.view = Some(View::Edit(draft));
                    self.linked20.notice = None;
                }
            }
            LinkOpen::Video(id) => {
                if let Some(audio) = self.cut.linked_audio_for_video(id) {
                    self.select(Selection::Audio(audio));
                    self.linked_audio_open(ctx, LinkOpen::Audio(audio));
                    return;
                }
                let Some(clip) = self.cut.base.clips.iter().find(|c| c.id == id).cloned() else {
                    return;
                };
                if !clip.media.has_audio {
                    self.err("У клипа нет пригодной встроенной аудиодорожки.");
                    return;
                }
                if self.linked20.probe.is_some() {
                    self.err("Дождитесь окончания предыдущей проверки звука.");
                    return;
                }
                let tools = match self.tools() {
                    Ok(tools) => tools,
                    Err(error) => {
                        self.err(format!("Не удалось проверить аудиопоток: {error:#}"));
                        return;
                    }
                };
                let track = self
                    .cut
                    .audio_tracks
                    .iter()
                    .find(|track| track.enabled)
                    .map(|track| track.id);
                let path = clip.media.path.clone();
                self.stop();
                self.linked20.notice = None;
                self.linked20.view = Some(View::Detach(DetachDraft {
                    clip,
                    rev: self.rev,
                    track,
                    source: None,
                }));
                let (send, result) = mpsc::channel();
                let repaint = ctx.clone();
                match thread::Builder::new()
                    .name("kadrs-embedded-audio-probe".into())
                    .spawn(move || {
                        let result = (|| {
                            let stamp = source_stamp(&path)?;
                            let stream = tools
                                .embedded_audio_stream_index(&path)?
                                .context("В исходнике нет выбранного звукового потока")?;
                            anyhow::ensure!(
                                source_stamp(&path)? == stamp,
                                "Исходник изменился во время проверки"
                            );
                            Ok((stream, stamp))
                        })();
                        let _ = send.send(result);
                        repaint.request_repaint();
                    }) {
                    Ok(_) => {
                        self.linked20.probe = Some(Probe {
                            video_id: id,
                            result,
                        })
                    }
                    Err(error) => self
                        .linked20
                        .message(format!("Не удалось запустить проверку: {error}"), true),
                }
            }
        }
        ctx.request_repaint();
    }

    pub(super) fn linked_audio_poll(&mut self) {
        let Some(probe) = &self.linked20.probe else {
            return;
        };
        let answer = match probe.result.try_recv() {
            Ok(answer) => answer,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => Err(anyhow::anyhow!(
                "Проверка аудиопотока завершилась без ответа"
            )),
        };
        let id = probe.video_id;
        self.linked20.probe = None;
        if let Some(View::Detach(draft)) = &mut self.linked20.view {
            if draft.clip.id == id {
                match answer {
                    Ok(check) => draft.source = Some(check),
                    Err(error) => self.linked20.message(format!("{error:#}"), true),
                }
            }
        }
    }

    pub(super) fn linked_audio_window(&mut self, ctx: &egui::Context) {
        if !self.linked20.is_open() {
            return;
        }
        let picture_end = self.cut.video_spans().last().map_or(0, |span| span.end_ms);
        let width = (ctx.screen_rect().width() - 48.0).clamp(332.0, 616.0);
        let tracks = &self.cut.audio_tracks;
        let frame = egui::Frame::popup(&ctx.style())
            .fill(design::PANEL)
            .stroke(Stroke::new(1.0_f32, design::LINE))
            .corner_radius(6_u8)
            .inner_margin(16);
        let response = egui::Modal::new(egui::Id::new(MODAL))
            .backdrop_color(C::from_black_alpha(157))
            .frame(frame)
            .show(ctx, |ui| {
                ui.set_width(width);
                show_link(ui, &mut self.linked20, tracks, picture_end)
            });
        let close = response.should_close();
        if let Some(action) = response.inner.or_else(|| close.then_some(Action::Close)) {
            self.linked_audio_action(action, picture_end);
            ctx.request_repaint();
        }
    }

    fn linked_audio_action(&mut self, action: Action, picture_end: u64) {
        match action {
            Action::Close => self.linked20.close(),
            Action::Detach => {
                let Some(View::Detach(draft)) = &self.linked20.view else {
                    return;
                };
                let (Some((stream, stamp)), Some(track)) = (&draft.source, draft.track) else {
                    return;
                };
                let id = draft.clip.id;
                if self.rev != draft.rev
                    || self.cut.base.clips.iter().find(|clip| clip.id == id) != Some(&draft.clip)
                {
                    self.linked20
                        .message("Клип изменился. Откройте отделение звука заново.", true);
                    return;
                }
                if source_stamp(&draft.clip.media.path).as_ref().ok() != Some(stamp) {
                    self.linked20.message(
                        "Исходник изменился или недоступен. Проверьте его заново.",
                        true,
                    );
                    return;
                }
                let stream = *stream;
                if let Some(audio_id) =
                    self.mutate(|cut| cut.detach_source_audio(id, stream, track))
                {
                    self.linked20.close();
                    self.select(Selection::Audio(audio_id));
                    self.note(format!(
                        "Звук V1 направлен в A{}. Исходник не изменён.",
                        u16::from(track) + 1
                    ));
                } else {
                    self.linked20.message(self.note.0.clone(), true);
                }
            }
            Action::AskRestore | Action::CancelRestore | Action::Reset => {
                if let Some(View::Edit(draft)) = &mut self.linked20.view {
                    match action {
                        Action::AskRestore => draft.confirm_restore = true,
                        Action::CancelRestore => draft.confirm_restore = false,
                        Action::Reset => {
                            draft.current.j = 0;
                            draft.current.l = 0;
                            draft.current.delay = 0;
                            self.linked20.notice = None;
                        }
                        _ => {}
                    }
                }
            }
            Action::Apply | Action::Restore => {
                let Some(View::Edit(draft)) = &self.linked20.view else {
                    return;
                };
                let id = draft.audio.id;
                let video = draft.anchor.video_id;
                if self.rev != draft.rev
                    || self.cut.audio.iter().find(|audio| audio.id == id) != Some(&draft.audio)
                    || self.cut.linked_audio_for_video(video) != Some(id)
                {
                    self.linked20.message(
                        "Связанный звук изменился. Откройте редактор J/L заново.",
                        true,
                    );
                    return;
                }
                if matches!(action, Action::Restore) {
                    if !draft.confirm_restore {
                        return;
                    }
                    if self.mutate(|cut| cut.restore_source_audio(id)).is_some() {
                        self.linked20.close();
                        self.select(Selection::Video(video));
                        self.note("Исходный звук возвращён в V1. Доступна отмена.");
                    } else {
                        self.linked20.message(self.note.0.clone(), true);
                    }
                    return;
                }
                let gain = draft.current.gain;
                let ranges = match draft.anchor.ranges(
                    draft.current,
                    draft.audio.source_duration_ms,
                    picture_end,
                ) {
                    Ok(ranges) => ranges,
                    Err(error) => {
                        self.linked20.message(format!("{error:#}"), true);
                        return;
                    }
                };
                if self
                    .mutate(|cut| {
                        cut.update_detached_audio(
                            id,
                            ranges.source_in,
                            ranges.source_out,
                            ranges.begin,
                            gain,
                        )
                    })
                    .is_some()
                {
                    self.sync_edit();
                    self.linked20.view = EditDraft::new(&self.cut, id, self.rev).map(View::Edit);
                    self.linked20
                        .message("Монтаж J/L применён. Для Undo закройте окно.", false);
                    self.note("Границы связанного звука обновлены.");
                } else {
                    self.linked20.message(self.note.0.clone(), true);
                }
            }
        }
    }
}

fn action_button(label: &str) -> egui::Button<'_> {
    egui::Button::new(Rich::new(label).strong().color(design::MINT))
        .fill(design::MINT_DARK)
        .stroke(Stroke::new(1.0_f32, design::MINT.gamma_multiply(0.65)))
}
fn clipped_label(ui: &mut egui::Ui, value: &str, color: C) {
    ui.add(egui::Label::new(Rich::new(value).small().color(color)).truncate())
        .on_hover_text(value);
}
fn status_label(ui: &mut egui::Ui, notice: &Option<(String, bool)>) {
    if let Some((message, warning)) = notice {
        clipped_label(
            ui,
            message,
            if *warning { C::LIGHT_RED } else { design::MINT },
        );
    }
}
fn show_link(
    ui: &mut egui::Ui,
    state: &mut LinkedAudioUi,
    tracks: &[Track],
    picture_end: u64,
) -> Option<Action> {
    let mut action = None;
    ui.horizontal_wrapped(|ui| {
        ui.label(
            Rich::new("Связанный звук")
                .size(23.0)
                .strong()
                .color(design::TEXT),
        );
        ui.label(Rich::new("V1 / J/L").small().strong().color(design::MINT));
    });
    let pending = state.probe.is_some();
    match state.view.as_mut()? {
        View::Detach(draft) => {
            ui.label(Rich::new("Отделение не создаёт новый медиафайл. Звук будет воспроизводиться только с выбранной A-дорожки.").color(design::MUTED));
            item_name(ui, &draft.clip.media.path);
            ui.separator();
            ui.horizontal_wrapped(|ui| {
                ui.label("Дорожка");
                let title = draft
                    .track
                    .and_then(|id| tracks.iter().find(|track| track.id == id && track.enabled))
                    .map_or_else(|| "Выберите включённую A-дорожку".to_string(), lane_label);
                egui::ComboBox::from_id_salt("linked20.destination")
                    .selected_text(title)
                    .width(264.0)
                    .show_ui(ui, |ui| {
                        for track in tracks.iter().filter(|track| track.enabled) {
                            ui.selectable_value(
                                &mut draft.track,
                                Some(track.id),
                                lane_label(track),
                            );
                        }
                    });
            });
            if pending && draft.source.is_none() {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Проверяем встроенный звук…");
                });
            }
            if let Some((stream, _)) = &draft.source {
                ui.label(format!("Выбранный встроенный поток #{stream}"));
            }
            ui.label(Rich::new("Обычный клип V1 на 1× без переходов у краёв. Дорожка должна быть свободна на всём участке клипа.").small().color(design::MUTED));
            status_label(ui, &state.notice);
            ui.separator();
            ui.horizontal_wrapped(|ui| {
                if ui.button("Закрыть").clicked() {
                    action = Some(Action::Close);
                }
                let ready = draft.source.is_some()
                    && draft
                        .track
                        .is_some_and(|id| tracks.iter().any(|t| t.id == id && t.enabled));
                if ui
                    .add_enabled(ready, action_button("Отделить звук"))
                    .clicked()
                {
                    action = Some(Action::Detach);
                }
            });
        }
        View::Edit(draft) => {
            ui.label(
                Rich::new(format!(
                    "Звук A{} связан с V1 #{}. Исходный поток #{}.",
                    u16::from(draft.audio.track) + 1,
                    draft.anchor.video_id,
                    draft.anchor.stream
                ))
                .color(design::MUTED),
            );
            item_name(ui, &draft.audio.path);
            ui.separator();
            ui.add_enabled_ui(!draft.confirm_restore, |ui| {
                egui::Grid::new("linked20.edges").num_columns(2).spacing([14.0, 5.0]).show(ui, |ui| {
                    edge_field(ui, "Край J, мс", &mut draft.current.j, "Отрицательное значение выводит звук до начала кадра V1.");
                    edge_field(ui, "Край L, мс", &mut draft.current.l, "Положительное значение оставляет звук после конца кадра V1.");
                    edge_field(ui, "Сдвиг звука, мс", &mut draft.current.delay, "Плюс задерживает звук, минус сдвигает раньше. Границы участка при этом не меняются.");
                });
                ui.add(egui::Slider::new(&mut draft.current.gain, 0.0..=2.0).text("Громкость"));
                ui.horizontal_wrapped(|ui| {
                    if ui.button("Сбросить края и сдвиг").clicked() { action = Some(Action::Reset); }
                    ui.label(Rich::new("Поля меняют только черновик.").small().color(design::MUTED));
                });
            });
            let calculated =
                draft
                    .anchor
                    .ranges(draft.current, draft.audio.source_duration_ms, picture_end);
            match &calculated {
                Ok(ranges) => {
                    ui.label(
                        Rich::new(format!(
                            "Таймлайн: {}–{} мс · Исходник: {}–{} мс",
                            ranges.begin, ranges.end, ranges.source_in, ranges.source_out
                        ))
                        .small()
                        .monospace()
                        .color(design::MUTED),
                    );
                }
                Err(error) => clipped_label(ui, &error.to_string(), C::LIGHT_RED),
            }
            status_label(ui, &state.notice);
            ui.separator();
            if draft.confirm_restore {
                ui.label(Rich::new("Отдельный клип будет убран. Его края, сдвиг и уровень не переносятся в V1. Это действие можно отменить.").color(design::TITLE));
                ui.horizontal_wrapped(|ui| {
                    if ui.button("Назад").clicked() {
                        action = Some(Action::CancelRestore);
                    }
                    if ui.button("Подтвердить возврат").clicked() {
                        action = Some(Action::Restore);
                    }
                });
            } else {
                ui.horizontal_wrapped(|ui| {
                    if ui.button("Закрыть").clicked() {
                        action = Some(Action::Close);
                    }
                    if ui
                        .add_enabled(
                            draft.current != draft.original && calculated.is_ok(),
                            action_button("Применить J/L"),
                        )
                        .clicked()
                    {
                        action = Some(Action::Apply);
                    }
                    if ui.button("Вернуть звук в V1…").clicked() {
                        action = Some(Action::AskRestore);
                    }
                });
            }
        }
    }
    action
}

fn edge_field(ui: &mut egui::Ui, label: &str, value: &mut i64, hint: &str) {
    ui.label(label).on_hover_text(hint);
    ui.add(
        egui::DragValue::new(value)
            .range(-TIME_LIMIT..=TIME_LIMIT)
            .speed(4.0)
            .custom_formatter(|value, _| signed(value as i64)),
    )
    .on_hover_text(hint);
    ui.end_row();
}
fn lane_label(track: &Track) -> String {
    format!("A{} · {}", u16::from(track.id) + 1, track.name)
}

pub(super) fn audio_summary(ui: &mut egui::Ui, cut: &Timeline, audio: &AudioClip) -> bool {
    let Some(anchor) = anchor(cut, audio.id) else {
        return false;
    };
    let fields = anchor.fields(audio);
    ui.label(
        Rich::new(format!(
            "Связь с V1 #{} · поток #{}",
            anchor.video_id, anchor.stream
        ))
        .strong()
        .color(design::MINT),
    );
    ui.label(
        Rich::new(format!(
            "J {} мс · L {} мс",
            signed(fields.j),
            signed(fields.l)
        ))
        .small()
        .monospace(),
    );
    ui.label(
        Rich::new(format!("Сдвиг {} мс", signed(fields.delay)))
            .small()
            .monospace()
            .color(design::MUTED),
    );
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    fn example_anchor() -> Anchor {
        Anchor {
            left: 3400,
            right: 4600,
            in_ms: 2017,
            video_id: 7,
            stream: 1,
        }
    }
    #[test]
    fn j_and_l_keep_source_clock_and_delay_keeps_canvas_edges() {
        let anchor = example_anchor();
        let fields = Fields {
            j: -250,
            l: 250,
            delay: 0,
            gain: 1.0,
        };
        assert_eq!(
            anchor.ranges(fields, 6200, 7000).unwrap(),
            Ranges {
                begin: 3150,
                end: 4850,
                source_in: 1767,
                source_out: 3467
            }
        );
        assert_eq!(
            anchor
                .ranges(
                    Fields {
                        delay: 125,
                        ..fields
                    },
                    6200,
                    7000
                )
                .unwrap(),
            Ranges {
                begin: 3150,
                end: 4850,
                source_in: 1642,
                source_out: 3342
            }
        );
    }

    #[test]
    fn refuses_negative_program_and_excess_source_or_picture_edges() {
        let anchor = example_anchor();
        let fields = Fields {
            j: 0,
            l: 0,
            delay: 0,
            gain: 1.0,
        };
        assert!(anchor
            .ranges(Fields { j: -3500, ..fields }, 6200, 7000)
            .is_err());
        assert!(anchor
            .ranges(
                Fields {
                    delay: 2600,
                    ..fields
                },
                6200,
                7000
            )
            .is_err());
        assert!(anchor
            .ranges(Fields { l: 2601, ..fields }, 6200, 7000)
            .is_err());
        assert!(anchor.ranges(fields, 3200, 7000).is_err());
    }
}
