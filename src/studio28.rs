//! Offline auto-caption workflow. Recognition and edited review remain detached
//! from the working document until one explicit, ordinary timeline edit.
use super::*;
use anyhow::ensure;
use kadrs::{
    auto_caption::{Draft, Language, NoSpeech, RecognizedCue, Request, MAX_AUTO_CAPTION_MS},
    auto_caption_job,
    caption_model::{CaptionCue, MAX_CAPTION_END_MS},
};
use std::collections::BTreeSet;
use std::sync::atomic::AtomicU8;

const MODAL: &str = "kadrs.local-auto-caption.v28";

#[derive(Default)]
pub(super) struct AutoCaptionUi {
    edit: Option<Session>,
    job: Option<Work>,
    last_model: Option<PathBuf>,
}
impl AutoCaptionUi {
    pub(super) fn is_open(&self) -> bool {
        self.edit.is_some()
    }

    fn cancel(&self) {
        if let Some(job) = &self.job {
            job.cancel.store(true, Ordering::Release);
        }
    }

    fn close(&mut self) {
        self.cancel();
        self.edit = None;
    }
}
impl Drop for AutoCaptionUi {
    fn drop(&mut self) {
        self.cancel();
    }
}

struct Stamp {
    rev: u64,
    path: Option<PathBuf>,
    cut: Arc<Timeline>,
    audio_id: u64,
}
impl Stamp {
    fn same_context(&self, app: &Studio) -> bool {
        self.rev == app.rev
            && self.path == app.file
            && matches!(app.choice, Some(Selection::Audio(id)) if id == self.audio_id)
    }

    fn matches(&self, app: &Studio) -> bool {
        self.same_context(app) && self.cut.as_ref() == &app.cut
    }
}

struct Session {
    stamp: Stamp,
    label: String,
    lane: u8,
    available: (u64, u64),
    source_in: u64,
    from_ms: u64,
    to_ms: u64,
    language: Language,
    model_text: String,
    chosen_model: Option<PathBuf>,
    review: Option<Review>,
    notice: Option<(String, bool)>,
}
impl Session {
    fn new(app: &Studio, audio: &AudioClip) -> Result<Self> {
        let start = audio.start_ms;
        let end = audio.end_ms().min(MAX_CAPTION_END_MS);
        ensure!(
            start < end,
            "У этого A-клипа нет участка в допустимом времени субтитров."
        );
        Ok(Self {
            stamp: Stamp {
                rev: app.rev,
                path: app.file.clone(),
                cut: Arc::new(app.cut.clone()),
                audio_id: audio.id,
            },
            label: name(&audio.path),
            lane: audio.track,
            available: (start, end),
            source_in: audio.in_ms,
            from_ms: start,
            to_ms: end.min(start.saturating_add(MAX_AUTO_CAPTION_MS)),
            language: Language::Ru,
            model_text: app
                .auto_caption28
                .last_model
                .as_ref()
                .map_or_else(String::new, |path| path.to_string_lossy().into_owned()),
            chosen_model: app.auto_caption28.last_model.clone(),
            review: None,
            notice: None,
        })
    }

    fn set_model(&mut self, model: PathBuf) {
        self.model_text = model.to_string_lossy().into_owned();
        self.chosen_model = Some(model);
        self.notice = None;
    }

    fn model_path(&self) -> Result<PathBuf> {
        let raw = self.model_text.trim();
        ensure!(
            !raw.is_empty(),
            "Укажите путь к установленной локальной модели."
        );
        ensure!(
            !raw.chars().any(|c| matches!(c, '\r' | '\n' | '\0')),
            "Путь должен состоять из одной строки."
        );
        let path = self
            .chosen_model
            .as_ref()
            .cloned()
            .unwrap_or_else(|| PathBuf::from(raw));
        ensure!(
            path.is_absolute(),
            "Укажите полный путь на этом компьютере."
        );
        Ok(path)
    }

    fn requested_bounds(&self) -> Result<(u64, u64)> {
        validate_bounds(self.available, self.from_ms, self.to_ms)
    }

