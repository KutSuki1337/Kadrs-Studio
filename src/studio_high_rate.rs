//! Independent exact frame monitor and explicit conform for proven 144/240 fps originals.
use super::*;
use kadrs::{
    hfr_aac_source::prove_hfr_pitch_aac_source,
    hfr_pitch_audio::HfrPitchAudioInput,
    hfr_pitch_audio_source::{prove_hfr_pitch_audio_source, HfrPitchAudioSourceProof},
    high_rate_source::{preview_high_rate_frame, verify_high_rate_source, HighRateSource},
};

const WIDTH: u32 = 720;
const HEIGHT: u32 = 404;
const POLL: Duration = Duration::from_millis(180);
const RESEAL: Duration = Duration::from_millis(500);

#[derive(Default)]
pub(super) struct HighRateUi {
    view: Option<View>,
    worker: Option<Worker>,
    next_session: u64,
}
impl HighRateUi {
    fn cancel(&self) {
        if let Some(worker) = &self.worker {
            worker.cancel.store(true, Ordering::Release);
        }
    }

    fn close(&mut self) {
        // Keep a canceled worker fenced across repeats, including New/Open.
        self.cancel();
        self.view = None;
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Scope {
    session: u64,
    project: Option<PathBuf>,
    revision: u64,
    selection: Option<usize>,
    source: PathBuf,
}

impl Scope {
    fn selected_media_matches(&self, app: &Studio, media: &Media) -> bool {
        self.selection == app.bin_selection
            && self
                .selection
                .and_then(|i| app.assets.get(i))
                .is_some_and(|asset| matches!(asset, Asset::Video(selected) if selected == media))
    }

    fn view_stays_open(&self, app: &Studio) -> bool {
        self.project == app.file
            && self.selection == app.bin_selection
            && self.selection.is_none_or(|index| {
                matches!(app.assets.get(index), Some(Asset::Video(media)) if media.path == self.source)
            })
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Goal {
    Verify,
    Frame(u64),
    PitchAudio(HfrPitchAudioInput),
}
impl Goal {
    fn pitch_input(self) -> Option<HfrPitchAudioInput> {
        match self {
            Self::PitchAudio(input) => Some(input),
            Self::Verify | Self::Frame(_) => None,
        }
    }
}
#[derive(Clone, PartialEq, Eq, Debug)]
struct Request {
    scope: Scope,
    goal: Goal,
}

struct View {
    scope: Scope,
    media: Media,
    proof: Option<Arc<HighRateSource>>,
    ordinal: i64,
    ready: Option<Still>,
    paused: bool,
    error: Option<String>,
    checked_at: Instant,
    pitch: Pitch,
}

#[derive(Default)]
enum Pitch {
    #[default]
    Idle,
    Requested(HfrPitchAudioInput),
    Ready(Arc<HfrPitchAudioSourceProof>),
    Refused(HfrPitchAudioInput, String),
    Canceled(HfrPitchAudioInput),
}
impl Pitch {
    fn ready_for(&self, mode: HfrPitchAudioInput) -> Option<&Arc<HfrPitchAudioSourceProof>> {
        match self {
            Self::Ready(proof)
                if pitch_receipt_matches(
                    mode,
                    proof.input(),
                    proof.samples(),
                    proof.aac_padding(),
                ) =>
            {
                Some(proof)
            }
            _ => None,
        }
    }
}

fn pitch_receipt_matches(
    requested: HfrPitchAudioInput,
    actual: HfrPitchAudioInput,
    samples: u64,
    padding: Option<u64>,
) -> bool {
    if requested != actual || samples == 0 {
        return false;
    }
    match requested {
        HfrPitchAudioInput::Pcm16 => padding.is_none(),
        HfrPitchAudioInput::AacLc => padding == Some((1024 - samples % 1024) % 1024),
    }
}
impl View {
    fn goal(&self) -> Option<Goal> {
        if let Pitch::Requested(input) = self.pitch {
            return self.proof.as_ref().map(|_| Goal::PitchAudio(input));
        }
        if self.paused {
            return None;
        }
        let Some(proof) = &self.proof else {
            return Some(Goal::Verify);
        };
        let frame = ordinal(self.ordinal, proof.frames())?;
        let goal = Goal::Frame(frame);
        self.ready
            .as_ref()
            .is_none_or(|still| !matches_request(&still.request, &self.scope, Some(goal)))
            .then_some(goal)
    }

    fn select(&mut self, ordinal: i64) -> bool {
        if self.ordinal == ordinal {
            return false;
        }
        self.ordinal = ordinal;
        self.ready = None;
        self.error = None;
        self.paused = false;
        true
    }

    fn lose_source(&mut self) {
        self.proof = None;
        self.ready = None;
        self.pitch = Pitch::Idle;
        self.paused = true;
        self.error = Some("Исходник изменился или исчез. Повторите проверку или заново импортируйте обновлённый файл.".into());
    }
}

struct Still {
    request: Request,
    pixels: egui::TextureHandle,
}
struct Worker {
    request: Request,
    cancel: Arc<AtomicBool>,
    rx: mpsc::Receiver<Result<Outcome>>,
    started: Instant,
}
impl Drop for Worker {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}
enum Outcome {
    Verified(Arc<HighRateSource>),
    Pixels(Vec<u8>),
    PitchAudio(Arc<HfrPitchAudioSourceProof>),
}

fn ordinal(value: i64, frames: u64) -> Option<u64> {
    u64::try_from(value).ok().filter(|n| *n < frames)
}
fn step_ordinal(value: i64, delta: i64, frames: u64) -> i64 {
    let last = frames.saturating_sub(1).min(i64::MAX as u64) as i64;
    value.clamp(0, last).saturating_add(delta).clamp(0, last)
}

fn matches_request(request: &Request, scope: &Scope, goal: Option<Goal>) -> bool {
    request.scope == *scope && goal == Some(request.goal)
}

fn pts_text((pts, numerator, denominator): (u64, u32, u32)) -> String {
    format!("PTS {pts} · таймбаза {numerator}/{denominator} с")
}

impl Studio {
    pub(super) fn high_rate_source_open(&mut self, media: Media, ctx: &egui::Context) {
        if self
            .high_rate
            .view
            .as_ref()
            .is_some_and(|view| view.scope.view_stays_open(self) && view.scope.source == media.path)
        {
            ctx.request_repaint();
            return;
        }
        self.high_rate_source_close();
        self.high_rate.next_session = self.high_rate.next_session.wrapping_add(1);
        let scope = Scope {
            session: self.high_rate.next_session,
            project: self.file.clone(),
            revision: self.rev,
            selection: self.bin_selection,
            source: media.path.clone(),
        };
        self.high_rate.view = Some(View {
            scope,
            media,
            proof: None,
            ordinal: 0,
            ready: None,
            paused: false,
            error: None,
            checked_at: Instant::now(),
            pitch: Pitch::Idle,
        });
        ctx.request_repaint();
    }

    pub(super) fn high_rate_source_close(&mut self) {
        self.high_rate.close();
    }

    pub(super) fn high_rate_source_busy(&self) -> bool {
        self.high_rate.worker.is_some()
    }

    fn high_rate_sync(&mut self, ctx: &egui::Context) {
        if self.pending.is_some()
            || self.closing
            || self.exiting
            || self
                .high_rate
                .view
                .as_ref()
                .is_some_and(|view| !view.scope.view_stays_open(self))
        {
            self.high_rate_source_close();
            return;
        }
        if self
            .high_rate
            .view
            .as_ref()
            .is_some_and(|view| view.scope.revision != self.rev)
        {
            self.high_rate.cancel();
            if let Some(view) = &mut self.high_rate.view {
                view.scope.revision = self.rev;
                view.ready = None;
                view.pitch = Pitch::Idle;
            }
        }
        if self.high_rate_pitch_cancel_required(ctx) {
            if self
                .high_rate
                .worker
                .as_ref()
                .is_some_and(|worker| worker.request.goal.pitch_input().is_some())
            {
                self.high_rate.cancel();
            }
            if let Some(view) = &mut self.high_rate.view {
                view.pitch = Pitch::Idle;
            }
        }
        let Some(view) = self.high_rate.view.as_mut() else {
            return;
        };
        let Some(proof) = view.proof.as_ref() else {
            return;
        };
        let now = Instant::now();
        if now >= view.checked_at {
            view.checked_at = now + RESEAL;
            if proof.revalidate_media(&view.media).is_err() {
                view.lose_source();
                self.high_rate.cancel();
                return;
            }
        }
        ctx.request_repaint_after(view.checked_at.saturating_duration_since(now));
    }

    pub(super) fn high_rate_source_tick(&mut self, ctx: &egui::Context) {
        self.high_rate_sync(ctx);
        self.high_rate_poll(ctx);
        if self.high_rate_source_busy() {
            return;
        }
        let Some(view) = self.high_rate.view.as_ref() else {
            return;
        };
        let Some(goal) = view.goal() else {
            return;
        };
        let request = Request {
            scope: view.scope.clone(),
            goal,
        };
        let proof = view.proof.clone();
        let media = view.media.clone();
        let tools = match self.tools() {
            Ok(tools) => tools,
            Err(error) => {
                self.high_rate_goal_error(goal, &error);
                return;
            }
        };
        let (tx, rx) = mpsc::channel();
        let wake = ctx.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let token = cancel.clone();
        let started = Instant::now();
        match thread::Builder::new()
            .name("kadrs-high-rate-source".into())
            .spawn(move || {
                let result = match goal {
                    Goal::Verify => verify_high_rate_source(&tools, &media, &token)
                        .map(|witness| Outcome::Verified(Arc::new(witness))),
                    Goal::Frame(frame) => proof
                        .as_ref()
                        .context("Нет подтверждённых часов исходника")
                        .and_then(|witness| {
                            preview_high_rate_frame(&tools, witness, frame, WIDTH, HEIGHT, &token)
                        })
                        .map(Outcome::Pixels),
                    Goal::PitchAudio(input) => proof
                        .as_ref()
                        .context("Нет подтверждённых часов исходника")
                        .and_then(|video| match input {
                            HfrPitchAudioInput::Pcm16 => {
                                prove_hfr_pitch_audio_source(&tools, &media, video, &token)
                            }
                            HfrPitchAudioInput::AacLc => {
                                prove_hfr_pitch_aac_source(&tools, &media, video, &token)
                            }
                        })
                        .map(|audio| Outcome::PitchAudio(Arc::new(audio))),
                };
                let _ = tx.send(result);
                wake.request_repaint();
            }) {
            Ok(_) => {
                self.high_rate.worker = Some(Worker {
                    request,
                    cancel,
                    rx,
                    started,
                })
            }
            Err(error) => self.high_rate_goal_error(goal, &error.into()),
        }
        ctx.request_repaint_after(POLL);
    }

    fn high_rate_poll(&mut self, ctx: &egui::Context) {
        let Some(worker) = &self.high_rate.worker else {
            return;
        };
        let matches_goal = self
            .high_rate
            .view
            .as_ref()
            .is_some_and(|view| matches_request(&worker.request, &view.scope, view.goal()));
        if !matches_goal {
            worker.cancel.store(true, Ordering::Release);
        }
        let result = match worker.rx.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Disconnected) => {
                Err(anyhow::anyhow!("Поток исходника завершился без результата"))
            }
            Err(mpsc::TryRecvError::Empty) => {
                ctx.request_repaint_after(POLL);
                return;
            }
        };
        let worker = self.high_rate.worker.take().expect("drained Source worker");
        if !matches_goal || worker.cancel.load(Ordering::Acquire) {
            return;
        }
        let Some(view) = &mut self.high_rate.view else {
            return;
        };
        match (worker.request.goal, result) {
            (Goal::Verify, Ok(Outcome::Verified(proof))) => {
                if proof.revalidate_media(&view.media).is_err() {
                    view.lose_source();
                } else {
                    view.checked_at = Instant::now() + RESEAL;
                    view.proof = Some(proof);
                    view.error = None;
                }
            }
            (Goal::Frame(frame), Ok(Outcome::Pixels(rgba))) => {
                let proof = view
                    .proof
                    .as_ref()
                    .filter(|source| source.frame_pts(frame).is_some());
                if !proof.is_some_and(|source| source.revalidate_media(&view.media).is_ok()) {
                    view.lose_source();
                } else if rgba.len() != WIDTH as usize * HEIGHT as usize * 4 {
                    self.high_rate_error("Декодер вернул неполный кадр исходника.".into());
                } else {
                    let image = egui::ColorImage::from_rgba_unmultiplied(
                        [WIDTH as usize, HEIGHT as usize],
                        &rgba,
                    );
                    view.ready = Some(Still {
                        request: worker.request.clone(),
                        pixels: ctx.load_texture(
                            "program-source-high-rate",
                            image,
                            egui::TextureOptions::LINEAR,
                        ),
                    });
                    view.error = None;
                }
            }
            (Goal::PitchAudio(mode), Ok(Outcome::PitchAudio(audio))) => {
                let result = (|| {
                    if !pitch_receipt_matches(
                        mode,
                        audio.input(),
                        audio.samples(),
                        audio.aac_padding(),
                    ) {
                        bail!("Проверка вернула другой профиль звука или неверный размер окна");
                    }
                    let video = view
                        .proof
                        .as_ref()
                        .context("Проверка видео больше недействительна")?;
                    audio.revalidate_for(&view.media, video)
                })();
                view.pitch = match result {
                    Ok(()) => Pitch::Ready(audio),
                    Err(error) => Pitch::Refused(mode, pitch_brief(&error)),
                };
            }
            (goal, Err(error)) => self.high_rate_goal_error(goal, &error),
            _ => self.high_rate_error("Ответ декодера не соответствует запросу.".into()),
        }
        ctx.request_repaint();
    }

    fn high_rate_goal_error(&mut self, goal: Goal, error: &anyhow::Error) {
        if let Some(mode) = goal.pitch_input() {
            if let Some(view) = &mut self.high_rate.view {
                view.pitch = Pitch::Refused(mode, pitch_brief(error));
            }
        } else {
            self.high_rate_error(brief(error));
        }
    }

    fn high_rate_error(&mut self, error: String) {
        if let Some(view) = self.high_rate.view.as_mut() {
            view.paused = true;
            view.ready = None;
            view.error = Some(error);
        }
    }

    pub(super) fn high_rate_source_window(&mut self, ctx: &egui::Context) {
        // Parent panels may change the bin or revision during this update,
        // after the early poll. Never draw the old still for that new state.
        self.high_rate_sync(ctx);
        let Some(view) = self.high_rate.view.as_ref() else {
            return;
        };
        let refusal = view
            .proof
            .as_ref()
            .and_then(|proof| self.high_rate_conform_refusal(proof));
        let pitch_refusal = view.proof.as_ref().and_then(|source| {
            self.high_rate_pitch_panel_refusal(view, source)
                .or_else(|| {
                    self.high_rate_pitch_cancel_required(ctx)
                        .then_some("Завершите текущую операцию перед проверкой звука.")
                })
        });
        let job = self.high_rate.worker.as_ref().map(|worker| {
            (
                worker.request.goal,
                worker.cancel.load(Ordering::Acquire),
                worker.started.elapsed().as_secs(),
            )
        });
        let screen = ctx.screen_rect();
        let mut open = true;
        let shown = egui::Window::new("Кадры исходника 144/240")
            .id(egui::Id::new("kadrs.high-rate-source"))
            .open(&mut open)
            .default_pos(egui::pos2(
                (screen.right() - 626.0).max(screen.left() + 10.0),
                screen.top() + 57.0,
            ))
            .default_width(565.0)
            .default_height((screen.height() - 120.0).clamp(270.0, 670.0))
            .min_width(355.0)
            .max_height((screen.height() - 105.0).max(270.0))
            .vscroll(true)
            .show(ctx, |ui| {
                self.high_rate
                    .view
                    .as_mut()
                    .and_then(|view| source_panel(ui, view, job, refusal, pitch_refusal))
            });
        let action = shown.and_then(|shown| shown.inner).flatten();
        if !open || matches!(action, Some(Action::Close)) {
            self.high_rate_source_close();
            return;
        }
        match action {
            Some(Action::Cancel) => {
                self.high_rate.cancel();
                let pitch = job.and_then(|(goal, _, _)| goal.pitch_input());
                if let Some(view) = self.high_rate.view.as_mut() {
                    if let Some(mode) = pitch {
                        view.pitch = Pitch::Canceled(mode);
                    } else {
                        view.paused = true;
                        view.error = None;
                    }
                }
            }
            Some(Action::Retry) => {
                if let Some(view) = self.high_rate.view.as_mut() {
                    view.paused = false;
                    view.error = None;
                }
            }
            Some(Action::Changed) => {
                // A different still never changes the whole-source PCM proof.
                if job.and_then(|(goal, _, _)| goal.pitch_input()).is_none() {
                    self.high_rate.cancel();
                }
            }
            Some(Action::Add) => self.high_rate_commit_current(),
            Some(Action::VerifyPitch(mode)) => self.high_rate_request_pitch(ctx, mode),
            Some(Action::AddPitch(mode)) => self.high_rate_commit_pitch(ctx, mode),
            _ => {}
        }
        if action.is_some() {
            ctx.request_repaint();
        }
    }

    fn high_rate_pitch_cancel_required(&self, ctx: &egui::Context) -> bool {
        self.pending.is_some()
            || self.media_proof_switch.is_some()
            || self.closing
            || self.exiting
            || self.importing
            || self.progress.is_some()
            || self.recovery_blocks_editor()
            || self.branch_busy()
            || self.autocut_write_busy()
            || self.matte47.is_open()
            || self.a1_gain.is_open()
            || ctx.input(|input| input.viewport().close_requested())
            || self
                .high_rate
                .view
                .as_ref()
                .is_some_and(|view| !view.scope.selected_media_matches(self, &view.media))
    }

    fn high_rate_pitch_panel_refusal(
        &self,
        view: &View,
        source: &HighRateSource,
    ) -> Option<&'static str> {
        if !view.scope.selected_media_matches(self, &view.media) {
            return Some("Выберите именно этот исходник в медиатеке.");
        }
        if !view.media.has_audio {
            return Some("У выбранного исходника нет встроенного звука.");
        }
        self.high_rate_pitch_conform_refusal(source)
    }

    fn high_rate_request_pitch(&mut self, ctx: &egui::Context, mode: HfrPitchAudioInput) {
        if self.high_rate_source_busy() || self.high_rate_pitch_cancel_required(ctx) {
            return;
        }
        let Some(view) = self.high_rate.view.as_ref() else {
            return;
        };
        let Some(source) = view.proof.as_ref() else {
            return;
        };
        if !view.scope.view_stays_open(self)
            || view.scope.revision != self.rev
            || self.high_rate_pitch_panel_refusal(view, source).is_some()
        {
            return;
        }
        if let Some(view) = &mut self.high_rate.view {
            view.pitch = Pitch::Requested(mode);
        }
    }

    fn high_rate_commit_pitch(&mut self, ctx: &egui::Context, mode: HfrPitchAudioInput) {
        if self.high_rate_source_busy() || self.high_rate_pitch_cancel_required(ctx) {
            return;
        }
        let Some(view) = self.high_rate.view.as_ref() else {
            return;
        };
        let (Some(video), Some(audio)) = (view.proof.as_ref(), view.pitch.ready_for(mode)) else {
            return;
        };
        if !view.scope.view_stays_open(self)
            || view.scope.revision != self.rev
            || self.high_rate_pitch_panel_refusal(view, video).is_some()
        {
            return;
        }
        let media = view.media.clone();
        let video = video.clone();
        let audio = audio.clone();
        if let Err(error) = audio.revalidate_for(&media, &video) {
            self.high_rate_goal_error(Goal::PitchAudio(mode), &error);
            return;
        }
        self.high_rate_add_to_v1_with_pitch_audio(media, &video, &audio);
    }

    fn high_rate_commit_current(&mut self) {
        if self.high_rate_source_busy() || self.pending.is_some() || self.closing || self.exiting {
            return;
        }
        let Some(view) = self
            .high_rate
            .view
            .as_ref()
            .filter(|view| view.scope.view_stays_open(self) && view.scope.revision == self.rev)
        else {
            return;
        };
        let Some(proof) = view.proof.clone() else {
            return;
        };
        let media = view.media.clone();
        if self.high_rate_conform_refusal(&proof).is_some() {
            return;
        }
        if proof.revalidate_media(&media).is_err() {
            if let Some(view) = self.high_rate.view.as_mut() {
                view.lose_source();
            }
            return;
        }
        self.high_rate_add_to_v1(media, &proof);
    }
}

#[derive(Clone, Copy)]
enum Action {
    Changed,
    Cancel,
    Retry,
    Add,
    VerifyPitch(HfrPitchAudioInput),
    AddPitch(HfrPitchAudioInput),
    Close,
}

fn pitch_brief(error: &anyhow::Error) -> String {
    format!("Звуковой режим не готов: {}", brief_details(error))
}
fn brief(error: &anyhow::Error) -> String {
    format!("Исходник не готов: {}", brief_details(error))
}
fn brief_details(error: &anyhow::Error) -> String {
    let details = format!("{error:#}");
    let mut chars = details
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c });
    let mut message: String = chars.by_ref().take(185).collect();
    if chars.next().is_some() {
        message.push('…');
    }
    message
}

