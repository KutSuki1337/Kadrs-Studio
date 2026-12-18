//! Local path-independent SDR 3D LUT authoring for one V1 clip.
use super::*;
use kadrs::{
    native_v1::NativeSpan, sdr_lut::CubeLut, sdr_lut_model::SdrLutApplication,
    three_point_source::SourceProof,
};

const TITLE: &str = "Таблица цвета SDR";
const POLL: Duration = Duration::from_millis(100);

#[derive(Default)]
pub(super) struct SdrLutUi {
    view: Option<View>,
    worker: Option<Worker>,
    serial: u64,
}

#[derive(Clone, PartialEq, Eq)]
struct Scope {
    serial: u64,
    rev: u64,
    file: Option<PathBuf>,
    id: u64,
    media: Media,
    fps: u32,
    timing: ScopeTiming,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ScopeTiming {
    Ordinary { in_ms: u64, out_ms: u64 },
    Native(NativeSpan),
}

impl ScopeTiming {
    fn capture(cut: &Timeline, clip: &Clip) -> Result<Self> {
        match cut.sdr_lut_native_span(clip.id)? {
            Some(span) => {
                if cut.native_v1.is_none()
                    || span.id != clip.id
                    || span.end.checked_sub(span.start)
                        != span.source_out.checked_sub(span.source_in)
                    || span.end <= span.start
                {
                    bail!("Точные границы Source и Program у клипа V1 не совпали.");
                }
                Ok(Self::Native(span))
            }
            None if cut.native_v1.is_none() => Ok(Self::Ordinary {
                in_ms: clip.in_ms,
                out_ms: clip.out_ms,
            }),
            // Never treat the legacy millisecond shadows as an exact Native span.
            None => bail!("Нет точного диапазона Native V1 для выбранного клипа."),
        }
    }

    fn native(self) -> bool {
        matches!(self, Self::Native(_))
    }

    fn bounds_label(self, fps: u32) -> String {
        match self {
            Self::Ordinary { in_ms, out_ms } => {
                format!("Исходник [{in_ms}, {out_ms}) мс · {fps} кадр/с")
            }
            Self::Native(span) => format!(
                "Source [{}, {}) · Program [{}, {})",
                span.source_in, span.source_out, span.start, span.end
            ),
        }
    }

    fn native_length(self, fps: u32) -> Option<String> {
        let Self::Native(span) = self else {
            return None;
        };
        Some(format!(
            "Длина: {} кадр. · {fps} кадр/с · точные номера с нуля",
            span.end - span.start
        ))
    }

    fn lut_project_version(self) -> u32 {
        if self.native() {
            36
        } else {
            35
        }
    }

    fn verify_decoded_source(self, proof: &SourceProof, fps: u32) -> Result<()> {
        if proof.fps() != fps {
            bail!("Частота проверенного оригинала не совпала со шкалой проекта.");
        }
        if let Self::Native(span) = self {
            if span.source_out > proof.frame_count() {
                bail!(
                    "Точный Source OUT {} выходит за {} кадров проверенного оригинала.",
                    span.source_out,
                    proof.frame_count()
                );
            }
        }
        Ok(())
    }
}

impl Scope {
    fn verify_target(&self, cut: &Timeline) -> Result<()> {
        let clip = cut
            .base
            .clips
            .iter()
            .find(|clip| clip.id == self.id)
            .context("Выбранный V1 больше не существует.")?;
        if cut.base.fps != self.fps
            || clip.media != self.media
            || ScopeTiming::capture(cut, clip)? != self.timing
        {
            bail!("После начала проверки изменились оригинал или точные границы клипа.");
        }
        Ok(())
    }