    fn source_bounds(&self) -> Option<(u64, u64)> {
        let (from, to) = self.requested_bounds().ok()?;
        let source_from = self
            .source_in
            .checked_add(from.checked_sub(self.available.0)?)?;
        let source_to = source_from.checked_add(to.checked_sub(from)?)?;
        Some((source_from, source_to))
    }
}
fn validate_bounds(available: (u64, u64), from: u64, to: u64) -> Result<(u64, u64)> {
    ensure!(from < to, "Конец участка должен быть позже начала.");
    ensure!(
        available.0 <= from && to <= available.1,
        "Участок должен лежать внутри выбранного A-клипа ({}..{} мс).",
        available.0,
        available.1
    );
    ensure!(
        to - from <= MAX_AUTO_CAPTION_MS,
        "За один запуск можно распознать до {} секунд.",
        MAX_AUTO_CAPTION_MS / 1000
    );
    Ok((from, to))
}

struct Work {
    cancel: Arc<AtomicBool>,
    stage: Arc<AtomicU8>,
    started: Instant,
    reply: mpsc::Receiver<Result<Draft>>,
}

#[derive(Clone, Debug)]
struct CueEdit {
    /// Program milliseconds. The recognizer model uses range-relative values;
    /// conversion is explicit in both directions.
    start: u64,
    end: u64,
    text: String,
}