fn source_panel(
    ui: &mut egui::Ui,
    view: &mut View,
    job: Option<(Goal, bool, u64)>,
    refusal: Option<&str>,
    pitch_refusal: Option<&str>,
) -> Option<Action> {
    ui.horizontal_wrapped(|ui| {
        ui.label(Rich::new("Исходник").strong().color(design::MINT));
        ui.label(name(&view.media.path));
    });
    ui.weak("Отдельные часы видео. Просмотр кадров не меняет курсор программы или монтаж.");
    let mut action = None;
    if let Some(proof) = &view.proof {
        let total = proof.frames();
        let fps = proof.fps();
        ui.weak(format!(
            "Проверено: {fps} fps CFR · {total} кадров · номера 0–{}",
            total - 1
        ));
        let mut wanted = view.ordinal;
        ui.horizontal_wrapped(|ui| {
            ui.label("Кадр исходника");
            ui.add(
                egui::DragValue::new(&mut wanted)
                    .clamp_existing_to_range(false)
                    .speed(1.0),
            );
            if ui.button("В начало").clicked() {
                wanted = 0;
            }
            if ui.button("Назад").clicked() {
                wanted = step_ordinal(wanted, -1, total);
            }
            if ui.button("Вперёд").clicked() {
                wanted = step_ordinal(wanted, 1, total);
            }
            if ui
                .button("В конец")
                .on_hover_text("Последний существующий кадр исходника.")
                .clicked()
            {
                wanted = (total - 1) as i64;
            }
        });
        if view.select(wanted) {
            action = Some(Action::Changed);
        }
    }

    let current = view.proof.as_ref().and_then(|proof| {
        let frame = ordinal(view.ordinal, proof.frames())?;
        let pts = proof.frame_pts(frame)?;
        Some((frame, pts))
    });
    let still = view.ready.as_ref().filter(|still| {
        matches_request(
            &still.request,
            &view.scope,
            current.map(|(frame, _)| Goal::Frame(frame)),
        )
    });
    if let Some((frame, pts)) = current {
        ui.label(
            Rich::new(format!(
                "{} #{frame} · {}",
                if still.is_some() {
                    "Показан кадр"
                } else {
                    "Запрошен кадр"
                },
                pts_text(pts)
            ))
            .strong(),
        );
    } else if view.proof.is_some() {
        ui.label(
            Rich::new("Номер кадра вне границ исходника.")
                .color(C::LIGHT_RED)
                .small(),
        );
    }

    if let Some((goal, stopping, seconds)) = job {
        ui.horizontal_wrapped(|ui| {
            ui.spinner();
            let phase = if stopping {
                "Останавливаем…"
            } else {
                match goal {
                    Goal::Verify => "Проверяем PTS исходника…",
                    Goal::Frame(_) => "Читаем кадр исходника…",
                    Goal::PitchAudio(HfrPitchAudioInput::Pcm16) => {
                        "Проверяем начало, шаг и длину PCM16…"
                    }
                    Goal::PitchAudio(HfrPitchAudioInput::AacLc) => {
                        "Проверяем окно MOV, пакеты AAC-LC и декодированные сэмплы…"
                    }
                }
            };
            ui.weak(format!("{phase} {seconds} с"));
            if ui
                .add_enabled(
                    !stopping,
                    egui::Button::new(if goal.pitch_input().is_some() {
                        "Отменить проверку звука"
                    } else {
                        "Отменить"
                    }),
                )
                .clicked()
            {
                action = Some(Action::Cancel);
            }
        });
    } else if view.paused {
        if ui
            .button(if view.proof.is_some() {
                "Повторить чтение"
            } else {
                "Повторить проверку"
            })
            .clicked()
        {
            action = Some(Action::Retry);
        }
    }
    if let Some(error) = &view.error {
        ui.label(Rich::new(error).small().color(C::LIGHT_RED));
    }
    ui.weak("Только локальные MP4/MOV: H.264, 8-битный SDR, без поворота, с подтверждёнными прогрессивными 144/240 fps. Остальное можно монтировать в обычном режиме.");
    ui.separator();
    ui.horizontal_wrapped(|ui| {
        if ui
            .add_enabled(
                view.proof.is_some() && refusal.is_none() && job.is_none(),
                egui::Button::new(
                    Rich::new("На V1 замедленно без звука исходника")
                        .strong()
                        .color(design::MINT),
                )
                .fill(design::MINT_DARK),
            )
            .on_hover_text(
                "Один исходный кадр на кадр программы 60 fps. Звук исходника в этом клипе выключен.",
            )
            .on_disabled_hover_text(refusal.unwrap_or("Дождитесь проверки исходника."))
            .clicked()
        {
            action = Some(Action::Add);
        }
        if ui.button("Закрыть").clicked() {
            action = Some(Action::Close);
        }
    });
    if let Some(note) = refusal {
        ui.weak(note);
    }
    if let Some(proof) = &view.proof {
        let rate = if proof.fps() == 144 {
            "5/12×"
        } else {
            "1/4×"
        };
        ui.weak(format!("60 fps · скорость {rate} · все кадры. В режиме без звука он выключен только у этого клипа."));
        ui.add_space(5.0);
        if let Some(next) = pitch_panel(ui, view, job.is_some(), pitch_refusal) {
            action = Some(next);
        }
    }
    // Keep every authoring action above the large physical still. The image
    // remains immediately below the deck, and scroll can reveal it at short sizes.
    ui.separator();
    let width = ui.available_width().clamp(160.0, 620.0);
    let extent = egui::vec2(width, width * HEIGHT as f32 / WIDTH as f32);
    if let Some(still) = still {
        ui.add(egui::Image::new((still.pixels.id(), extent)));
    } else {
        let (rect, _) = ui.allocate_exact_size(extent, Sense::hover());
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, 3.0, design::BACKGROUND);
        let hint = if view.error.is_some() {
            "Кадр недоступен"
        } else if view.proof.is_none() {
            "Ещё нет проверенных кадров исходника"
        } else if current.is_none() {
            "Выберите существующий кадр"
        } else if view.paused {
            "Чтение кадра отменено"
        } else {
            "Декодируем запрошенный кадр"
        };
        painter.text(
            rect.center(),
            Align2::CENTER_CENTER,
            hint,
            FontId::proportional(14.0),
            design::MUTED,
        );
    }

    ui.weak("Покадровый просмотр, не воспроизведение в реальном времени.");
    action
}