    fn matches(&self, app: &Studio) -> bool {
        app.sdr_lut_allowed()
            && app.rev == self.rev
            && app.file == self.file
            && app.choice == Some(Selection::Video(self.id))
            && self.verify_target(&app.cut).is_ok()
    }
}

struct View {
    scope: Scope,
    review: Option<Review>,
    ready_to_commit: Option<Review>,
    review_strength: u8,
    attached_strength: u8,
    status: Option<(String, bool)>,
}

impl View {
    fn report(&mut self, text: impl Into<String>, error: bool) {
        self.status = Some((text.into(), error));
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Intent {
    Import,
    Strength,
}

impl Intent {
    fn apply_label(self) -> &'static str {
        match self {
            Self::Import => "Применить LUT",
            Self::Strength => "Применить интенсивность",
        }
    }
}

#[derive(Clone)]
struct Review {
    binding: SdrLutApplication,
    witness: SourceProof,
    intent: Intent,
}

enum JobInput {
    Load(PathBuf),
    CheckStrength(SdrLutApplication),
    FreshApply(Review),
}

impl JobInput {
    fn name(&self) -> &'static str {
        match self {
            Self::Load(_) => "Чтение .cube и проверка оригинала",
            Self::CheckStrength(_) => "Проверка интенсивности и оригинала",
            Self::FreshApply(_) => "Повторная проверка оригинала перед применением",
        }
    }
}

enum ResultKind {
    Review(Review),
    ReadyToCommit(Review),
}

struct Worker {
    scope: Scope,
    cancel: Arc<AtomicBool>,
    rx: mpsc::Receiver<Result<ResultKind>>,
    label: &'static str,
    started: Instant,
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}

enum Action {
    Pick,
    CheckStrength,
    Apply,
    Reject,
    Clear,
    Stop,
    Close,
}

fn profile_label(binding: &SdrLutApplication) -> &'static str {
    profile_at_strength(&binding.cube, binding.strength)
}

fn profile_at_strength(cube: &CubeLut, strength: u8) -> &'static str {
    match (cube.is_identity(), strength) {
        (true, _) => "Неактивен: нейтральная таблица",
        (false, 0) => "Неактивен: интенсивность 0%",
        _ => "Активный LUT",
    }
}

fn checked_source(
    tools: &MediaTools,
    candidate: &Timeline,
    scope: &Scope,
    previous: Option<&SourceProof>,
    cancel: &AtomicBool,
) -> Result<SourceProof> {
    scope.verify_target(candidate)?;
    if let Some(previous) = previous {
        scope.timing.verify_decoded_source(previous, scope.fps)?;
        previous
            .revalidate(&scope.media)
            .context("Оригинал изменился после просмотра LUT")?;
    }
    let witness = SourceProof::verify(tools, &scope.media, scope.fps, cancel)?;
    scope.timing.verify_decoded_source(&witness, scope.fps)?;
    compose::verify_sdr_lut_clip(tools, candidate, scope.id, cancel)?;
    witness.revalidate(&scope.media)?;
    if let Some(previous) = previous {
        previous.revalidate(&scope.media)?;
        if !previous.same_file(&witness)? {
            bail!("Оригинал после просмотра LUT больше не тот же файл.");
        }
    }
    if cancel.load(Ordering::Acquire) {
        bail!("Проверка остановлена.");
    }
    Ok(witness)
}

fn run_worker(
    tools: &MediaTools,
    mut candidate: Timeline,
    scope: &Scope,
    input: JobInput,
    cancel: &AtomicBool,
) -> Result<ResultKind> {
    if cancel.load(Ordering::Acquire) {
        bail!("Проверка остановлена.");
    }
    let (binding, intent, previous) = match input {
        JobInput::Load(path) => {
            let cube =
                CubeLut::read(&path).context("Не удалось прочитать локальную таблицу .cube")?;
            (
                SdrLutApplication {
                    clip_id: scope.id,
                    cube,
                    strength: 100,
                },
                Intent::Import,
                None,
            )
        }
        JobInput::CheckStrength(binding) => (binding, Intent::Strength, None),
        JobInput::FreshApply(review) => (review.binding, review.intent, Some(review.witness)),
    };
    if cancel.load(Ordering::Acquire) {
        bail!("Проверка остановлена.");
    }
    scope.verify_target(&candidate)?;
    candidate.set_v1_sdr_lut(Some(binding.clone()))?;
    let witness = checked_source(tools, &candidate, scope, previous.as_ref(), cancel)?;
    let review = Review {
        binding,
        witness,
        intent,
    };
    Ok(if previous.is_some() {
        ResultKind::ReadyToCommit(review)
    } else {
        ResultKind::Review(review)
    })
}