struct Review {
    draft: Draft,
    rows: Vec<CueEdit>,
    selected: usize,
    issue: Option<String>,
}
impl Review {
    fn new(draft: Draft, cut: &Timeline) -> Result<Self> {
        let start = draft.request().from_ms();
        let rows = draft
            .rows()
            .iter()
            .map(|cue| {
                Ok(CueEdit {
                    start: start
                        .checked_add(cue.start_ms)
                        .context("Переполнение начала реплики")?,
                    end: start
                        .checked_add(cue.end_ms)
                        .context("Переполнение конца реплики")?,
                    text: cue.text.clone(),
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let mut review = Self {
            draft,
            rows,
            selected: 0,
            issue: None,
        };
        review.recheck(cut);
        Ok(review)
    }

    fn update_draft(&mut self, cut: &Timeline) -> Result<()> {
        let req = self.draft.request();
        let rows = relative_rows(&self.rows, req.from_ms(), req.to_ms())?;
        let overlaps = overlapping_existing(&self.rows, &cut.captions);
        ensure!(
            overlaps == 0,
            "Реплик с пересечением существующих субтитров: {overlaps}. Измените времена или удалите эти строки."
        );
        self.draft.replace_rows(rows)
    }

    fn recheck(&mut self, cut: &Timeline) {
        self.issue = self.update_draft(cut).err().map(|e| format!("{e:#}"));
    }
}

fn relative_rows(rows: &[CueEdit], from: u64, to: u64) -> Result<Vec<RecognizedCue>> {
    ensure!(!rows.is_empty(), "Нет реплик для добавления.");
    rows.iter()
        .enumerate()
        .map(|(index, cue)| {
            ensure!(
                from <= cue.start && cue.start < cue.end && cue.end <= to,
                "Реплика {} должна иметь положительную длину и находиться внутри {from}..{to} мс.",
                index + 1,
            );
            Ok(RecognizedCue {
                start_ms: cue.start - from,
                end_ms: cue.end - from,
                text: cue.text.clone(),
            })
        })
        .collect()
}

fn overlapping_existing(rows: &[CueEdit], current: &[CaptionCue]) -> usize {
    rows.iter()
        .filter(|row| {
            current
                .iter()
                .any(|cue| row.start < cue.end_ms && cue.start_ms < row.end)
        })
        .count()
}

#[derive(Clone, Copy)]
enum Action {
    Dismiss,
    Cancel,
    ChooseModel,
    Recognize,
    Settings,
    Seek(u64),
    Apply,
}

impl Studio {
    pub(super) fn auto_caption_open(&mut self, ctx: &egui::Context) {
        if self.auto_caption28.is_open() {
            return;
        }
        if self.auto_caption_busy() {
            self.err("Предыдущее распознавание ещё останавливается.");
            return;
        }
        if self.importing {
            self.err("Сначала завершите импорт медиа.");
            return;
        }
        let Some(Selection::Audio(id)) = self.choice else {
            self.err("Выберите независимый клип на аудиодорожке A.");
            return;
        };
        let Some(audio) = self.cut.audio.iter().find(|c| c.id == id) else {
            self.err("Выбранного аудиоклипа больше нет.");
            return;
        };
        if self.cut.detached_audio.contains_key(&id) {
            self.err("Нужен независимый клип на аудиодорожке A, не отделённый звук V1.");
            return;
        }
        match Session::new(self, audio) {
            Ok(session) => {
                self.auto_caption28.edit = Some(session);
                ctx.request_repaint();
            }
            Err(error) => self.err(format!("Не удалось открыть автосубтитры: {error:#}")),
        }
    }

    pub(super) fn auto_caption_close(&mut self) {
        self.auto_caption28.close();
    }

    pub(super) fn auto_caption_busy(&self) -> bool {
        self.auto_caption28.job.is_some()
    }

    pub(super) fn auto_caption_window(&mut self, ctx: &egui::Context) {
        let Some(session) = self.auto_caption28.edit.as_ref() else {
            return;
        };
        if !session.stamp.same_context(self) {
            self.auto_caption_close();
            self.err("Проект или выбранный аудиоклип изменился. Черновик автосубтитров отброшен.");
            return;
        }
        let width = (ctx.screen_rect().width() - 52.0).clamp(290.0, 900.0);
        let height = (ctx.screen_rect().height() - 120.0).clamp(230.0, 620.0);
        let response = egui::Modal::new(egui::Id::new(MODAL))
            .backdrop_color(C::from_black_alpha(154))
            .frame(
                egui::Frame::popup(&ctx.style())
                    .fill(design::PANEL)
                    .stroke(Stroke::new(1.0_f32, design::LINE))
                    .corner_radius(6_u8)
                    .inner_margin(16),
            )
            .show(ctx, |ui| {
                ui.set_width(width);
                form(ui, &mut self.auto_caption28, height)
            });
        let close = response.should_close();
        if let Some(action) = response.inner.or_else(|| close.then_some(Action::Dismiss)) {
            self.auto_caption_action(ctx, action);
            ctx.request_repaint();
        }
    }

    fn auto_caption_action(&mut self, ctx: &egui::Context, action: Action) {
        match action {
            Action::Dismiss => {
                let rejected = self
                    .auto_caption28
                    .edit
                    .as_ref()
                    .is_some_and(|s| s.review.is_some());
                self.auto_caption_close();
                if rejected {
                    self.note("Черновик субтитров отклонён. Проект не изменён.");
                }
            }
            Action::Cancel => self.auto_caption28.cancel(),
            Action::ChooseModel if !self.auto_caption_busy() => {
                let picker = rfd::FileDialog::new()
                    .set_title("Выберите папку установленной локальной модели");
                if let Some(path) = picker.pick_folder() {
                    if let Some(session) = &mut self.auto_caption28.edit {
                        session.set_model(path);
                    }
                }
            }
            Action::Recognize if !self.auto_caption_busy() => self.auto_caption_start(ctx),
            Action::Settings if !self.auto_caption_busy() => {
                if let Some(session) = &mut self.auto_caption28.edit {
                    session.review = None;
                    session.notice = None;
                }
            }
            Action::Seek(at) if !self.auto_caption_busy() => self.seek(at),
            Action::Apply if !self.auto_caption_busy() => self.auto_caption_apply(),
            _ => {}
        }
    }

    fn auto_caption_start(&mut self, ctx: &egui::Context) {
        let Some(session) = self.auto_caption28.edit.as_ref() else {
            return;
        };
        if !session.stamp.matches(self) {
            self.auto_caption_close();
            self.err("Монтаж изменился. Откройте автосубтитры заново.");
            return;
        }
        let parameters = session
            .requested_bounds()
            .and_then(|(from, to)| Ok((from, to, session.model_path()?)));
        let (from, to, model) = match parameters {
            Ok(value) => value,
            Err(error) => {
                self.auto_caption_notice(format!("{error:#}"), true);
                return;
            }
        };
        let (cut, audio_id, language) = (
            session.stamp.cut.clone(),
            session.stamp.audio_id,
            session.language,
        );
        let cancel = Arc::new(AtomicBool::new(false));
        let stage = Arc::new(AtomicU8::new(0));
        let (worker_cancel, worker_stage) = (cancel.clone(), stage.clone());
        let (send, reply) = mpsc::channel();
        let wake = ctx.clone();
        let model_copy = model.clone();
        if let Some(session) = self.auto_caption28.edit.as_mut() {
            session.review = None;
            session.notice = None;
        }
        match thread::Builder::new()
            .name("kadrs-auto-caption".into())
            .spawn(move || {
                let result = (|| {
                    ensure!(
                        !worker_cancel.load(Ordering::Acquire),
                        "Распознавание отменено"
                    );
                    let request = Request::from_timeline(&cut, audio_id, from, to, language)?;
                    ensure!(
                        !worker_cancel.load(Ordering::Acquire),
                        "Распознавание отменено"
                    );
                    worker_stage.store(1, Ordering::Release);
                    wake.request_repaint();
                    auto_caption_job::run(request, &model, &worker_cancel)
                })();
                let _ = send.send(result);
                wake.request_repaint();
            }) {
            Ok(_) => {
                self.auto_caption28.last_model = Some(model_copy);
                self.auto_caption28.job = Some(Work {
                    cancel,
                    stage,
                    started: Instant::now(),
                    reply,
                });
            }
            Err(error) => self
                .auto_caption_notice(format!("Не удалось запустить распознавание: {error}"), true),
        }
    }

    pub(super) fn auto_caption_poll(&mut self, ctx: &egui::Context) {
        let Some(job) = &self.auto_caption28.job else {
            return;
        };
        let result = match job.reply.try_recv() {
            Ok(value) => value,
            Err(mpsc::TryRecvError::Disconnected) => {
                Err(anyhow::anyhow!("Поток распознавания завершился без ответа"))
            }
            Err(mpsc::TryRecvError::Empty) => {
                ctx.request_repaint_after(Duration::from_millis(115));
                return;
            }
        };
        let job = self
            .auto_caption28
            .job
            .take()
            .expect("completed caption work");
        let Some(session) = self.auto_caption28.edit.as_ref() else {
            return;
        };
        if !session.stamp.matches(self) {
            self.auto_caption_close();
            self.err("Монтаж изменился. Субтитры не добавлены.");
            return;
        }
        if job.cancel.load(Ordering::Acquire) {
            self.auto_caption_notice("Распознавание отменено. Проект не изменён.", false);
            return;
        }
        match result.and_then(|draft| {
            let request = draft.request();
            ensure!(
                request.from_ms() == session.from_ms
                    && request.to_ms() == session.to_ms
                    && request.audio_id() == session.stamp.audio_id
                    && request.language() == session.language,
                "Распознавание вернуло несогласованный диапазон"
            );
            Review::new(draft, &session.stamp.cut)
        }) {
            Ok(review) => {
                if let Some(session) = &mut self.auto_caption28.edit {
                    session.review = Some(review);
                    session.notice = Some((
                        "Черновик готов. Проверьте текст и время перед добавлением.".into(),
                        false,
                    ));
                }
            }
            Err(error) if error.downcast_ref::<NoSpeech>().is_some() => {
                self.auto_caption_notice(
                    "Модель не нашла реплик на выбранном участке. Проект не изменён.",
                    false,
                );
            }
            Err(error) => {
                self.auto_caption_notice(format!("Распознавание не завершено: {error:#}"), true)
            }
        }
    }

    fn auto_caption_apply(&mut self) {
        let Some(session) = &self.auto_caption28.edit else {
            return;
        };
        if !session.stamp.matches(self) {
            self.auto_caption_close();
            self.err("Монтаж изменился. Субтитры не добавлены.");
            return;
        }
        let expected = session.stamp.cut.clone();
        let Some(review) = self
            .auto_caption28
            .edit
            .as_mut()
            .and_then(|s| s.review.as_mut())
        else {
            return;
        };
        let candidate = (|| {
            review.update_draft(&expected)?;
            review.draft.request().verify_source()?;
            review.draft.candidate(&expected)
        })();
        let next = match candidate {
            Ok(timeline) => timeline,
            Err(error) => {
                self.auto_caption_notice(format!("Субтитры не добавлены: {error:#}"), true);
                return;
            }
        };
        let old_ids: BTreeSet<_> = expected.captions.iter().map(|cue| cue.id).collect();
        let first = next
            .captions
            .iter()
            .find(|cue| !old_ids.contains(&cue.id))
            .map(|cue| cue.id);
        let count = next.captions.len().saturating_sub(expected.captions.len());
        let visible = expected.captions_visible;
        if count == 0 || first.is_none() {
            self.auto_caption_notice("Нет новых реплик для добавления.", true);
            return;
        }
        if self
            .mutate(|current| {
                ensure!(
                    &*current == expected.as_ref(),
                    "Монтаж изменился. Субтитры не добавлены."
                );
                ensure!(
                    next.captions_visible == expected.captions_visible,
                    "Нельзя менять видимость дорожки при добавлении реплик."
                );
                *current = next;
                Ok(())
            })
            .is_some()
        {
            if let Some(id) = first {
                self.select(Selection::Caption(id));
            }
            self.auto_caption_close();
            if visible {
                self.note(format!("Добавлено реплик: {count}. Отменить: Ctrl+Z."));
            } else {
                self.note(format!(
                    "Добавлено реплик: {count}. Дорожка CC осталась скрыта. Отменить: Ctrl+Z."
                ));
            }
        } else {
            self.auto_caption_notice("Правка отклонена. Подробность в строке состояния.", true);
        }
    }

    fn auto_caption_notice(&mut self, text: impl Into<String>, warning: bool) {
        if let Some(session) = &mut self.auto_caption28.edit {
            session.notice = Some((text.into(), warning));
        }
    }
}

fn form(ui: &mut egui::Ui, state: &mut AutoCaptionUi, height: f32) -> Option<Action> {
    let busy = state.job.is_some();
    let session = state.edit.as_mut()?;
    ui.horizontal_wrapped(|ui| {
        ui.label(Rich::new("Автосубтитры").size(21.0).strong());
        ui.label(Rich::new("ЛОКАЛЬНО").small().color(design::MINT));
    });
    let about = format!(
        "A{} · {} · клип #{}",
        u16::from(session.lane) + 1,
        session.label,
        session.stamp.audio_id
    );
    ui.add(egui::Label::new(Rich::new(&about).color(design::MUTED)).truncate())
        .on_hover_text(about);
    ui.add_space(5.0);
    ui.separator();
    let mut action = if let Some(review) = &mut session.review {
        review_form(ui, review, &session.stamp.cut, height)
    } else {
        input_form(ui, session, busy)
    };
    if let Some((notice, error)) = &session.notice {
        ui.label(
            Rich::new(notice)
                .small()
                .color(if *error { C::LIGHT_RED } else { design::MINT }),
        );
    }
    ui.separator();
    ui.horizontal_wrapped(|ui| {
        if let Some(job) = &state.job {
            ui.spinner();
            let cancelled = job.cancel.load(Ordering::Acquire);
            let detail = if cancelled {
                "Остановка распознавания…"
            } else if job.stage.load(Ordering::Acquire) == 0 {
                "Проверка выбранного источника…"
            } else {
                "Распознавание локальной моделью…"
            };
            muted(
                ui,
                format!("{detail} {} с", job.started.elapsed().as_secs()),
            );
            if ui
                .add_enabled(!cancelled, egui::Button::new("Отменить распознавание"))
                .clicked()
            {
                action = Some(Action::Cancel);
            }
        } else if let Some(review) = &session.review {
            let permits = review.issue.is_none() && !review.rows.is_empty();
            if ui
                .add_enabled(permits, mint_button("Применить субтитры"))
                .on_disabled_hover_text(
                    "Исправьте ошибки черновика или удалите конфликтующие реплики.",
                )
                .clicked()
            {
                action = Some(Action::Apply);
            }
            if ui
                .button("К настройкам")
                .on_hover_text("Текущий черновик будет отброшен.")
                .clicked()
            {
                action = Some(Action::Settings);
            }
        } else {
            let check = session
                .requested_bounds()
                .and_then(|_| session.model_path());
            let disabled = check.as_ref().err().map(|error| error.to_string());
            if ui
                .add_enabled(check.is_ok(), mint_button("Распознать"))
                .on_disabled_hover_text(disabled.as_deref().unwrap_or(""))
                .clicked()
            {
                action = Some(Action::Recognize);
            }
        }
        if ui
            .button("Отклонить")
            .on_hover_text("Закрыть без изменений проекта.")
            .clicked()
        {
            action = Some(Action::Dismiss);
        }
    });
    action
}

fn input_form(ui: &mut egui::Ui, session: &mut Session, busy: bool) -> Option<Action> {
    let mut action = None;
    let before = (session.from_ms, session.to_ms, session.language);
    ui.label(Rich::new("Диапазон и модель").strong().size(15.0));
    muted(ui, "Распознаётся оригинал выбранного A-клипа, не микс. Громкость и выключение звука не меняются; файлы не отправляются и не скачиваются.");
    ui.add_space(5.0);
    let picker_label = "Выбрать папку…";
    ui.add_enabled_ui(!busy, |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.label("Язык");
            ui.selectable_value(&mut session.language, Language::Ru, "Русский (RU)");
            ui.selectable_value(&mut session.language, Language::En, "English (EN)");
        });
        ui.horizontal_wrapped(|ui| {
            ui.label("Начало, мс");
            number_field(
                ui,
                &mut session.from_ms,
                "Начало участка по времени таймлайна.",
            );
            ui.label("Конец, мс");
            number_field(
                ui,
                &mut session.to_ms,
                "Конец участка по времени таймлайна, не включён.",
            );
        });
        ui.add_space(6.0);
        ui.label("Папка локальной модели");
        ui.horizontal_wrapped(|ui| {
            let room = (ui.available_width() - 150.0).clamp(130.0, 670.0);
            let edit = egui::TextEdit::singleline(&mut session.model_text)
                .desired_width(room)
                .char_limit(4096)
                .hint_text("Абсолютный путь к локальной папке");
            if ui.add(edit).changed() {
                session.chosen_model = None;
                session.notice = None;
            }
            if ui.button(picker_label).clicked() {
                action = Some(Action::ChooseModel);
            }
        });
    });
    if (session.from_ms, session.to_ms, session.language) != before {
        session.notice = None;
    }
    if let Some((from, to)) = session.source_bounds() {
        muted(
            ui,
            format!(
                "Таймлайн: {}..{} мс · Исходный звук: {from}..{to} мс · {:.2} с",
                session.from_ms,
                session.to_ms,
                (to - from) as f64 / 1000.0
            ),
        );
    } else if let Err(error) = session.requested_bounds() {
        ui.label(Rich::new(format!("{error:#}")).small().color(C::LIGHT_RED));
    }
    muted(
        ui,
        format!(
            "Доступно в A-клипе: {}..{} мс. Максимум за проход: {} с.",
            session.available.0,
            session.available.1,
            MAX_AUTO_CAPTION_MS / 1000
        ),
    );
    action
}

fn review_form(
    ui: &mut egui::Ui,
    review: &mut Review,
    cut: &Timeline,
    height: f32,
) -> Option<Action> {
    let mut action = None;
    ui.horizontal_wrapped(|ui| {
        ui.label(Rich::new("Черновик субтитров").strong().size(15.0));
        muted(ui, format!("Реплик: {}", review.rows.len()));
    });
    let req = review.draft.request();
    let (from_ms, to_ms, source_from, source_to) = (
        req.from_ms(),
        req.to_ms(),
        req.source_from_ms(),
        req.source_to_ms(),
    );
    let lang = match req.language() {
        Language::Ru => "RU",
        Language::En => "EN",
    };
    muted(ui, format!("Язык: {lang} · Таймлайн: {from_ms}..{to_ms} мс · Исходник: {source_from}..{source_to} мс."));
    muted(
        ui,
        if cut.captions_visible {
            "Времена реплик абсолютные, по таймлайну. Существующие субтитры сохранятся."
        } else {
            "Времена реплик абсолютные, по таймлайну. Дорожка CC скрыта и останется скрытой."
        },
    );
    if review.rows.is_empty() {
        muted(ui, "Нет реплик. Вернитесь к настройкам или закройте окно.");
        return None;
    }
    ui.add_space(4.0);
    let row_height = 24.0;
    egui::ScrollArea::vertical()
        .id_salt("kadrs28.caption-rows")
        .max_height((height - 345.0).clamp(66.0, 214.0))
        .auto_shrink([false, true])
        .show_rows(ui, row_height, review.rows.len(), |ui, range| {
            for index in range {
                let row = &review.rows[index];
                let first = row.text.lines().next().unwrap_or("");
                let item = format!(
                    "{:02}   {}..{} мс     {}",
                    index + 1,
                    row.start,
                    row.end,
                    first
                );
                let body = egui::Button::new(Rich::new(item).monospace().small())
                    .selected(index == review.selected)
                    .truncate();
                if ui
                    .add_sized([ui.available_width(), row_height], body)
                    .on_hover_text(first)
                    .clicked()
                {
                    review.selected = index;
                }
            }
        });
    review.selected = review.selected.min(review.rows.len() - 1);
    let mut edited = false;
    let mut remove = false;
    let row = &mut review.rows[review.selected];
    ui.horizontal_wrapped(|ui| {
        ui.label(Rich::new(format!("Реплика {}", review.selected + 1)).strong());
        ui.label("Начало, мс");
        edited |= number_field(
            ui,
            &mut row.start,
            "Абсолютное время начала реплики по таймлайну.",
        );
        ui.label("Конец, мс");
        edited |= number_field(
            ui,
            &mut row.end,
            "Первое время, когда реплика уже не показывается.",
        );
        if ui
            .button("К месту в проекте")
            .on_hover_text("Перейти к моменту; черновик ещё не нанесён на видео.")
            .clicked()
        {
            action = Some(Action::Seek(row.start));
        }
        if ui.button("Удалить строку").clicked() {
            remove = true;
        }
    });
    if !remove {
        let text = egui::TextEdit::multiline(&mut row.text)
            .desired_rows(3)
            .desired_width(f32::INFINITY)
            .char_limit(2048);
        edited |= ui.add(text).changed();
    } else {
        review.rows.remove(review.selected);
        review.selected = review.selected.min(review.rows.len().saturating_sub(1));
        edited = true;
    }
    if edited {
        review.recheck(cut);
    }
    if let Some(error) = &review.issue {
        ui.label(Rich::new(error).small().color(C::LIGHT_RED));
    }
    action
}

fn number_field(ui: &mut egui::Ui, value: &mut u64, hint: &str) -> bool {
    ui.add(egui::DragValue::new(value).speed(1.0))
        .on_hover_text(hint)
        .changed()
}
fn muted(ui: &mut egui::Ui, text: impl Into<String>) {
    ui.label(Rich::new(text.into()).small().color(design::MUTED));
}
fn mint_button(text: &str) -> egui::Button<'_> {
    egui::Button::new(Rich::new(text).color(design::MINT).strong())
        .fill(design::SURFACE)
        .stroke(Stroke::new(1.0_f32, design::MINT))
        .corner_radius(4_u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authored_range_never_crosses_selected_audio_or_the_thirty_second_limit() -> Result<()> {
        assert_eq!(
            validate_bounds((5_000, 55_000), 7_000, 37_000)?,
            (7_000, 37_000)
        );
        assert!(validate_bounds((5_000, 55_000), 7_000, 37_001).is_err());
        assert!(validate_bounds((5_000, 55_000), 4_999, 5_000).is_err());
        assert!(validate_bounds((5_000, 55_000), 55_000, 55_001).is_err());
        assert!(validate_bounds((5_000, 55_000), 7_000, 7_000).is_err());
        Ok(())
    }

    #[test]
    fn relative_transport_preserves_authored_program_times_and_existing_cues() -> Result<()> {
        let row = CueEdit {
            start: 5_500,
            end: 6_000,
            text: "Готово.".into(),
        };
        let stamped = relative_rows(&[row.clone()], 5_000, 7_000)?;
        assert_eq!((stamped[0].start_ms, stamped[0].end_ms), (500, 1000));
        assert!(relative_rows(&[row.clone()], 5_501, 7_000).is_err());
        assert!(relative_rows(&[row.clone()], 5_000, 5_999).is_err());
        assert!(relative_rows(&[], 5_000, 7_000).is_err());
        let make = |start_ms, end_ms| CaptionCue {
            id: 1,
            start_ms,
            end_ms,
            text: "Existing.".into(),
        };
        assert_eq!(
            overlapping_existing(&[row.clone()], &[make(6_000, 7_000)]),
            0
        );
        assert_eq!(
            overlapping_existing(&[row.clone()], &[make(5_000, 5_500)]),
            0
        );
        assert_eq!(overlapping_existing(&[row], &[make(5_999, 7_000)]), 1);
        Ok(())
    }
}