fn pitch_mode_title(mode: HfrPitchAudioInput) -> &'static str {
    match mode {
        HfrPitchAudioInput::Pcm16 => "PCM16",
        HfrPitchAudioInput::AacLc => "AAC-LC",
    }
}

fn aac_proof_labels(samples: u64, padding: u64) -> (String, String) {
    (
        format!("AAC-LC проверен: [0, {samples}) пар сэмплов · 48 кГц · стерео"),
        format!("Исключены: 1024 стартовые пары (задержка кодека), {padding} конечных пар (заполнение)."),
    )
}

fn pitch_panel(
    ui: &mut egui::Ui,
    view: &View,
    busy: bool,
    refusal: Option<&str>,
) -> Option<Action> {
    ui.label(
        Rich::new("Замедление со звуком")
            .strong()
            .color(design::MINT),
    );
    ui.weak("Высота звука снижается вместе со скоростью; другие дорожки не меняются. AAC-LC: только проверенный QuickTime MOV.");

    let mut action = None;
    for (mode, verify, apply, hint) in [
        (HfrPitchAudioInput::Pcm16, "Проверить исходный звук", "На V1 замедленно со звуком · ниже тон",
            "Проверить непрерывный исходный PCM16 и его точную длительность. Монтаж ещё не меняется."),
        (HfrPitchAudioInput::AacLc, "Проверить AAC-LC", "На V1 с AAC-LC · ниже тон",
            "Проверить реальный QuickTime MOV: AAC-LC, 48 кГц, стерео, один точный интервал. Это проверка входа, не кодирование."),
    ] {
        ui.horizontal_wrapped(|ui| {
            ui.label(Rich::new(pitch_mode_title(mode)).strong().small());
            let proven = view.pitch.ready_for(mode).is_some();
            if ui.add_enabled(
                refusal.is_none() && !busy && !proven && !matches!(view.pitch, Pitch::Requested(_)),
                egui::Button::new(verify),
            ).on_hover_text(hint)
             .on_disabled_hover_text(refusal.unwrap_or(if proven { "Источник уже проверен." } else { "Дождитесь завершения текущей проверки." }))
             .clicked() {
                action = Some(Action::VerifyPitch(mode));
            }
            if ui.add_enabled(
                refusal.is_none() && !busy && proven,
                egui::Button::new(Rich::new(apply).strong().color(design::MINT))
                    .fill(design::MINT_DARK),
            ).on_disabled_hover_text(refusal.unwrap_or("Сначала проверьте этот звуковой профиль."))
             .on_hover_text("Добавить целый исходник. Встроенный звук замедлится с видео и станет ниже; обычная вставка не меняется.")
             .clicked() {
                action = Some(Action::AddPitch(mode));
            }
        });
    }
    match &view.pitch {
        Pitch::Ready(proof) => match proof.input() {
            HfrPitchAudioInput::Pcm16 => {
                ui.label(
                    Rich::new(format!(
                        "Звук проверен: PCM16 стерео 48 кГц · {} пар сэмплов исходника",
                        proof.samples()
                    ))
                    .small()
                    .color(design::MINT),
                );
            }
            HfrPitchAudioInput::AacLc => {
                if let Some(padding) = proof.aac_padding() {
                    let (window, excluded) = aac_proof_labels(proof.samples(), padding);
                    ui.label(Rich::new(window).small().color(design::MINT));
                    ui.weak(excluded);
                }
            }
        },
        Pitch::Refused(mode, error) => {
            ui.label(
                Rich::new(format!("{} · {error}", pitch_mode_title(*mode)))
                    .small()
                    .color(C::LIGHT_RED),
            );
        }
        Pitch::Canceled(mode) => {
            ui.weak(format!(
                "Проверка {} отменена. Проект не изменён.",
                pitch_mode_title(*mode)
            ));
        }
        Pitch::Idle | Pitch::Requested(_) => {
            if let Some(reason) = refusal {
                ui.weak(reason);
            }
        }
    }
    action
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_source_end_and_actual_pts_labels_are_not_program_milliseconds() {
        assert_eq!(ordinal(239, 240), Some(239));
        assert_eq!(ordinal(240, 240), None);
        assert_eq!(ordinal(-1, 240), None);
        assert_eq!(step_ordinal(239, 1, 240), 239);
        assert_eq!(step_ordinal(0, -1, 240), 0);
        assert_eq!(step_ordinal(12, -1, 240), 11);
        assert_eq!(
            pts_text((31_744, 1, 36_864)),
            "PTS 31744 · таймбаза 1/36864 с"
        );
    }

    #[test]
    fn pitch_request_is_whole_source_but_not_valid_after_project_or_selection_change() {
        let scope = Scope {
            session: 11,
            project: Some("project.kadrs".into()),
            revision: 4,
            selection: Some(3),
            source: "/original.mov".into(),
        };
        let work = Request {
            scope: scope.clone(),
            goal: Goal::PitchAudio(HfrPitchAudioInput::Pcm16),
        };
        assert!(matches_request(
            &work,
            &scope,
            Some(Goal::PitchAudio(HfrPitchAudioInput::Pcm16))
        ));
        assert!(!matches_request(&work, &scope, Some(Goal::Frame(0))));
        assert!(!matches_request(&work, &scope, None));

        for stale in [
            Scope {
                selection: Some(2),
                ..scope.clone()
            },
            Scope {
                source: "/replacement.mov".into(),
                ..scope.clone()
            },
            Scope {
                project: Some("elsewhere.kadrs".into()),
                ..scope.clone()
            },
            Scope {
                revision: 5,
                ..scope.clone()
            },
            Scope {
                session: 12,
                ..scope.clone()
            },
        ] {
            assert!(!matches_request(
                &work,
                &stale,
                Some(Goal::PitchAudio(HfrPitchAudioInput::Pcm16))
            ));
        }
    }

    #[test]
    fn aac_witness_cannot_author_pcm_and_must_show_exact_logical_window() {
        use HfrPitchAudioInput::{AacLc, Pcm16};
        assert!(pitch_receipt_matches(AacLc, AacLc, 48000, Some(128)));
        assert!(pitch_receipt_matches(AacLc, AacLc, 96000, Some(256)));
        assert!(pitch_receipt_matches(AacLc, AacLc, 384000, Some(0)));
        assert!(pitch_receipt_matches(Pcm16, Pcm16, 48000, None));
        assert!(!pitch_receipt_matches(AacLc, Pcm16, 48000, None));
        assert!(!pitch_receipt_matches(Pcm16, AacLc, 48000, Some(128)));
        assert!(!pitch_receipt_matches(AacLc, AacLc, 48000, None));
        assert!(!pitch_receipt_matches(AacLc, AacLc, 48000, Some(129)));
        assert!(!pitch_receipt_matches(AacLc, AacLc, 0, Some(0)));
        assert_eq!(
            aac_proof_labels(48000, 128),
            (
                "AAC-LC проверен: [0, 48000) пар сэмплов · 48 кГц · стерео".into(),
                "Исключены: 1024 стартовые пары (задержка кодека), 128 конечных пар (заполнение)."
                    .into(),
            )
        );
        let scope = Scope {
            session: 3,
            project: None,
            revision: 1,
            selection: Some(0),
            source: "/a.mov".into(),
        };
        let request = Request {
            scope: scope.clone(),
            goal: Goal::PitchAudio(AacLc),
        };
        assert!(matches_request(
            &request,
            &scope,
            Some(Goal::PitchAudio(AacLc))
        ));
        assert!(!matches_request(
            &request,
            &scope,
            Some(Goal::PitchAudio(Pcm16))
        ));
    }

    #[test]
    fn newest_source_request_rejects_stale_session_revision_and_frame() {
        let scope = Scope {
            session: 8,
            revision: 3,
            project: Some("video.kadrs".into()),
            selection: Some(2),
            source: "/private/original.mp4".into(),
        };
        let work = Request {
            scope: scope.clone(),
            goal: Goal::Frame(37),
        };
        assert!(matches_request(&work, &scope, Some(Goal::Frame(37))));
        assert!(!matches_request(&work, &scope, Some(Goal::Frame(38))));
        assert!(!matches_request(&work, &scope, None));
        let mut future = scope;
        future.revision += 1;
        assert!(!matches_request(&work, &future, Some(Goal::Frame(37))));
        future.revision -= 1;
        future.session += 1;
        assert!(!matches_request(&work, &future, Some(Goal::Frame(37))));
    }
}