pub(super) fn inspector_entry(ui: &mut egui::Ui, cut: &Timeline, id: u64) -> bool {
    let same_clip = cut
        .v1_sdr_lut
        .as_ref()
        .filter(|binding| binding.clip_id == id);
    let reason = if cut.track_locks.is_edit_locked(EditLane::V1) {
        Some("Снимите блокировку V1, чтобы изменить LUT.".to_string())
    } else if cut
        .v1_sdr_lut
        .as_ref()
        .is_some_and(|binding| binding.clip_id != id)
    {
        Some("В проекте уже есть LUT на другом клипе V1. Чтобы перенести его, сначала снимите привязку там.".into())
    } else if same_clip.is_some() {
        // Even a missing or externally changed original must not block removal.
        None
    } else {
        cut.validate_sdr_lut_target(id)
            .err()
            .map(|error| format!("{error:#}"))
    };
    let clicked = ui
        .add_enabled(reason.is_none(), egui::Button::new("Таблица цвета .cube…"))
        .on_hover_text(
            "Локальная 3D-таблица SDR для цвета выбранного V1. Изменение после отдельной проверки.",
        )
        .on_disabled_hover_text(reason.as_deref().unwrap_or(""))
        .clicked();
    if let Some(binding) = same_clip {
        ui.label(
            Rich::new(format!(
                "{} · {}%",
                profile_label(binding),
                binding.strength
            ))
            .small()
            .color(if binding.is_active() {
                design::MINT
            } else {
                design::MUTED
            }),
        );
    }
    clicked
}

impl Studio {
    fn sdr_lut_allowed(&self) -> bool {
        self.pending.is_none()
            && !self.closing
            && !self.exiting
            && self.progress.is_none()
            && !self.branch_busy()
            && !self.recovery_blocks_editor()
            && !self.matte47.is_open()
            && !self.export13.is_open()
    }

    pub(super) fn sdr_lut_open(&mut self, id: u64, ctx: &egui::Context) {
        if !self.sdr_lut_allowed() || self.choice != Some(Selection::Video(id)) {
            return;
        }
        if self
            .sdr_lut
            .view
            .as_ref()
            .is_some_and(|view| view.scope.id == id && view.scope.matches(self))
        {
            ctx.request_repaint();
            return;
        }
        self.sdr_lut_close();
        let Some(clip) = self.cut.base.clips.iter().find(|clip| clip.id == id) else {
            return;
        };
        let timing = match ScopeTiming::capture(&self.cut, clip) {
            Ok(timing) => timing,
            Err(error) => {
                self.err(format!(
                    "Не удалось установить точный диапазон LUT: {error:#}"
                ));
                return;
            }
        };
        self.sdr_lut.serial = self.sdr_lut.serial.wrapping_add(1);
        self.sdr_lut.view = Some(View {
            scope: Scope {
                serial: self.sdr_lut.serial,
                rev: self.rev,
                file: self.file.clone(),
                id,
                media: clip.media.clone(),
                fps: self.cut.base.fps,
                timing,
            },
            review: None,
            ready_to_commit: None,
            review_strength: 100,
            attached_strength: self
                .cut
                .v1_sdr_lut
                .as_ref()
                .filter(|binding| binding.clip_id == id)
                .map_or(100, |binding| binding.strength),
            status: None,
        });
        ctx.request_repaint();
    }

    fn sdr_lut_cancel_work(&self) {
        if let Some(worker) = &self.sdr_lut.worker {
            worker.cancel.store(true, Ordering::Release);
        }
    }

    pub(super) fn sdr_lut_close(&mut self) {
        self.sdr_lut_cancel_work();
        self.sdr_lut.view = None;
    }

    pub(super) fn sdr_lut_busy(&self) -> bool {
        self.sdr_lut.worker.is_some()
    }

    pub(super) fn sdr_lut_sync(&mut self) {
        if self
            .sdr_lut
            .view
            .as_ref()
            .is_some_and(|view| !view.scope.matches(self))
        {
            self.sdr_lut_close();
        }
    }

    pub(super) fn sdr_lut_tick(&mut self, ctx: &egui::Context) {
        self.sdr_lut_sync();
        // Retire workers even behind a pending Open/Close, or during shutdown.
        let message = self
            .sdr_lut
            .worker
            .as_ref()
            .and_then(|worker| match worker.rx.try_recv() {
                Ok(message) => Some(message),
                Err(mpsc::TryRecvError::Disconnected) => {
                    Some(Err(anyhow::anyhow!("Проверка завершилась без результата.")))
                }
                Err(mpsc::TryRecvError::Empty) => None,
            });
        if let Some(message) = message {
            if let Some(worker) = self.sdr_lut.worker.take() {
                if !worker.cancel.load(Ordering::Acquire) {
                    if let Some(view) = self
                        .sdr_lut
                        .view
                        .as_mut()
                        .filter(|view| view.scope == worker.scope)
                    {
                        match message {
                            Ok(ResultKind::Review(review)) => {
                                view.review_strength = review.binding.strength;
                                view.review = Some(review);
                                view.report("Проверено. Монтаж пока не изменён.", false);
                            }
                            Ok(ResultKind::ReadyToCommit(review)) => {
                                view.ready_to_commit = Some(review);
                            }
                            Err(error) => view.report(format!("LUT не применён: {error:#}"), true),
                        }
                    }
                }
            }
        }
        if self.sdr_lut_busy() {
            ctx.request_repaint_after(POLL);
        }
    }

    fn sdr_lut_submit(&mut self, ctx: &egui::Context, input: JobInput) {
        if self.sdr_lut_busy() || !self.sdr_lut_allowed() {
            return;
        }
        let tools = self.tools();
        let Some(view) = self.sdr_lut.view.as_mut() else {
            return;
        };
        let tools = match tools {
            Ok(tools) => tools,
            Err(error) => {
                view.report(format!("Не удалось запустить проверку: {error:#}"), true);
                return;
            }
        };
        let scope = view.scope.clone();
        let work_scope = scope.clone();
        let candidate = self.cut.clone();
        let label = input.name();
        let cancel = Arc::new(AtomicBool::new(false));
        let token = Arc::clone(&cancel);
        let repaint = ctx.clone();
        let (tx, rx) = mpsc::channel();
        match thread::Builder::new()
            .name("kadrs-sdr-lut-review".into())
            .spawn(move || {
                let result = run_worker(&tools, candidate, &work_scope, input, &token);
                let _ = tx.send(result);
                repaint.request_repaint();
            }) {
            Ok(_) => {
                self.sdr_lut.worker = Some(Worker {
                    scope,
                    cancel,
                    rx,
                    label,
                    started: Instant::now(),
                });
                view.status = None;
                ctx.request_repaint_after(POLL);
            }
            Err(error) => view.report(format!("Не удалось запустить проверку: {error}"), true),
        }
    }

    fn sdr_lut_pick_path(&self) -> Option<PathBuf> {
        // Test only the transport of the chooser result in a QA-enabled debug
        // process. Parsing, verification, review and application are unchanged.
        #[cfg(debug_assertions)]
        if self.qa.is_some() {
            if let Some(path) = env::var_os("KADRS_QA_SDR_LUT_PATH") {
                return Some(PathBuf::from(path));
            }
        }
        rfd::FileDialog::new()
            .set_title("Открыть локальную 3D-таблицу")
            .add_filter("3D LUT (.cube)", &["cube"])
            .pick_file()
    }

    fn sdr_lut_action(&mut self, ctx: &egui::Context, action: Action) {
        self.sdr_lut_sync();
        if matches!(action, Action::Close) {
            self.sdr_lut_close();
            return;
        }
        if matches!(action, Action::Stop) {
            self.sdr_lut_cancel_work();
            if let Some(view) = self.sdr_lut.view.as_mut() {
                view.ready_to_commit = None;
                view.report("Проверка отменена. Монтаж не изменён.", false);
            }
            return;
        }
        if self.sdr_lut_busy() {
            return;
        }
        let Some(view) = self.sdr_lut.view.as_mut() else {
            return;
        };
        let id = view.scope.id;
        match action {
            Action::Pick => {
                let path = self.sdr_lut_pick_path();
                self.sdr_lut_sync();
                if let Some(path) = path {
                    self.sdr_lut_submit(ctx, JobInput::Load(path));
                }
            }
            Action::CheckStrength => {
                let Some(binding) = self.cut.v1_sdr_lut.as_ref().filter(|app| app.clip_id == id)
                else {
                    return;
                };
                if view.attached_strength != binding.strength {
                    let mut candidate = binding.clone();
                    candidate.strength = view.attached_strength;
                    self.sdr_lut_submit(ctx, JobInput::CheckStrength(candidate));
                }
            }
            Action::Apply => {
                if let Some(mut review) = view.review.clone() {
                    review.binding.strength = view.review_strength;
                    self.sdr_lut_submit(ctx, JobInput::FreshApply(review));
                }
            }
            Action::Reject => {
                view.review = None;
                view.ready_to_commit = None;
                view.report("Черновик LUT отклонён. Монтаж не изменён.", false);
            }
            Action::Clear => {
                if !self
                    .cut
                    .v1_sdr_lut
                    .as_ref()
                    .is_some_and(|binding| binding.clip_id == id)
                {
                    return;
                }
                if self.mutate(|t| t.set_v1_sdr_lut(None)).is_some() {
                    self.sdr_lut_close();
                    self.note(format!("LUT снят с V1 #{id}. Отмена: Ctrl+Z."));
                } else if let Some(view) = self.sdr_lut.view.as_mut() {
                    view.report(format!("LUT не снят: {}", self.note.0), true);
                }
            }
            Action::Stop | Action::Close => {}
        }
        ctx.request_repaint();
    }

    fn sdr_lut_publish(&mut self, ctx: &egui::Context) {
        // Call only after the actual UI pass: a same-turn Close, Stop, edit,
        // or selection change can still discard the completed verification.
        self.sdr_lut_sync();
        let Some(view) = self.sdr_lut.view.as_mut() else {
            return;
        };
        let Some(review) = view.ready_to_commit.take() else {
            return;
        };
        let scope = view.scope.clone();
        let binding = review.binding;
        if !view.review.as_ref().is_some_and(|initial| {
            initial.intent == review.intent
                && initial.binding.cube == binding.cube
                && initial.binding.clip_id == binding.clip_id
                && view.review_strength == binding.strength
        }) || self.cut.v1_sdr_lut.as_ref() == Some(&binding)
        {
            view.report("Нет новой проверенной правки LUT.", false);
            return;
        }
        if let Err(error) = scope
            .timing
            .verify_decoded_source(&review.witness, scope.fps)
            .and_then(|()| review.witness.revalidate(&scope.media))
        {
            view.report(
                format!("Оригинал не прошёл финальную проверку: {error:#}"),
                true,
            );
            return;
        }
        let strength = binding.strength;
        let id = scope.id;
        if self
            .mutate(|timeline| {
                scope.verify_target(timeline)?;
                timeline.set_v1_sdr_lut(Some(binding))?;
                scope.verify_target(timeline)
            })
            .is_some()
        {
            self.sdr_lut_close();
            self.note(format!("LUT на V1 #{id} · {strength}%. Отмена: Ctrl+Z."));
            ctx.request_repaint();
        } else if let Some(view) = self.sdr_lut.view.as_mut() {
            view.report(format!("LUT не применён: {}", self.note.0), true);
        }
    }

    pub(super) fn sdr_lut_window(&mut self, ctx: &egui::Context) {
        self.sdr_lut_sync();
        let Some(view) = self.sdr_lut.view.as_mut() else {
            return;
        };
        let attached = self
            .cut
            .v1_sdr_lut
            .as_ref()
            .filter(|binding| binding.clip_id == view.scope.id);
        let worker = self.sdr_lut.worker.as_ref();
        let committing = view.ready_to_commit.is_some();
        let busy = worker.is_some() || committing;
        let screen = ctx.screen_rect();
        let width = (screen.width() * 0.37).clamp(330.0, 484.0);
        let mut opened = true;
        let action = egui::Window::new(TITLE)
            .id(egui::Id::new("kadrs57.sdr-lut"))
            .default_pos(egui::pos2(
                (screen.right() - width - 18.0).max(screen.left() + 8.0),
                screen.top() + 55.0,
            ))
            .default_width(width)
            .max_width(width + 8.0)
            .resizable(false)
            .collapsible(false)
            .open(&mut opened)
            .show(ctx, |ui| {
                ui.set_width(width);
                draw_view(ui, view, attached, worker, committing, busy)
            })
            .and_then(|response| response.inner)
            .flatten();
        if !opened {
            self.sdr_lut_close();
            return;
        }
        if let Some(action) = action {
            self.sdr_lut_action(ctx, action);
        }
        self.sdr_lut_publish(ctx);
    }
}

fn draw_view(
    ui: &mut egui::Ui,
    view: &mut View,
    attached: Option<&SdrLutApplication>,
    worker: Option<&Worker>,
    committing: bool,
    busy: bool,
) -> Option<Action> {
    let mut action = None;
    ui.add(
        egui::Label::new(
            Rich::new(format!(
                "V1 #{} · {}",
                view.scope.id,
                name(&view.scope.media.path),
            ))
            .strong(),
        )
        .truncate(),
    );
    let timing = view.scope.timing;
    ui.label(
        Rich::new(timing.bounds_label(view.scope.fps))
            .small()
            .monospace()
            .color(design::MUTED),
    );
    if let Some(length) = timing.native_length(view.scope.fps) {
        ui.label(Rich::new(length).small().monospace().color(design::MUTED))
            .on_hover_text(
                "IN входит, OUT не входит. Source — кадры оригинала, Program — кадры программы.",
            );
    }
    ui.small(if timing.native() {
        "Точное Native V1 1× · локальное SDR BT.709 · один LUT в проекте."
    } else {
        "Только обычный V1 1× · локальное SDR BT.709 · один LUT в проекте."
    });
    ui.separator();

    if let Some(review) = &view.review {
        draw_review(
            ui,
            review,
            timing,
            &mut view.review_strength,
            attached.is_some(),
            busy,
        );
        ui.horizontal_wrapped(|ui| {
            let same = attached.is_some_and(|binding| {
                binding.cube == review.binding.cube && binding.strength == view.review_strength
            });
            if ui
                .add_enabled(
                    !busy && !same,
                    egui::Button::new(review.intent.apply_label()).fill(design::MINT_DARK),
                )
                .on_disabled_hover_text(
                    "Проверка ещё идёт или эта таблица с такой интенсивностью уже применена.",
                )
                .clicked()
            {
                action = Some(Action::Apply);
            }
            if ui
                .add_enabled(!busy, egui::Button::new("Отказаться"))
                .clicked()
            {
                action = Some(Action::Reject);
            }
            if ui
                .add_enabled(!busy, egui::Button::new("Выбрать другую .cube…"))
                .clicked()
            {
                action = Some(Action::Pick);
            }
        });
    } else {
        if let Some(binding) = attached {
            ui.label(
                Rich::new(format!(
                    "{} · {}×{}×{} · {}%",
                    profile_label(binding),
                    binding.cube.size(),
                    binding.cube.size(),
                    binding.cube.size(),
                    binding.strength,
                ))
                .strong(),
            );
            ui.small("Таблица уже в проекте. Исходный .cube для изменения интенсивности не нужен.");
            ui.add_enabled_ui(!busy, |ui| {
                ui.add(
                    egui::Slider::new(&mut view.attached_strength, 0..=100)
                        .text("Интенсивность, %"),
                );
            });
            ui.horizontal_wrapped(|ui| {
                if ui
                    .add_enabled(
                        !busy && view.attached_strength != binding.strength,
                        egui::Button::new("Проверить интенсивность"),
                    )
                    .clicked()
                {
                    action = Some(Action::CheckStrength);
                }
                if ui
                    .add_enabled(!busy, egui::Button::new("Снять LUT"))
                    .on_hover_text("Убирает таблицу с этого клипа в одной операции Undo.")
                    .clicked()
                {
                    action = Some(Action::Clear);
                }
            });
        } else {
            ui.small("Таблица 3D .cube 2–33; только значения 0–1, без 1D и шейпера.");
            ui.small("Перед применением проверяются кадры и явные BT.709-теги оригинала.");
        }
        if ui
            .add_enabled(!busy, egui::Button::new("Выбрать .cube…"))
            .clicked()
        {
            action = Some(Action::Pick);
        }
    }

    ui.separator();
    if let Some(worker) = worker {
        ui.horizontal_wrapped(|ui| {
            ui.spinner();
            let label = if worker.cancel.load(Ordering::Acquire) {
                "Останавливается"
            } else {
                worker.label
            };
            ui.small(format!(
                "{} · {} с",
                label,
                worker.started.elapsed().as_secs()
            ));
        });
    } else if committing {
        ui.small("Повторная проверка пройдена.");
    } else if let Some((message, error)) = &view.status {
        // Bound the panel before displaying a parser diagnostic from user data.
        ui.add(
            egui::Label::new(Rich::new(message).small().color(if *error {
                C::LIGHT_RED
            } else {
                design::MINT
            }))
            .truncate(),
        )
        .on_hover_text(message);
    }
    ui.horizontal_wrapped(|ui| {
        if busy
            && (committing || worker.is_some_and(|worker| !worker.cancel.load(Ordering::Acquire)))
            && ui.button("Остановить").clicked()
        {
            action = Some(Action::Stop);
        }
        if ui.button("Закрыть").clicked() {
            action = Some(Action::Close);
        }
    });
    action
}

fn draw_review(
    ui: &mut egui::Ui,
    review: &Review,
    timing: ScopeTiming,
    strength: &mut u8,
    replacing: bool,
    busy: bool,
) {
    let cube = &review.binding.cube;
    let n = cube.size();
    ui.label(
        Rich::new(format!("Проверен LUT {n}×{n}×{n}"))
            .strong()
            .color(design::MINT),
    );
    if let Some(title) = cube.title() {
        ui.add(egui::Label::new(Rich::new(title).small()).truncate())
            .on_hover_text(title);
    }
    ui.small(format!(
        "Оригинал подтверждён: {} кадров · {} кадр/с · H.264 8-бит 4:2:0, прогрессивная развёртка.",
        review.witness.frame_count(),
        review.witness.fps(),
    ));
    ui.small("Явный BT.709 (матрица, передаточная функция, примарии) · ограниченный диапазон · квадратный пиксель.");
    if timing.native() {
        ui.small("Точные границы выше проверены на оригинале. OUT не входит в диапазон.");
    }
    ui.add_enabled_ui(!busy, |ui| {
        ui.add(egui::Slider::new(strength, 0..=100).text("Интенсивность, %"));
    });
    ui.label(
        Rich::new(profile_at_strength(cube, *strength))
            .small()
            .color(design::MINT),
    );
    if replacing && review.intent == Intent::Import {
        ui.small("Новая таблица заменит текущую только после применения.");
    }
    ui.small(format!(
        "До применения Program не меняется. Таблица хранится в проекте v{} без пути к .cube; старые версии Kadrs его не откроют.",
        timing.lut_project_version(),
    ));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_timing_reports_one_frame_and_independent_exact_half_open_spans() {
        let timing = ScopeTiming::Native(NativeSpan {
            id: 7,
            start: 13,
            end: 14,
            source_in: 5,
            source_out: 6,
        });
        assert_eq!(timing.bounds_label(120), "Source [5, 6) · Program [13, 14)");
        let length = timing.native_length(120).unwrap();
        assert!(length.starts_with("Длина: 1 кадр. · 120 кадр/с"));
        assert!(!length.contains("мс"));
        assert_eq!(timing.lut_project_version(), 36);
        let ordinary = ScopeTiming::Ordinary {
            in_ms: 42,
            out_ms: 50,
        };
        assert_eq!(
            ordinary.bounds_label(120),
            "Исходник [42, 50) мс · 120 кадр/с"
        );
        assert!(ordinary.native_length(120).is_none());
        assert_eq!(ordinary.lut_project_version(), 35);
    }

    #[test]
    fn display_distinguishes_both_bypasses_from_active_effect() -> Result<()> {
        let identity = CubeLut::parse(
            b"LUT_3D_SIZE 2\n0 0 0\n1 0 0\n0 1 0\n1 1 0\n0 0 1\n1 0 1\n0 1 1\n1 1 1\n",
        )?;
        let black = CubeLut::parse(
            b"LUT_3D_SIZE 2\n0 0 0\n0 0 0\n0 0 0\n0 0 0\n0 0 0\n0 0 0\n0 0 0\n0 0 0\n",
        )?;
        assert_eq!(
            profile_at_strength(&identity, 80),
            "Неактивен: нейтральная таблица"
        );
        assert_eq!(
            profile_at_strength(&black, 0),
            "Неактивен: интенсивность 0%"
        );
        assert_eq!(profile_at_strength(&black, 20), "Активный LUT");
        Ok(())
    }
}
